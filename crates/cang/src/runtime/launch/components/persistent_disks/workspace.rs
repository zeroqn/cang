//! The workspace disk's cang-side edge.
//!
//! The disk itself - identity, label, creation size, the auto-grow policy, the
//! block-device path, and the image mechanics it shares with the state-root disks -
//! lives in `cang-workspace-disk` (`cang_workspace_disk::workspace`), re-exported
//! here so the rest of the tree keeps its vocabulary.
//!
//! Two things stay: the `DiskAttachment` a launch consumes (a launch-config shape,
//! not a disk fact), and the user-namespace seam the operations will run under
//! (`docs/wayfinder/workspace-disk-protection`, ticket 04).
//!
//! The guest env contract (`ID_ENV`, `LABEL_ENV`) is the crate's and is imported
//! from the crate where a test asserts on it, rather than re-exported here.

pub(crate) use cang_workspace_disk::workspace::{
    AUTO_GROW_FREE_PERCENT, AUTO_GROW_HOST_HEADROOM_FACTOR, AutoGrowDecision, Backing, ID, LABEL,
    WorkspaceDisk, WorkspaceDiskStatus, WorkspaceRequest, block_device_size_for_cli,
    canonical_disk_path, env_pairs, grow_existing_at_least_with_runner, plan_auto_grow,
    prepare_with_runner, size_for, validate_existing_with_runner,
};

use crate::runtime::launch::config::DiskAttachment;

pub(crate) fn attachment(disk: &WorkspaceDisk) -> DiskAttachment {
    DiskAttachment {
        id: ID.to_owned(),
        path: disk.path.clone(),
        read_only: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cang_workspace_disk::workspace::{ID_ENV, LABEL_ENV};
    use std::path::PathBuf;

    #[test]
    fn env_and_attachment_name_the_disk() {
        let disk = WorkspaceDisk {
            path: PathBuf::from("/tmp/work.raw"),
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
}
