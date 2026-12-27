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
//! The child is `<cang> internal workspace-disk-op <prepare|grow|validate> ...`, the
//! same `internal` pattern the maintenance VM uses; it prints one result line the
//! parent parses, so neither side depends on the other being able to `stat` the
//! image.

pub(crate) use cang_workspace_disk::workspace::{
    AUTO_GROW_FREE_PERCENT, AUTO_GROW_HOST_HEADROOM_FACTOR, AutoGrowDecision, Backing, ID, LABEL,
    WorkspaceDisk, WorkspaceDiskStatus, WorkspaceRequest, block_device_size_for_cli,
    canonical_disk_path, env_pairs, grow_existing_at_least_with_runner, plan_auto_grow, size_for,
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
const OP_VALIDATE: &str = "validate";
/// What the child prints for the parent to read back: one line, last wins.
const RESULT_PREFIX: &str = "workspace-disk ";

pub(crate) fn attachment(disk: &WorkspaceDisk) -> DiskAttachment {
    DiskAttachment {
        id: ID.to_owned(),
        path: disk.path.clone(),
        read_only: false,
    }
}

/// Validate a `--workspace-disk` directory before any image materialization:
/// shape first, then owner against the keep-id namespace cang will use.
pub(crate) fn validate_launch_unit(unit: &Path) -> Result<()> {
    cang_workspace_disk::workspace::validate_launch_unit(unit)?;
    if is_block_device(unit) {
        return Ok(());
    }
    let metadata = match std::fs::symlink_metadata(unit) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect '{}'", unit.display()));
        }
    };
    if !metadata.file_type().is_dir() {
        return Ok(());
    }
    use std::os::unix::fs::MetadataExt;
    let owner = metadata.uid();
    let launcher =
        crate::runtime::session::supervisor::identity::KeepIdLauncher::from_current_system()?;
    let expected = launcher
        .mapped_uid_start()
        .unwrap_or_else(|| launcher.host_uid());
    if owner == expected {
        return Ok(());
    }
    if owner == launcher.host_uid() {
        bail!(
            "workspace disk directory '{}' is owned by uid {} and cang is writing as inner uid 0 in its keep-id namespace; hand it over with `cang unshare -- chown -R 0:0 {}` and launch again, or name a directory that does not exist yet and cang will create it",
            unit.display(),
            owner,
            unit.display()
        );
    }
    if launcher.outer_uid_is_mapped(owner) {
        bail!(
            "workspace disk directory '{}' is owned by uid {}, a subordinate id of yours but not the one cang writes as; hand it over with `cang unshare -- chown -R 0:0 {}` and launch again, or name a directory that does not exist yet and cang will create it",
            unit.display(),
            owner,
            unit.display()
        );
    }
    let uid_start = launcher.mapped_uid_start().unwrap_or(0);
    let gid_start = launcher.mapped_gid_start().unwrap_or(0);
    bail!(
        "workspace disk directory '{}' is owned by an id this machine's user namespace cannot see (uid {}), so no unprivileged process here can open it - the directory came from another machine or from an earlier subordinate range. Only a privileged chown can hand it over: `sudo chown -R {}:{} {}`, after which it belongs to cang rather than to you",
        unit.display(),
        owner,
        uid_start,
        gid_start,
        unit.display()
    )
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

/// Validate an existing workspace disk, in the namespace that owns it.
pub(crate) fn validate_existing(path: &Path) -> Result<WorkspaceDisk> {
    if is_block_device(path) {
        return cang_workspace_disk::workspace::validate_existing_with_runner(
            path,
            &HostRawImageCommandRunner,
        );
    }
    run_op(
        path,
        "validate",
        vec![OP_VALIDATE.into(), path.as_os_str().to_owned()],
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
    // A disk-shaped context: without a subordinate id range there is no id cang can
    // own the directory as, and the launcher's own message reads like a VM problem.
    namespace::wrap(&mut command).context(
        "cang cannot own a workspace disk directory without a usable keep-id user namespace",
    )?;
    Ok(command)
}

/// The id the kernel reports for an owner that this namespace cannot map.
const OVERFLOW_UID: u32 = 65534;

/// What a directory's owner means for cang, given this process's id map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerVerdict {
    /// Against the process's own id: cang's to write.
    Ours,
    /// The invoking user's own uid - the user pointed at their tree (or at a
    /// directory they made), which cang will not take over.
    CallerOwned,
    /// Another id in this machine's subordinate range: the user's, but not the one
    /// cang writes as. Recoverable with `cang unshare -- chown -R 0:0`.
    Subordinate,
    /// An id this machine's mapping cannot see at all, or the overflow id that is
    /// what such an owner *reads* as: either way only a privileged chown reaches it.
    Unmapped,
    /// This process is not in a user namespace (the map is the initial one), so
    /// there is no inner id to compare against and the crate's own rule decides:
    /// the directory is cang's exactly when the process owns it.
    NoNamespace,
}

