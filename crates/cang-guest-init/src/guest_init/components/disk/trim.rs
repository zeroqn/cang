//! `cang-guest-init internal workspace trim`: discard a workspace image's free
//! blocks to the host with `fstrim`.
//!
//! Deleting files inside the guest only frees space in the guest's btrfs
//! filesystem; the image's logical size never shrinks. The workspace image is a
//! raw disk the host cannot mount rootless, so discarding its free blocks needs a
//! guest: one narrow maintenance VM that mounts the disk, runs `fstrim` as root,
//! and unmounts it again. The host names the mount point and the disk identity,
//! because only it knows the image this workspace uses.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::guest_init::command;

/// The layout one trim run operates on: the disk to mount and where the
/// maintenance VM mounts it. The host names both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct TrimLayout {
    /// Where the disk is mounted inside this maintenance VM.
    pub(in crate::guest_init) mount: PathBuf,
    /// The btrfs label and the cang disk id of the image to find.
    pub(in crate::guest_init) disk_label: String,
    pub(in crate::guest_init) disk_id: String,
}

pub(in crate::guest_init) fn run(dry_run: bool, layout: &TrimLayout) -> Result<()> {
    run_with_ops(dry_run, layout, &SystemTrimOps)
}

fn run_with_ops(dry_run: bool, layout: &TrimLayout, ops: &impl TrimOps) -> Result<()> {
    let mount = layout.mount.as_path();
    let disk = ops.find_disk(&layout.disk_label, &layout.disk_id)?;
    ops.create_dir_all(mount)?;
    let was_mounted = ops.is_mounted(mount)?;
    if !was_mounted {
        ops.mount_btrfs(&disk, mount)
            .with_context(|| format!("failed to mount the disk at '{}'", mount.display()))?;
    }
    let trimmed = ops
        .fstrim(mount, dry_run)
        .with_context(|| format!("failed to trim the filesystem at '{}'", mount.display()));
    if !was_mounted {
        let unmounted = ops
            .unmount(mount)
            .with_context(|| format!("failed to unmount the disk at '{}'", mount.display()));
        // A failed trim is the more useful error; a failed unmount still matters,
        // because the maintenance VM is about to exit with its status.
        return match (trimmed, unmounted) {
            (Err(err), _) => Err(err),
            (Ok(()), Err(err)) => Err(err),
            (Ok(()), Ok(())) => Ok(()),
        };
    }
    trimmed
}

trait TrimOps {
    fn find_disk(&self, label: &str, id: &str) -> Result<PathBuf>;
    fn create_dir_all(&self, path: &Path) -> Result<()>;
    fn is_mounted(&self, path: &Path) -> Result<bool>;
    fn mount_btrfs(&self, disk: &Path, mount: &Path) -> Result<()>;
    fn fstrim(&self, mount: &Path, dry_run: bool) -> Result<()>;
    fn unmount(&self, mount: &Path) -> Result<()>;
}

#[derive(Debug, Clone, Copy)]
struct SystemTrimOps;

impl TrimOps for SystemTrimOps {
    fn find_disk(&self, label: &str, id: &str) -> Result<PathBuf> {
        crate::guest_init::components::disk::btrfs::find_labeled_disk(label, id)
    }

    fn create_dir_all(&self, path: &Path) -> Result<()> {
        crate::guest_init::fs::create_dir_all(path)
    }

    fn is_mounted(&self, path: &Path) -> Result<bool> {
        command::status_ok("findmnt", &["-rn", path_str(path)?])
    }

    fn mount_btrfs(&self, disk: &Path, mount: &Path) -> Result<()> {
        command::run("mount", &["-t", "btrfs", path_str(disk)?, path_str(mount)?])
    }

    fn fstrim(&self, mount: &Path, dry_run: bool) -> Result<()> {
        if dry_run {
            command::run("fstrim", &["--dry-run", "--verbose", path_str(mount)?])
        } else {
            command::run("fstrim", &["--verbose", path_str(mount)?])
        }
    }

