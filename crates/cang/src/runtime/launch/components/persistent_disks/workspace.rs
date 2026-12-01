//! The workspace disk's cang-side edge.
//!
//! The disk itself - identity, label, creation size, the auto-grow policy, the
//! block-device path, and the image mechanics it shares with the state-root disks -
//! lives in `cang-workspace-disk` (`cang_workspace_disk::workspace`), re-exported
//! here so the rest of the tree keeps its vocabulary.
//!
//! Three things stay in cang, and this module is where they meet:
//!
//! * the `DiskAttachment` a launch consumes (a launch-config shape, not a disk fact);
//! * the **user-namespace seam**: the mutating operations run as the id that owns
//!   the disk's directory, in a child process wrapped by
//!   [`crate::runtime::maintenance::namespace::wrap`]. The caller stays the invoking
//!   user, which is what keeps every uid-keyed path in cang stable - see
//!   `docs/wayfinder/workspace-disk-protection`, ticket 01;
//! * the host implementation of the command seam (`mkfs.btrfs`, `blkid`), which is
//!   `persistent_disks::raw_btrfs`'s half.
//!
//! The child is `<cang> internal workspace-disk-op <prepare|grow> ...`, the same
//! `internal` pattern the maintenance VM uses; it prints one result line the parent
//! parses, so neither side depends on the other being able to `stat` the image.

pub(crate) use cang_workspace_disk::workspace::{
    AUTO_GROW_FREE_PERCENT, AUTO_GROW_HOST_HEADROOM_FACTOR, AutoGrowDecision, Backing, ID, LABEL,
    WorkspaceDisk, WorkspaceDiskStatus, WorkspaceRequest, block_device_size_for_cli,
    canonical_disk_path, env_pairs, grow_existing_at_least_with_runner, plan_auto_grow, size_for,
    validate_existing_with_runner,
};

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsString;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::runtime::launch::config::DiskAttachment;
use crate::runtime::maintenance::namespace;

use super::raw_btrfs::HostRawImageCommandRunner;

/// The `internal` subcommand the mutating disk operations run under, and the
/// operations it knows.
pub(crate) const INTERNAL_ARG: &str = "workspace-disk-op";
const OP_PREPARE: &str = "prepare";
const OP_GROW: &str = "grow";
/// What the child prints for the parent to read back: one line, last wins.
const RESULT_PREFIX: &str = "workspace-disk ";

pub(crate) fn attachment(disk: &WorkspaceDisk) -> DiskAttachment {
    DiskAttachment {
        id: ID.to_owned(),
        path: disk.path.clone(),
        read_only: false,
    }
}

/// Create or validate the workspace disk, in the namespace that owns it.
pub(crate) fn prepare(path: &Path, request: WorkspaceRequest) -> Result<WorkspaceDisk> {
    if is_block_device(path) {
        // A device belongs to the host and is not cang's to create: it is attached,
        // never formatted or grown, and its owner is not in the namespace's mapping,
        // so wrapping the operation could only fail it.
        return cang_workspace_disk::workspace::prepare_with_runner(
            path,
            request,
            &HostRawImageCommandRunner,
        );
    }
    let mut args: Vec<OsString> = vec![OP_PREPARE.into(), path.as_os_str().to_owned()];
    if let Some(size_bytes) = request.size_bytes {
        args.push(size_bytes.to_string().into());
    }
    if request.format {
        args.push("--format".into());
    }
    run_op(path, "create", args)
}

/// Grow the workspace disk, in the namespace that owns it.
pub(crate) fn grow(path: &Path, target_size_bytes: u64) -> Result<WorkspaceDisk> {
    if is_block_device(path) {
        return grow_existing_at_least_with_runner(
            path,
            target_size_bytes,
            &HostRawImageCommandRunner,
        );
    }
    run_op(
        path,
        "grow",
        vec![
            OP_GROW.into(),
            path.as_os_str().to_owned(),
            target_size_bytes.to_string().into(),
        ],
    )
}

fn is_block_device(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_block_device())
        .unwrap_or(false)
}

/// The arguments of the helper invocation, without the executable or the wrapper.
fn op_args(args: Vec<OsString>) -> Vec<OsString> {
    let mut all: Vec<OsString> = vec!["internal".into(), INTERNAL_ARG.into()];
    all.extend(args);
    all
}

