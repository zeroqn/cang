//! `cang nix gc`: reclaim the `/nix` upper generations a workspace no longer needs.
//!
//! The writable upper lives inside a btrfs image the host cannot mount rootless, so
//! collecting it needs a guest: one narrow maintenance VM with that disk attached,
//! running `cang-guest-init internal nix gc`. The disk is the one `--workspace-disk`
//! names, whose tree holds the upper at `/workspace/.cang/nix/`; the selection rule
//! is the guest's: keep the generation this workspace used last, collect the rest,
//! with `--all` collecting that one too. There is no build disk to fall back to
//! (ticket 27 retired it), so a run without `--workspace-disk` refuses by name.

use anyhow::{Context, Result};

use crate::cli::{DiskMaintenanceOptions, NixCommand, NixGcOptions};
use crate::runtime::launch::components::persistent_disks::workspace::{self, WorkspaceDisk};

use super::disk_resize::{self, HostMaintenanceVmRunner, MaintenanceVmRunner};

const TASK_PREFIX: &str = "nix-upper-gc";
const HOSTNAME: &str = "cang-nix-upper-gc";

pub(crate) fn run(command: NixCommand, options: DiskMaintenanceOptions) -> Result<String> {
    match command {
        NixCommand::Gc {
            all,
            dry_run,
            workspace_disk,
        } => collect(
            NixGcOptions {
                all,
                dry_run,
                workspace_disk,
            },
            &options,
            &HostMaintenanceVmRunner,
        ),
    }
}

fn collect(
    options: NixGcOptions,
    launch: &DiskMaintenanceOptions,
    runner: &impl MaintenanceVmRunner,
) -> Result<String> {
    let layout = disk_resize::current_state_layout()?;
    let task_report = crate::runtime::session::task_control::ensure_workspace_has_no_running_tasks(
        layout.root_dir(),
        &crate::runtime::session::task_control::ProcfsInspector,
    )?;
    let target = collect_target(&options)?;

    disk_resize::run_maintenance_guest(
        TASK_PREFIX,
        HOSTNAME,
        argv(&options, &target),
        vec![target.attachment()],
        target.env_pairs().to_vec(),
        &layout,
        launch,
        runner,
    )
    .with_context(|| {
        format!(
            "cang failed to collect the /nix upper on '{}'; rerun `{}`",
            target.path.display(),
            rerun_command(&options)
        )
    })?;

    Ok(render_report(&options, &target.path, &task_report))
}

/// Which disk this run collects, and the guest-side layout that says where its
/// generations are.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CollectTarget {
    path: std::path::PathBuf,
    attachment: crate::runtime::launch::config::DiskAttachment,
    env_pairs: Vec<(String, String)>,
    /// The maintenance VM's mount point for the disk.
    guest_mount: String,
    /// Where the generations live inside it.
    guest_generations_dir: String,
    /// The btrfs label and disk id the guest looks the disk up by.
    disk_label: String,
    disk_id: String,
}

impl CollectTarget {
    fn attachment(&self) -> crate::runtime::launch::config::DiskAttachment {
        self.attachment.clone()
    }

    fn env_pairs(&self) -> &[(String, String)] {
        &self.env_pairs
    }
}

/// The image `--workspace-disk` names, which is the only disk that can hold the
/// upper now that the build disk is retired.
///
/// A workspace image is *validated*, never created or grown: `gc` on a path with no
/// image is a typo, and mkfs-ing it would be the worst possible response.
fn collect_target(options: &NixGcOptions) -> Result<CollectTarget> {
    collect_target_with(options, workspace::validate_existing)
}

