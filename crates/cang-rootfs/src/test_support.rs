//! Fakes and fixtures the crate's own tests share.
//!
//! Nothing here runs `cp`, `rm` or `mkfs.btrfs`: a test that needs an image gets
//! the smallest byte string [`crate::validate::validate_image`] accepts, and a
//! test that needs a build gets a [`FakeBuilder`] that records the decisions made
//! around it.

use anyhow::{Result, bail};
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};

use crate::image::RootImageBuilder;

/// The smallest byte string `validate_image` accepts: a btrfs superblock at
/// 64 KiB whose magic, `bytenr` and declared size all agree.
pub(crate) const ENTRY_BYTES: usize = 0x1_0080;

pub(crate) fn valid_btrfs_image(len: usize) -> Vec<u8> {
    let superblock = 0x1_0000usize;
    let mut data = vec![0u8; len];
    data[superblock + 0x30..superblock + 0x38].copy_from_slice(&(superblock as u64).to_le_bytes());
    data[superblock + 0x40..superblock + 0x48].copy_from_slice(b"_BHRfS_M");
    data[superblock + 0x70..superblock + 0x78].copy_from_slice(&(len as u64).to_le_bytes());
    data
}

/// Every call the fake builder was handed, so the decisions around it (staging
/// name, temporary image, the farm) can be asserted without running `cp` or
/// `mkfs.btrfs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuildCall {
    pub(crate) source: PathBuf,
    pub(crate) entries: Vec<String>,
    pub(crate) staging: PathBuf,
    pub(crate) tmp: PathBuf,
    pub(crate) label: String,
}

#[derive(Debug, Default)]
pub(crate) struct FakeBuilder {
    pub(crate) calls: RefCell<Vec<BuildCall>>,
    pub(crate) removals: RefCell<Vec<PathBuf>>,
    pub(crate) fail: bool,
    /// `None` writes a valid image; `Some(0)` writes nothing at all.
    pub(crate) write_bytes: Option<usize>,
}

impl FakeBuilder {
    pub(crate) fn failing() -> Self {
        Self {
            fail: true,
            ..Self::default()
        }
    }

    pub(crate) fn writing(bytes: usize) -> Self {
        Self {
            write_bytes: Some(bytes),
            ..Self::default()
        }
    }

    pub(crate) fn call_count(&self) -> usize {
        self.calls.borrow().len()
    }

    pub(crate) fn removal_count(&self) -> usize {
        self.removals.borrow().len()
    }
}

impl RootImageBuilder for FakeBuilder {
    fn build_image(
        &self,
        source_rootfs: &Path,
        entries: &[String],
        staging: &Path,
        tmp_image: &Path,
        label: &str,
    ) -> Result<()> {
        self.calls.borrow_mut().push(BuildCall {
            source: source_rootfs.to_path_buf(),
            entries: entries.to_vec(),
            staging: staging.to_path_buf(),
            tmp: tmp_image.to_path_buf(),
            label: label.to_owned(),
        });
        // A real build creates the staging tree first, then the image. The
        // failure path leaves both behind, so the caller's cleanup is what the
        // assertions see.
        fs::create_dir_all(staging.join("etc")).expect("staging tree");
        if self.fail {
            fs::write(tmp_image, b"half an image").expect("partial image");
            bail!("cp failed with exit status: 1");
        }
        let bytes = match self.write_bytes {
            Some(bytes) => vec![0u8; bytes],
            None => valid_btrfs_image(ENTRY_BYTES),
        };
        fs::write(tmp_image, bytes).expect("fake image");
        Ok(())
    }

    fn remove_staging(&self, staging: &Path) -> Result<()> {
        self.removals.borrow_mut().push(staging.to_path_buf());
        match fs::remove_dir_all(staging) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

/// A builder that reports an image it cannot validate, so the install step's
/// refusal can be asserted on its own.
pub(crate) struct InvalidImageBuilder;

impl RootImageBuilder for InvalidImageBuilder {
    fn build_image(
        &self,
        _source_rootfs: &Path,
        _entries: &[String],
        staging: &Path,
        tmp_image: &Path,
        _label: &str,
    ) -> Result<()> {
        fs::create_dir_all(staging).expect("staging tree");
        fs::write(tmp_image, b"not a btrfs image").expect("invalid image");
        Ok(())
    }

    fn remove_staging(&self, staging: &Path) -> Result<()> {
        let _ = fs::remove_dir_all(staging);
        Ok(())
    }
}

/// The digest-keyed cache entry cang materialises:
/// `<snapshots>/sha256-feedface/rootfs/{nix,workspace,...}`.
pub(crate) fn cache_rootfs(temp: &tempfile::TempDir, entries: &[&str]) -> PathBuf {
    let rootfs = temp
        .path()
        .join("btrfs-snapshots")
        .join("sha256-feedface")
        .join("rootfs");
    fs::create_dir_all(rootfs.join("nix").join("store")).expect("image store");
    fs::create_dir_all(rootfs.join("workspace")).expect("image workspace");
    for entry in entries {
        fs::create_dir_all(rootfs.join(entry)).expect("farm entry");
    }
    rootfs
}

pub(crate) fn image_cache_dir(temp: &tempfile::TempDir) -> PathBuf {
    temp.path()
        .join("btrfs-snapshots")
        .join(crate::image::DIR_NAME)
}

/// The identity the fixture cache entry is keyed by.
pub(crate) const IDENTITY: &str = "sha256-feedface";