    fn unmount(&self, mount: &Path) -> Result<()> {
        command::run("umount", &[path_str(mount)?])
    }
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow::anyhow!("path '{}' is not valid UTF-8", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn layout() -> TrimLayout {
        TrimLayout {
            mount: PathBuf::from("/run/cang/trim-workspace"),
            disk_label: "CANG_WORKSPACE".to_owned(),
            disk_id: "cang-workspace".to_owned(),
        }
    }

    struct FakeTrimOps {
        mounted: bool,
        fstrim_error: Option<String>,
        unmount_error: Option<String>,
        operations: RefCell<Vec<String>>,
    }

    impl FakeTrimOps {
        fn new(mounted: bool) -> Self {
            Self {
                mounted,
                fstrim_error: None,
                unmount_error: None,
                operations: RefCell::new(Vec::new()),
            }
        }

        fn record(&self, operation: impl Into<String>) {
            self.operations.borrow_mut().push(operation.into());
        }
    }

    impl TrimOps for FakeTrimOps {
        fn find_disk(&self, label: &str, id: &str) -> Result<PathBuf> {
            self.record(format!("find:{label}:{id}"));
            Ok(PathBuf::from("/dev/vdb"))
        }

        fn create_dir_all(&self, path: &Path) -> Result<()> {
            self.record(format!("mkdir:{}", path.display()));
            Ok(())
        }

        fn is_mounted(&self, path: &Path) -> Result<bool> {
            self.record(format!("findmnt:{}", path.display()));
            Ok(self.mounted)
        }

        fn mount_btrfs(&self, disk: &Path, mount: &Path) -> Result<()> {
            self.record(format!("mount:{}:{}", disk.display(), mount.display()));
            Ok(())
        }

        fn fstrim(&self, mount: &Path, dry_run: bool) -> Result<()> {
            self.record(format!(
                "fstrim:{}:{}",
                if dry_run { "dry" } else { "real" },
                mount.display()
            ));
            match &self.fstrim_error {
                Some(message) => Err(anyhow::anyhow!("{message}")),
                None => Ok(()),
            }
        }

        fn unmount(&self, mount: &Path) -> Result<()> {
            self.record(format!("umount:{}", mount.display()));
            match &self.unmount_error {
                Some(message) => Err(anyhow::anyhow!("{message}")),
                None => Ok(()),
            }
        }
    }

    #[test]
    fn trim_finds_the_disk_mounts_trims_and_unmounts() {
        let ops = FakeTrimOps::new(false);

        run_with_ops(false, &layout(), &ops).expect("trim should succeed");

        assert_eq!(
            ops.operations.borrow().as_slice(),
            [
                "find:CANG_WORKSPACE:cang-workspace",
                "mkdir:/run/cang/trim-workspace",
                "findmnt:/run/cang/trim-workspace",
                "mount:/dev/vdb:/run/cang/trim-workspace",
                "fstrim:real:/run/cang/trim-workspace",
                "umount:/run/cang/trim-workspace",
            ]
        );
    }

    #[test]
    fn trim_dry_run_asks_fstrim_for_a_preview() {
        let ops = FakeTrimOps::new(false);

        run_with_ops(true, &layout(), &ops).expect("dry run should succeed");

        assert_eq!(
            ops.operations.borrow().as_slice(),
            [
                "find:CANG_WORKSPACE:cang-workspace",
                "mkdir:/run/cang/trim-workspace",
                "findmnt:/run/cang/trim-workspace",
                "mount:/dev/vdb:/run/cang/trim-workspace",
                "fstrim:dry:/run/cang/trim-workspace",
                "umount:/run/cang/trim-workspace",
            ]
        );
    }

    #[test]
    fn trim_reuses_a_pre_mounted_path_without_unmounting() {
        let ops = FakeTrimOps::new(true);

        run_with_ops(false, &layout(), &ops).expect("trim should succeed");

        assert_eq!(
            ops.operations.borrow().as_slice(),
            [
                "find:CANG_WORKSPACE:cang-workspace",
                "mkdir:/run/cang/trim-workspace",
                "findmnt:/run/cang/trim-workspace",
                "fstrim:real:/run/cang/trim-workspace",
            ]
        );
    }

    /// A failed fstrim still unmounts the disk this run mounted, and the fstrim
    /// failure stays the primary error even when the unmount also fails.
    #[test]
    fn a_fstrim_failure_still_unmounts_and_keeps_the_fstrim_error_primary() {
        let mut ops = FakeTrimOps::new(false);
        ops.fstrim_error = Some("fstrim exited with status 1".to_owned());
        ops.unmount_error = Some("umount exited with status 1".to_owned());

        let err = run_with_ops(false, &layout(), &ops).expect_err("trim must fail");
        let message = format!("{err:#}");

        assert!(
            message.contains("failed to trim the filesystem"),
            "{message}"
        );
        assert!(message.contains("fstrim exited with status 1"), "{message}");
        assert!(
            !message.contains("failed to unmount"),
            "the trim failure is primary: {message}"
        );
        assert_eq!(
            ops.operations.borrow().last().map(String::as_str),
            Some("umount:/run/cang/trim-workspace")
        );
    }

    #[test]
    fn an_unmount_failure_after_a_successful_trim_is_reported() {
        let mut ops = FakeTrimOps::new(false);
        ops.unmount_error = Some("umount exited with status 1".to_owned());

        let err = run_with_ops(false, &layout(), &ops).expect_err("trim must fail");
        let message = format!("{err:#}");

        assert!(message.contains("failed to unmount the disk"), "{message}");
    }
}