/// Classify a directory's owner against this process's `/proc/self/uid_map`.
///
/// The map is the whole story: inside the keep-id namespace the owner of a
/// directory cang made reads as `0`, the invoking user's uid reads as itself (an
/// identity range of one), any other subordinate id reads as its inner number, and
/// an id from another machine's range is not in the map at all. Outside a user
/// namespace the map is the initial one (`0 0 4294967295`), so the invoking user's
/// own directories classify as [`OwnerVerdict::Ours`] and no promotion happens.
fn classify_owner(owner: u32, uid_map: &str) -> OwnerVerdict {
    let is_initial = uid_map
        .lines()
        .any(|line| line.split_whitespace().collect::<Vec<_>>() == ["0", "0", "4294967295"]);
    if is_initial {
        return OwnerVerdict::NoNamespace;
    }
    if owner == 0 {
        return OwnerVerdict::Ours;
    }
    // `65534` is the overflow id: a directory from another machine's range reads as
    // it, and a genuine subordinate id near the top of this range would too. Both
    // remedies do not apply, but the privileged one does, and it is minimal.
    if owner == OVERFLOW_UID {
        return OwnerVerdict::Unmapped;
    }
    let mut mapped = None;
    for line in uid_map.lines() {
        let mut fields = line.split_whitespace();
        let (Some(inner), Some(outer), Some(count)) = (
            fields.next().and_then(|f| f.parse::<u32>().ok()),
            fields.next().and_then(|f| f.parse::<u32>().ok()),
            fields.next().and_then(|f| f.parse::<u32>().ok()),
        ) else {
            continue;
        };
        if owner < inner || owner >= inner.saturating_add(count) {
            continue;
        }
        // An identity range (inner == outer) is the caller's own uid, kept as itself
        // so the worker can still see the user's files.
        if inner == outer {
            return OwnerVerdict::CallerOwned;
        }
        mapped = Some(());
    }
    match mapped {
        Some(()) => OwnerVerdict::Subordinate,
        None => OwnerVerdict::Unmapped,
    }
}

/// The first outer id of the range that maps inner 0 - the subordinate start this
/// machine gives the caller, and the id a privileged `chown` must aim at.
fn mapped_subid_start(map: &str) -> Option<u32> {
    map.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let inner = fields.next()?.parse::<u32>().ok()?;
        let outer = fields.next()?.parse::<u32>().ok()?;
        (inner == 0).then_some(outer)
    })
}