fn collect_target_with(
    options: &NixGcOptions,
    validate: impl FnOnce(&std::path::Path) -> Result<WorkspaceDisk>,
) -> Result<CollectTarget> {
    let Some(path) = options.workspace_disk.as_deref() else {
        anyhow::bail!(
            "cang nix gc needs --workspace-disk PATH: the /nix upper lives in the workspace image's tree, and cang no longer keeps a build disk to collect from - pass the same directory the launch named, for example 'cang nix gc --workspace-disk work'"
        );
    };
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("failed to resolve the current directory for --workspace-disk")?
            .join(path)
    };
    let disk: WorkspaceDisk = validate(&path)?;
    Ok(CollectTarget {
        path: disk.path.clone(),
        attachment: workspace::attachment(&disk),
        env_pairs: workspace::env_pairs(&disk).to_vec(),
        guest_mount: "/workspace".to_owned(),
        guest_generations_dir: "/workspace/.cang/nix".to_owned(),
        disk_label: workspace::LABEL.to_owned(),
        disk_id: workspace::ID.to_owned(),
    })
}

/// The guest command a `cang nix gc` run executes.
fn argv(options: &NixGcOptions, target: &CollectTarget) -> Vec<String> {
    let mut argv = vec![
        "internal".to_owned(),
        "nix".to_owned(),
        "gc".to_owned(),
        "--mount".to_owned(),
        target.guest_mount.clone(),
        "--generations-dir".to_owned(),
        target.guest_generations_dir.clone(),
        "--disk-label".to_owned(),
        target.disk_label.clone(),
        "--disk-id".to_owned(),
        target.disk_id.clone(),
    ];
    if options.all {
        argv.push("--all".to_owned());
    }
    if options.dry_run {
        argv.push("--dry-run".to_owned());
    }
    argv
}

fn rerun_command(options: &NixGcOptions) -> String {
    let mut command = "cang nix gc".to_owned();
    if let Some(path) = options.workspace_disk.as_deref() {
        command.push_str(&format!(" --workspace-disk {}", path.display()));
    }
    if options.all {
        command.push_str(" --all");
    }
    if options.dry_run {
        command.push_str(" --dry-run");
    }
    command
}

