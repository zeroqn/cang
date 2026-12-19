//! `cang disk trim`: discard a workspace image's free blocks to the host.
//!
//! Deleting files inside the guest only frees space in the guest's btrfs
//! filesystem; the image file on the host never shrinks its logical size. The
//! filesystem lives in a btrfs image the host cannot mount rootless, so trimming
//! it needs a guest: one narrow maintenance VM with that disk attached, running
//! `cang-guest-init internal workspace trim`. The disk is the one
//! `--workspace-disk` names, validated and never created, exactly like
//! `cang nix gc`.

use anyhow::{Context, Result};

use crate::cli::{DiskMaintenanceOptions, DiskTrimOptions};
use crate::runtime::launch::components::persistent_disks::workspace::{self, WorkspaceDisk};

use super::disk_resize::{self, MaintenanceVmRunner};

const TASK_PREFIX: &str = "workspace-disk-trim";
const HOSTNAME: &str = "cang-workspace-disk-trim";

pub(crate) fn run(
    options: DiskTrimOptions,
    launch: &DiskMaintenanceOptions,
    runner: &impl MaintenanceVmRunner,
) -> Result<String> {
    trim(&options, launch, runner)
}

fn trim(
    options: &DiskTrimOptions,
    launch: &DiskMaintenanceOptions,
    runner: &impl MaintenanceVmRunner,
) -> Result<String> {
    let layout = disk_resize::current_state_layout()?;
    let task_report = crate::runtime::session::task_control::ensure_workspace_has_no_running_tasks(
        layout.root_dir(),
        &crate::runtime::session::task_control::ProcfsInspector,
    )?;
    let target = trim_target(options)?;

    disk_resize::run_maintenance_guest(
        TASK_PREFIX,
        HOSTNAME,
        argv(options, &target),
        vec![target.attachment()],
        target.env_pairs().to_vec(),
        &layout,
        launch,
        runner,
    )
    .with_context(|| {
        format!(
            "cang failed to trim the workspace image '{}'; rerun `{}`",
            target.path.display(),
            rerun_command(options)
        )
    })?;

    Ok(render_report(options, &target.path, &task_report))
}

/// Which disk this run trims, and where the maintenance VM mounts it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrimTarget {
    path: std::path::PathBuf,
    attachment: crate::runtime::launch::config::DiskAttachment,
    env_pairs: Vec<(String, String)>,
    /// The maintenance VM's mount point for the disk.
    guest_mount: String,
    /// The btrfs label and disk id the guest looks the disk up by.
    disk_label: String,
    disk_id: String,
}

impl TrimTarget {
    fn attachment(&self) -> crate::runtime::launch::config::DiskAttachment {
        self.attachment.clone()
    }

    fn env_pairs(&self) -> &[(String, String)] {
        &self.env_pairs
    }
}

/// The image `--workspace-disk` names.
///
/// A workspace image is *validated*, never created or grown: `trim` on a path
/// with no image is a typo, and mkfs-ing it would be the worst possible
/// response.
fn trim_target(options: &DiskTrimOptions) -> Result<TrimTarget> {
    trim_target_with(options, workspace::validate_existing)
}

