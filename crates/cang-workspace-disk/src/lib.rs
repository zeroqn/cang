//! The workspace disk: `/workspace` as a btrfs image on a host file.
//!
//! `--workspace-disk` replaces the host-directory virtio-fs share with a btrfs
//! tree the guest mounts itself: sources, `target/` and the cargo home all live
//! inside it, so what a build writes never crosses FUSE.
//!
//! Two halves, one concern:
//!
//! * [`raw_btrfs`] is the image mechanics - which file an image is, how a new one
//!   is created and formatted, how an existing one is validated and grown - over
//!   the [`raw_btrfs::RawImageCommandRunner`] seam, so no test needs `mkfs.btrfs`;
//! * [`workspace`] is the workspace disk itself: its identity and label, the
//!   creation size, the auto-grow policy, and the block-device path that cang
//!   attaches but never creates or grows.
//!
//! What stays with the caller (this crate must not depend on it): the host
//! implementation of the command seam (`mkfs.btrfs` and `blkid` resolved through
//! cang's `host_tools`), the `DiskAttachment` shape a launch consumes, and the
//! user-namespace wrapper the operations are run under - see
//! `docs/wayfinder/workspace-disk-protection/`.

pub mod raw_btrfs;
pub mod workspace;
