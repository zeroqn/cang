//! The superblock check every root image passes before it is attached, and
//! before a built one is installed under the name a later launch reuses.

use anyhow::Result;
use std::path::Path;

/// The root image a launch is handed: a regular file whose superblock is btrfs.
///
/// Refused with the reason in the message, because the alternative is what an
/// earlier build did: attach whatever the caller named and let the guest fail
/// somewhere past the pivot with a mount error that names neither the file nor
/// the problem.
// The superblock starts at 64 KiB; its magic sits 0x40 into `struct
// btrfs_super_block` (csum[32], fsid[16], bytenr, flags, then magic), so the
// eight bytes to compare are at 0x1_0040.
const BTRFS_SUPERBLOCK_OFFSET: u64 = 0x1_0040;
const BTRFS_MAGIC: &[u8; 8] = b"_BHRfS_M";
/// `struct btrfs_super_block`'s own offset in the image: the magic's offset less
/// the 0x40 the fields before it take.
const BTRFS_SUPERBLOCK_START: u64 = 0x1_0000;

pub fn validate_image(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        anyhow::anyhow!(
            "root image '{}' does not exist or cannot be read: {error}",
            path.display()
        )
    })?;
    if !metadata.file_type().is_file() {
        anyhow::bail!(
            "root image '{}' is not a regular file (a directory, symlink or device is refused)",
            path.display()
        );
    }
    let mut file = std::fs::File::open(path).map_err(|error| {
        anyhow::anyhow!("root image '{}' cannot be opened: {error}", path.display())
    })?;
    let mut magic = [0_u8; 8];
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(BTRFS_SUPERBLOCK_OFFSET))
        .and_then(|_| file.read_exact(&mut magic))
        .map_err(|error| {
            anyhow::anyhow!(
                "root image '{}' is too small to hold a btrfs superblock: {error}",
                path.display()
            )
        })?;
    if &magic != BTRFS_MAGIC {
        anyhow::bail!(
            "root image '{}' is not a btrfs filesystem (bad superblock magic at 64 KiB); \
             build it with `mkfs.btrfs --rootdir`",
            path.display()
        );
    }
    // The magic surviving is not the superblock surviving: a damaged superblock
    // keeps its magic and loses everything around it, and the mount then fails
    // inside the guest, past the pivot, naming neither the file nor the damage.
    // `bytenr` must be this superblock's own offset and the declared size must fit
    // the file (struct btrfs_super_block: bytenr at 0x30, total_bytes at 0x70).
    let mut head = [0_u8; 0x78];
    file.seek(SeekFrom::Start(BTRFS_SUPERBLOCK_START))
        .and_then(|_| file.read_exact(&mut head))
        .map_err(|error| {
            anyhow::anyhow!(
                "root image '{}' is too small to hold a btrfs superblock: {error}",
                path.display()
            )
        })?;
    let bytenr = u64::from_le_bytes(head[0x30..0x38].try_into().expect("8 bytes"));
    let total_bytes = u64::from_le_bytes(head[0x70..0x78].try_into().expect("8 bytes"));
    if bytenr != BTRFS_SUPERBLOCK_START {
        anyhow::bail!(
            "root image '{}' has a corrupt btrfs superblock (bytenr {bytenr}, expected \
             {}): the magic survived but the superblock did not",
            path.display(),
            BTRFS_SUPERBLOCK_START
        );
    }
    if total_bytes > metadata.len() {
        anyhow::bail!(
            "root image '{}' is truncated or corrupt: its superblock declares \
             {total_bytes} bytes and the file is {} bytes",
            path.display(),
            metadata.len()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{ENTRY_BYTES, valid_btrfs_image};
    use std::fs;

    /// Each way a file can look like an image and not be one is refused by name,
    /// before anything is attached: the guest would otherwise fail past the pivot.
    #[test]
    fn every_unusable_image_is_refused_by_name() {
        let temp = tempfile::tempdir().expect("tempdir");
        let image = temp.path().join("root.raw");

        let err = validate_image(&image).expect_err("a missing image is refused");
        assert!(format!("{err:#}").contains("does not exist"), "{err:#}");

        let directory = temp.path().join("directory.raw");
        fs::create_dir(&directory).expect("directory");
        let err = validate_image(&directory).expect_err("a directory is refused");
        assert!(
            format!("{err:#}").contains("is not a regular file"),
            "{err:#}"
        );

        fs::write(&image, b"not a btrfs image").expect("short image");
        let err = validate_image(&image).expect_err("a short file is refused");
        assert!(
            format!("{err:#}").contains("too small to hold a btrfs superblock"),
            "{err:#}"
        );

        // The magic is right and the superblock's own offset is not: a damaged
        // superblock that a magic-only check would accept.
        let mut damaged = valid_btrfs_image(ENTRY_BYTES);
        let start = BTRFS_SUPERBLOCK_START as usize;
        damaged[start + 0x30..start + 0x38].copy_from_slice(&0_u64.to_le_bytes());
        fs::write(&image, &damaged).expect("damaged image");
        let err = validate_image(&image).expect_err("a corrupt superblock is refused");
        assert!(
            format!("{err:#}").contains("corrupt btrfs superblock"),
            "{err:#}"
        );

        // The superblock declares more bytes than the file holds.
        let mut truncated = valid_btrfs_image(ENTRY_BYTES);
        truncated[start + 0x70..start + 0x78].copy_from_slice(&(0x2_0000_u64).to_le_bytes());
        fs::write(&image, &truncated).expect("truncated image");
        let err = validate_image(&image).expect_err("a truncated image is refused");
        assert!(
            format!("{err:#}").contains("is truncated or corrupt"),
            "{err:#}"
        );

        fs::write(&image, valid_btrfs_image(ENTRY_BYTES)).expect("valid image");
        validate_image(&image).expect("a valid image is accepted");
    }
}