/// `<cang> internal workspace-disk-op <args...>`, wrapped in the keep-id namespace.
fn op_command(args: Vec<OsString>) -> Result<Command> {
    let exe = std::env::current_exe()
        .context("failed to resolve the cang executable for a workspace disk operation")?;
    let mut command = Command::new(exe);
    command.args(op_args(args));
    namespace::wrap(&mut command)?;
    Ok(command)
}

fn run_op(path: &Path, verb: &str, args: Vec<OsString>) -> Result<WorkspaceDisk> {
    let output = op_command(args)?.output().with_context(|| {
        format!(
            "failed to {} the cang workspace disk '{}'",
            verb,
            path.display()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!(
                "failed to {} the cang workspace disk '{}': the disk helper exited with {}",
                verb,
                path.display(),
                output.status
            );
        }
        // The child's message names the image it acted on; the caller's path is what
        // the user typed, so a grep for their own argument finds the whole story.
        bail!(
            "failed to {} the cang workspace disk '{}': {}",
            verb,
            path.display(),
            detail
        );
    }
    parse_result(&String::from_utf8_lossy(&output.stdout), path)
}

fn parse_result(stdout: &str, unit: &Path) -> Result<WorkspaceDisk> {
    let line = stdout
        .lines()
        .rev()
        .find(|line| line.starts_with(RESULT_PREFIX))
        .ok_or_else(|| {
            anyhow!(
                "the workspace disk helper returned no result for '{}': {}",
                unit.display(),
                stdout.trim()
            )
        })?;
    let mut fields = line[RESULT_PREFIX.len()..].split_whitespace();
    let status = match fields.next() {
        Some("created") => WorkspaceDiskStatus::Created,
        Some("reused") => WorkspaceDiskStatus::Reused,
        Some(other) => bail!(
            "the workspace disk helper reported an unknown result '{other}' for '{}'",
            unit.display()
        ),
        None => bail!(
            "the workspace disk helper returned an empty result for '{}'",
            unit.display()
        ),
    };
    let size_bytes = fields
        .next()
        .ok_or_else(|| {
            anyhow!(
                "the workspace disk helper reported no size for '{}'",
                unit.display()
            )
        })?
        .parse::<u64>()
        .with_context(|| {
            format!(
                "the workspace disk helper reported a size that is not a number for '{}'",
                unit.display()
            )
        })?;
    Ok(WorkspaceDisk {
        unit: unit.to_path_buf(),
        path: cang_workspace_disk::workspace::image_path(unit),
        size_bytes,
        status,
        backing: Backing::Image,
    })
}

/// The child half: run one operation, here, as whatever id the parent wrapped this
/// process into, and report the result on stdout.
pub(crate) fn run_internal(args: Vec<OsString>) -> Result<()> {
    let mut args = args.into_iter();
    let op = args
        .next()
        .ok_or_else(|| {
            anyhow!(
                "expected internal {INTERNAL_ARG} <{OP_PREPARE}|{OP_GROW}> <path> [size-bytes] \
                 [--format], got 0 argument(s)"
            )
        })?
        .to_string_lossy()
        .into_owned();
    let path = args.next().ok_or_else(|| {
        anyhow!("expected internal {INTERNAL_ARG} {op} <path>, got 1 argument(s)")
    })?;
    let path = PathBuf::from(path);
    let rest: Vec<OsString> = args.collect();

    let disk = match op.as_str() {
        OP_PREPARE => {
            let mut size_bytes = None;
            let mut format = false;
            for arg in rest {
                if arg == "--format" {
                    format = true;
                    continue;
                }
                let text = arg.to_string_lossy();
                size_bytes =
                    Some(text.parse::<u64>().with_context(|| {
                        format!("'{text}' is not a workspace disk size in bytes")
                    })?);
            }
            cang_workspace_disk::workspace::prepare_with_runner(
                &path,
                WorkspaceRequest { size_bytes, format },
                &HostRawImageCommandRunner,
            )?
        }
        OP_GROW => {
            let [target]: [OsString; 1] = rest.try_into().map_err(|rest: Vec<OsString>| {
                anyhow!(
                    "expected internal {INTERNAL_ARG} {OP_GROW} <path> <target-bytes>, got {} \
                     argument(s) after the path",
                    rest.len()
                )
            })?;
            let target = target
                .to_string_lossy()
                .parse::<u64>()
                .context("the workspace disk grow target is not a size in bytes")?;
            grow_existing_at_least_with_runner(&path, target, &HostRawImageCommandRunner)?
        }
        other => {
            bail!("unknown {INTERNAL_ARG} operation '{other}'; expected {OP_PREPARE} or {OP_GROW}")
        }
    };

    let word = match disk.status {
        WorkspaceDiskStatus::Created => "created",
        WorkspaceDiskStatus::Reused => "reused",
    };
    println!("{RESULT_PREFIX}{word} {}", disk.size_bytes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cang_workspace_disk::workspace::{ID_ENV, LABEL_ENV};

    #[test]
    fn env_and_attachment_name_the_disk() {
        let disk = WorkspaceDisk {
            unit: PathBuf::from("/tmp/work"),
            path: PathBuf::from("/tmp/work/workspace.raw"),
            backing: Backing::Image,
            size_bytes: 1024,
            status: WorkspaceDiskStatus::Created,
        };
        let attachment = attachment(&disk);
        assert_eq!(attachment.id, ID);
        assert_eq!(attachment.path, disk.path);
        assert!(!attachment.read_only);
        let env = env_pairs(&disk);
        assert_eq!(env[0], (ID_ENV.to_owned(), ID.to_owned()));
        assert_eq!(env[1], (LABEL_ENV.to_owned(), LABEL.to_owned()));
    }

    #[test]
    fn the_disk_id_matches_the_launch_contract() {
        // `ID` lives in the crate (its `SPEC` needs it) and the launcher names
        // `config::WORKSPACE_DISK_ID`; this pin is the only thing that keeps the
        // two spellings from drifting now that they are in different crates.
        assert_eq!(ID, crate::runtime::launch::config::WORKSPACE_DISK_ID);
    }

    #[test]
    fn the_helper_command_names_one_operation_and_one_path() {
        // The arguments, not the wrapped `Command`: this must hold where `unshare`
        // is absent (a Nix build's sandbox runs this suite), and `wrap` only ever
        // prepends to what is asserted here.
        let args = op_args(vec![OP_PREPARE.into(), "/data/work".into()]);
        assert_eq!(args, ["internal", INTERNAL_ARG, OP_PREPARE, "/data/work"]);
    }

    #[test]
    fn the_child_is_wrapped_in_the_same_keep_id_namespace_the_vm_steps_use() {
        // The arm in `docs/wayfinder/workspace-disk-protection/notes/03` hand-writes
        // the `unshare` call, so this pins it to what cang itself builds: if the
        // launcher's namespace arguments change, the arm is wrong and this fails.
        let Ok(launcher) =
            crate::runtime::session::supervisor::identity::KeepIdLauncher::from_current_system()
        else {
            // No subordinate id ranges on this machine: there is no namespace to
            // compare against, and the seam does not wrap either.
            return;
        };
        let command = op_command(vec![OP_GROW.into(), "/data/work".into()]).expect("command");
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let expected: Vec<String> = launcher
            .namespace_args()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(&args[..expected.len()], expected.as_slice());
        assert!(args.contains(&"workspace-disk-op".to_owned()));
    }

    #[test]
    fn the_result_line_is_read_back_with_the_image_inside_the_named_directory() {
        let unit = Path::new("/data/work");
        let created = parse_result("noise\nworkspace-disk created 1024\n", unit).expect("created");
        assert_eq!(created.status, WorkspaceDiskStatus::Created);
        assert_eq!(created.size_bytes, 1024);
        assert_eq!(created.unit, unit);
        assert_eq!(created.path, unit.join("workspace.raw"));
        assert_eq!(created.backing, Backing::Image);

        let reused = parse_result("workspace-disk reused 4096", unit).expect("reused");
        assert_eq!(reused.status, WorkspaceDiskStatus::Reused);
        assert_eq!(reused.size_bytes, 4096);
    }

    #[test]
    fn a_helper_result_that_is_missing_or_malformed_is_refused_by_name() {
        let unit = Path::new("/data/work");
        let missing = parse_result("", unit).expect_err("no result line");
        assert!(format!("{missing:#}").contains("no result"), "{missing:#}");

        let unknown = parse_result("workspace-disk rewritten 1", unit).expect_err("unknown word");
        assert!(
            format!("{unknown:#}").contains("unknown result"),
            "{unknown:#}"
        );

        let no_size = parse_result("workspace-disk created", unit).expect_err("no size");
        assert!(format!("{no_size:#}").contains("no size"), "{no_size:#}");
    }
}
