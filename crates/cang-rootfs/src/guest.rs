//! The constants the guest half reads.
//!
//! These are guest-visible contract, not implementation detail: the paths are
//! what libkrun's init exposes and binds inside the guest, the label is what the
//! acceptance arms read off the lower's mount line, and the mounted entries are
//! the mount points the farm must never bake in. The host half creates the paths
//! and builds the image from the rest, so both halves read them from here.

/// The rendezvous directory libkrun's init exposes the launch's share under: one
/// directory per graft, at the mount point the guest sees for each.
pub const SHARE_PATH: &str = "/cang-share";

/// Where the status channel lives on the share: `cang-guest-init` bind-mounts it
/// over `/run/cang`, so a status file outlives the guest that wrote it.
pub const SHARE_STATUS_DIR: &str = "/cang-share/status";

/// The image's own btrfs label.
///
/// Guest-visible contract: the acceptance arms read the lower's identity off its
/// mount line (`device+fstype+label`), so a label that changes silently leaves
/// the guest's `/` unattributable.
pub const LABEL: &str = "CANG_ROOT";

/// The top-level entries that stay mounts and are therefore never farmed.
///
/// `/nix` is a mount (the block lower or the host-composed overlay), so a guest
/// write to the store still reaches the host's store, and `/workspace` is a
/// mount, so the guest's tree is still the host's tree. Baking either into the
/// image would shadow the mount the launch is about to graft.
pub const MOUNTED_ENTRIES: [&str; 2] = ["nix", "workspace"];

#[cfg(test)]
mod tests {
    use super::*;

    /// The status channel is a directory *on* the share, so a launch that
    /// exposes the share exposes the channel: the two paths cannot drift apart.
    #[test]
    fn the_status_channel_is_on_the_share() {
        assert!(
            SHARE_STATUS_DIR.starts_with(SHARE_PATH),
            "{SHARE_STATUS_DIR} is not below {SHARE_PATH}"
        );
    }

    /// The mounted entries are top-level names, never paths: they are compared
    /// against the image rootfs's own directory entries.
    #[test]
    fn the_mounted_entries_are_top_level_names() {
        for entry in MOUNTED_ENTRIES {
            assert!(!entry.contains('/'), "{entry} is not a top-level name");
            assert!(!entry.is_empty(), "an empty entry would exclude nothing");
        }
    }
}