fn trim_target_with(
    options: &DiskTrimOptions,
    validate: impl FnOnce(&std::path::Path) -> Result<WorkspaceDisk>,
) -> Result<TrimTarget> {
    let Some(path) = options.workspace_disk.as_deref() else {
        anyhow::bail!(
            "cang disk trim needs --workspace-disk PATH: trim discards the free blocks of a workspace image to the host, and cang does not derive the image path - pass the same directory the launch named, for example 'cang disk trim --workspace-disk work --dry-run'"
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
    Ok(TrimTarget {
        path: disk.path.clone(),
        attachment: workspace::attachment(&disk),
        env_pairs: workspace::env_pairs(&disk).to_vec(),
        guest_mount: "/run/cang/trim-workspace".to_owned(),
        disk_label: workspace::LABEL.to_owned(),
        disk_id: workspace::ID.to_owned(),
    })
}

/// The guest command a `cang disk trim` run executes.
fn argv(options: &DiskTrimOptions, target: &TrimTarget) -> Vec<String> {
    let mut argv = vec![
        "internal".to_owned(),
        "workspace".to_owned(),
        "trim".to_owned(),
        "--mount".to_owned(),
        target.guest_mount.clone(),
        "--disk-label".to_owned(),
        target.disk_label.clone(),
        "--disk-id".to_owned(),
        target.disk_id.clone(),
    ];
    if options.dry_run {
        argv.push("--dry-run".to_owned());
    }
    argv
}

fn rerun_command(options: &DiskTrimOptions) -> String {
    let mut command = "cang disk trim".to_owned();
    if let Some(path) = options.workspace_disk.as_deref() {
        command.push_str(&format!(" --workspace-disk {}", path.display()));
    }
    if options.dry_run {
        command.push_str(" --dry-run");
    }
    command
}

fn render_report(
    options: &DiskTrimOptions,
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
        "workspace-disk-would-trim"
    } else {
        "workspace-disk-trimmed"
    };
    output.push_str(&format!("{action}\t{}\n", path.display()));
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(dry_run: bool) -> DiskTrimOptions {
        DiskTrimOptions {
            dry_run,
            workspace_disk: None,
        }
    }

    fn target(mount: &str) -> TrimTarget {
        TrimTarget {
            path: std::path::PathBuf::from("/data/work/workspace.raw"),
            attachment: crate::runtime::launch::config::DiskAttachment {
                id: "cang-workspace".to_owned(),
                path: std::path::PathBuf::from("/data/work/workspace.raw"),
                read_only: false,
            },
            env_pairs: Vec::new(),
            guest_mount: mount.to_owned(),
            disk_label: "CANG_WORKSPACE".to_owned(),
            disk_id: "cang-workspace".to_owned(),
        }
    }

    /// The guest is told the mount point and the disk identity every run, and
    /// `--dry-run` is passed only when asked for.
    #[test]
    fn the_guest_argv_names_the_mount_and_the_flags_that_were_asked_for() {
        let workspace = target("/run/cang/trim-workspace");
        assert_eq!(
            argv(&options(false), &workspace),
            [
                "internal",
                "workspace",
                "trim",
                "--mount",
                "/run/cang/trim-workspace",
                "--disk-label",
                "CANG_WORKSPACE",
                "--disk-id",
                "cang-workspace",
            ]
        );
        assert_eq!(
            argv(&options(true), &workspace).last().map(String::as_str),
            Some("--dry-run")
        );
    }

    /// Without `--workspace-disk` there is nothing to trim, so the refusal names
    /// the flag instead of guessing a path.
    #[test]
    fn a_run_without_a_workspace_disk_refuses_by_name() {
        let err = trim_target(&options(false)).expect_err("must refuse");

        assert!(
            format!("{err:#}").contains("cang disk trim needs --workspace-disk PATH"),
            "{err:#}"
        );
    }

    /// The rerun line a failed run prints is a command the user can paste back,
    /// and it carries the disk and dry-run choice the run was about.
    #[test]
    fn the_rerun_command_keeps_the_flags_and_the_disk() {
        assert_eq!(rerun_command(&options(false)), "cang disk trim");
        assert_eq!(rerun_command(&options(true)), "cang disk trim --dry-run");
        let with_disk = DiskTrimOptions {
            workspace_disk: Some(std::path::PathBuf::from("/data/work.raw")),
            ..options(true)
        };
        assert_eq!(
            rerun_command(&with_disk),
            "cang disk trim --workspace-disk /data/work.raw --dry-run"
        );
    }

    /// A `--workspace-disk` image is validated, never created: trim on a path
    /// with no image is a typo, and formatting it would be the worst possible
    /// answer.
    #[test]
    fn a_missing_workspace_image_is_refused_without_creating_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("work.raw");
        let options = DiskTrimOptions {
            workspace_disk: Some(path.clone()),
            ..options(true)
        };

        let err = trim_target_with(&options, |path| {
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
        assert!(!path.exists(), "trim must not create the image");
    }

    /// trim attaches the image inside the directory the launch named, never the
    /// directory itself.
    #[test]
    fn trim_attaches_the_image_inside_the_named_directory() {
        let options = DiskTrimOptions {
            workspace_disk: Some(std::path::PathBuf::from("/data/work")),
            ..options(true)
        };
        let target = trim_target_with(&options, |path| {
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
        let task_report = crate::runtime::session::task_control::WorkspaceTaskGateReport {
            stale_task_ids: Vec::new(),
        };
        let path = std::path::Path::new("/state/work/workspace.raw");

        assert_eq!(
            render_report(&options(true), path, &task_report),
            "workspace-disk-would-trim\t/state/work/workspace.raw\n"
        );
        assert_eq!(
            render_report(&options(false), path, &task_report),
            "workspace-disk-trimmed\t/state/work/workspace.raw\n"
        );
    }
}