/// Refuse a directory whose owner cang cannot write as, with the remedy that
/// actually applies to it (re-entry with `cang unshare` for a subordinate id, a
/// privileged chown for an id this machine cannot see).
fn refuse_foreign_unit(unit: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(unit) {
        Ok(metadata) => metadata,
        // Missing, or not reachable/not a directory: `prepare_unit_dir` and the
        // crate's own checks own those answers.
        Err(_) => return Ok(()),
    };
    use std::os::unix::fs::MetadataExt;
    if !metadata.file_type().is_dir() {
        return Ok(());
    }
    let verdict = classify_owner(
        metadata.uid(),
        &std::fs::read_to_string("/proc/self/uid_map").unwrap_or_default(),
    );
    match owner_refusal(
        unit,
        verdict,
        metadata.uid(),
        &std::fs::read_to_string("/proc/self/gid_map").unwrap_or_default(),
    ) {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// The refusal a verdict earns, or `None` when the directory is cang's to write.
///
/// Split from the file system so the wording is testable without a chown or an
/// ambient identity: which remedy a drifted owner gets is the whole decision.
fn owner_refusal(
    unit: &Path,
    verdict: OwnerVerdict,
    owner: u32,
    gid_map: &str,
) -> Option<anyhow::Error> {
    let uid_map = std::fs::read_to_string("/proc/self/uid_map").unwrap_or_default();
    match verdict {
        OwnerVerdict::Ours | OwnerVerdict::CallerOwned | OwnerVerdict::NoNamespace => None,
        OwnerVerdict::Subordinate => Some(anyhow!(
            "workspace disk directory '{}' is owned by uid {}, a subordinate id of yours but not \
             the one cang writes as; hand it over with `cang unshare -- chown -R 0:0 {}` and \
             launch again, or name a directory that does not exist yet and cang will create it",
            unit.display(),
            owner,
            unit.display()
        )),
        OwnerVerdict::Unmapped => {
            let uid_start = mapped_subid_start(&uid_map).unwrap_or(0);
            let gid_start = mapped_subid_start(gid_map).unwrap_or(0);
            Some(anyhow!(
                "workspace disk directory '{}' is owned by an id this machine's user namespace \
                 cannot see (it reads as uid {}, the unmapped id), so no unprivileged process \
                 here can open it - the directory came from another machine or from an earlier \
                 subordinate range. Only a privileged chown can hand it over: \
                 `sudo chown -R {}:{} {}`, after which it belongs to cang rather than to you",
                unit.display(),
                owner,
                uid_start,
                gid_start,
                unit.display()
            ))
        }
    }
}

/// `<cang> internal workspace-disk-op <args...>`, the wrapper adds nothing else.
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
                "expected internal {INTERNAL_ARG} <{OP_PREPARE}|{OP_GROW}|{OP_VALIDATE}> \
                 <path> [size-bytes] [--format], got 0 argument(s)"
            )
        })?
        .to_string_lossy()
        .into_owned();
    let path = args.next().ok_or_else(|| {
        anyhow!("expected internal {INTERNAL_ARG} {op} <path>, got 1 argument(s)")
    })?;
    let path = PathBuf::from(path);
    let rest: Vec<OsString> = args.collect();
    if !is_block_device(&path) {
        refuse_foreign_unit(&path)?;
    }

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
        OP_VALIDATE => {
            if !rest.is_empty() {
                bail!(
                    "expected internal {INTERNAL_ARG} {OP_VALIDATE} <path>, got {} argument(s) \
                     after the path",
                    rest.len()
                );
            }
            cang_workspace_disk::workspace::validate_existing_with_runner(
                &path,
                &HostRawImageCommandRunner,
            )?
        }
        other => {
            bail!(
                "unknown {INTERNAL_ARG} operation '{other}'; expected {OP_PREPARE}, {OP_GROW} or \
                 {OP_VALIDATE}"
            )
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

    /// The maps below are the ones this host's launcher builds (uid 1000, subuid
    /// start 165536), so the cases are the real shapes rather than invented ones.
    const KEEP_ID_MAP: &str = "         0     165536       1000\n      1000       1000          1\n      1001     166536      64536\n";
    const INITIAL_MAP: &str = "         0          0 4294967295\n";

    #[test]
    fn a_directory_owner_is_classified_by_the_id_map_this_process_runs_under() {
        // cang's own directory, inside the namespace.
        assert_eq!(classify_owner(0, KEEP_ID_MAP), OwnerVerdict::Ours);
        // Outside a namespace there is no inner id to compare, and the crate rules.
        assert_eq!(classify_owner(0, INITIAL_MAP), OwnerVerdict::NoNamespace);
        assert_eq!(classify_owner(4242, INITIAL_MAP), OwnerVerdict::NoNamespace);
        // The invoking user's own tree: never taken over.
        assert_eq!(classify_owner(1000, KEEP_ID_MAP), OwnerVerdict::CallerOwned);
        // Another subordinate id: recoverable with `cang unshare`.
        assert_eq!(classify_owner(1500, KEEP_ID_MAP), OwnerVerdict::Subordinate);
        // The overflow reading, and an id no range covers.
        assert_eq!(classify_owner(65534, KEEP_ID_MAP), OwnerVerdict::Unmapped);
        assert_eq!(classify_owner(90000, KEEP_ID_MAP), OwnerVerdict::Unmapped);
        assert_eq!(mapped_subid_start(KEEP_ID_MAP), Some(165536));
    }

    #[test]
    fn a_drifted_owner_gets_the_remedy_that_can_actually_reach_it() {
        let unit = Path::new("/data/work");
        // A subordinate id: the namespace tool fixes it, and nothing privileged is
        // needed.
        let subordinate = owner_refusal(unit, OwnerVerdict::Subordinate, 1500, KEEP_ID_MAP)
            .expect("a subordinate owner is refused");
        let message = format!("{subordinate:#}");
        assert!(
            message.contains("cang unshare -- chown -R 0:0"),
            "{message}"
        );
        assert!(message.contains("1500"), "{message}");
        // An id this machine cannot see: `cang unshare` cannot reach it either, so
        // the privileged chown is the only remedy printed.
        let unmapped = owner_refusal(unit, OwnerVerdict::Unmapped, 65534, KEEP_ID_MAP)
            .expect("an unmapped owner is refused");
        let message = format!("{unmapped:#}");
        assert!(message.contains("sudo chown -R"), "{message}");
        assert!(!message.contains("podman unshare"), "{message}");
        // cang's own directory, and the caller's, are not refused here: the crate
        // keeps the mechanical rule for the second.
        assert!(owner_refusal(unit, OwnerVerdict::Ours, 0, KEEP_ID_MAP).is_none());
        assert!(owner_refusal(unit, OwnerVerdict::CallerOwned, 1000, KEEP_ID_MAP).is_none());
        assert!(owner_refusal(unit, OwnerVerdict::NoNamespace, 4242, KEEP_ID_MAP).is_none());
    }

    #[test]
    fn the_helper_command_names_one_operation_and_one_path() {
        // The arguments, not the wrapped `Command`: this must hold where `unshare`
        // is absent (a Nix build's sandbox runs this suite), and `wrap` only ever
        // prepends to what is asserted here.
        let args = op_args(vec![OP_PREPARE.into(), "/data/work".into()]);
        assert_eq!(args, ["internal", INTERNAL_ARG, OP_PREPARE, "/data/work"]);
        let validate = op_args(vec![OP_VALIDATE.into(), "/data/work".into()]);
        assert_eq!(
            validate,
            ["internal", INTERNAL_ARG, OP_VALIDATE, "/data/work"]
        );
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