fn render_report(
    options: &NixGcOptions,
    path: &std::path::Path,
    task_report: &crate::runtime::session::task_control::WorkspaceTaskGateReport,
) -> String {
    let mut output = String::new();
    if !task_report.stale_task_ids.is_empty() {
        output.push_str(&format!(
            "stale-tasks-ignored\t{}\n",
            task_report.stale_task_ids.join(",")
        ));
    }
    let action = if options.dry_run {
        "nix-upper-would-collect"
    } else if options.all {
        "nix-upper-collected-including-cache"
    } else {
        "nix-upper-collected"
    };
    output.push_str(&format!("{action}\t{}\n", path.display()));
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(all: bool, dry_run: bool) -> NixGcOptions {
        NixGcOptions {
            all,
            dry_run,
            workspace_disk: None,
        }
    }

    fn target(mount: &str, generations: &str) -> CollectTarget {
        CollectTarget {
            path: std::path::PathBuf::from("/data/work.raw"),
            attachment: crate::runtime::launch::config::DiskAttachment {
                id: "cang-workspace".to_owned(),
                path: std::path::PathBuf::from("/data/work.raw"),
                read_only: false,
            },
            env_pairs: Vec::new(),
            guest_mount: mount.to_owned(),
            guest_generations_dir: generations.to_owned(),
            disk_label: "CANG_WORKSPACE".to_owned(),
            disk_id: "cang-workspace".to_owned(),
        }
    }

    /// The guest is told the layout every run, so it never has to guess where the
    /// generations are: the workspace tree the launch named, and nothing else.
    #[test]
    fn the_guest_argv_names_the_layout_and_the_flags_that_were_asked_for() {
        let workspace = target("/workspace", "/workspace/.cang/nix");
        assert_eq!(
            argv(&options(false, false), &workspace),
            [
                "internal",
                "nix",
                "gc",
                "--mount",
                "/workspace",
                "--generations-dir",
                "/workspace/.cang/nix",
                "--disk-label",
                "CANG_WORKSPACE",
                "--disk-id",
                "cang-workspace",
            ]
        );
        assert_eq!(
            argv(&options(true, true), &workspace)
                .last()
                .map(String::as_str),
            Some("--dry-run")
        );
        assert_eq!(
            argv(&options(true, false), &workspace)
                .last()
                .map(String::as_str),
            Some("--all")
        );
    }

    /// Without `--workspace-disk` there is nothing to collect: the build disk that
    /// used to hold this workspace's upper is retired, so the refusal names the
    /// flag instead of looking for a disk that no launch creates.
    #[test]
    fn a_run_without_a_workspace_disk_refuses_by_name() {
        let err = collect_target(&options(false, false)).expect_err("must refuse");

        assert!(
            format!("{err:#}").contains("cang nix gc needs --workspace-disk PATH"),
            "{err:#}"
        );
        assert!(
            !format!("{err:#}").contains("cang-build.raw"),
            "the retired build disk is not offered as a target: {err:#}"
        );
    }

    /// The rerun line a failed run prints is a command the user can paste back, and
    /// it carries the disk the run was about.
    #[test]
    fn the_rerun_command_keeps_the_flags_and_the_disk() {
        assert_eq!(rerun_command(&options(false, false)), "cang nix gc");
        assert_eq!(
            rerun_command(&options(true, true)),
            "cang nix gc --all --dry-run"
        );
        let with_disk = NixGcOptions {
            workspace_disk: Some(std::path::PathBuf::from("/data/work.raw")),
            ..options(true, false)
        };
        assert_eq!(
            rerun_command(&with_disk),
            "cang nix gc --workspace-disk /data/work.raw --all"
        );
    }

    /// A `--workspace-disk` image is validated, never created: gc on a path with no
    /// image is a typo, and formatting it would be the worst possible answer.
    #[test]
    fn a_missing_workspace_image_is_refused_without_creating_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("work.raw");
        let options = NixGcOptions {
            workspace_disk: Some(path.clone()),
            ..options(false, true)
        };

        let err = collect_target_with(&options, |path| {
            cang_workspace_disk::workspace::validate_existing_with_runner(
                path,
                &crate::runtime::launch::components::persistent_disks::raw_btrfs::HostRawImageCommandRunner,
            )
        })
        .expect_err("a missing image must be refused");

        assert!(
            format!("{err:#}").contains("this command does not create one"),
            "{err:#}"
        );
        assert!(!path.exists(), "gc must not create the image");
    }

    /// gc attaches the image inside the directory the launch named, never the
    /// directory itself.
    #[test]
    fn gc_attaches_the_image_inside_the_named_directory() {
        let options = NixGcOptions {
            workspace_disk: Some(std::path::PathBuf::from("/data/work")),
            ..options(false, true)
        };
        let target = collect_target_with(&options, |path| {
            Ok(WorkspaceDisk {
                unit: path.to_path_buf(),
                path: cang_workspace_disk::workspace::image_path(path),
                size_bytes: 1024,
                status: workspace::WorkspaceDiskStatus::Reused,
                backing: workspace::Backing::Image,
            })
        })
        .expect("validated target");

        assert_eq!(
            target.path,
            std::path::Path::new("/data/work/workspace.raw")
        );
        assert_eq!(target.attachment.path, target.path);
        assert_eq!(target.attachment.id, workspace::ID);
    }

    #[test]
    fn the_report_names_what_was_done_and_where() {
        let report = render_report(
            &NixGcOptions {
                all: false,
                dry_run: true,
                workspace_disk: None,
            },
            std::path::Path::new("/state/workspace/cang-build.raw"),
            &crate::runtime::session::task_control::WorkspaceTaskGateReport {
                stale_task_ids: Vec::new(),
            },
        );
        assert_eq!(
            report,
            "nix-upper-would-collect	/state/workspace/cang-build.raw\n"
        );
    }
}
