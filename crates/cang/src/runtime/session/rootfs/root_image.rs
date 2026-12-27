//! The guest's root image as this session builds it.
//!
//! The decisions, the cache and the refusal are the `cang-rootfs` crate's
//! ([`cang_rootfs::image`]): identity, farm selection, staging, reuse, the atomic
//! rename into place, and the hold that stops a rebuild underneath a live guest.
//! What is left here is the session's half of that:
//!
//! - where the farm's source comes from - the digest-keyed image cache entry this
//!   launch's `/nix` overlay already materialised, so there is no second
//!   materialisation;
//! - what the image is built *by* - `cp`, `mkfs.btrfs` and `rm` inside cang's
//!   keep-id user namespace, because the farm's materialised rootfs belongs to
//!   the namespace's own uids;
//! - and the disk id the launcher looks the attachment up by.
//!
//! The refusal's shape lives in the crate too, so a launch that wanted a block
//! root never gets a share root instead: see [`cang_rootfs::image`] and
//! [`cang_rootfs::OPT_OUT_FLAG`].

use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use cang_rootfs::image::{self, RootImageBuilder, RootImageDisk};
use cang_rootfs::mode::RootMode;

use crate::runtime::host_tools::{RuntimeTool, runtime_tool_program};
use crate::runtime::launch::components::persistent_disks::nix_lower::{
    mkfs_args, run_in_keep_id_namespace,
};
use crate::runtime::launch::config::{DiskAttachment, HostNixOverlay, ROOT_IMAGE_DISK_ID};

/// `cp` is coreutils, not one of cang's packaged helpers: it is resolved from
/// `PATH` and only ever runs inside cang's keep-id user namespace.
const COPY_PROGRAM: &str = "cp";
/// `rm` is coreutils too, and runs in the keep-id namespace for the same reason
/// the copy does: the staged tree is owned by the image's own uids.
const REMOVE_PROGRAM: &str = "rm";

/// One launch's root image, with the hold that stops it being rebuilt underneath
/// a live guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RootImage(cang_rootfs::RootImage);

impl RootImage {
    pub(crate) fn disk(&self) -> &RootImageDisk {
        self.0.disk()
    }

    /// The read-only attachment the launcher composes the guest's root from.
    pub(crate) fn attachment(&self) -> DiskAttachment {
        attachment(self.0.disk())
    }
}

/// The read-only attachment that turns one image into the launch's root disk.
///
/// Its id is what the launcher looks the disk up by, so it is the constant and
/// never the identity: the device name follows the disk's attachment order.
fn attachment(disk: &RootImageDisk) -> DiskAttachment {
    DiskAttachment {
        id: ROOT_IMAGE_DISK_ID.to_owned(),
        path: disk.path.clone(),
        read_only: true,
    }
}

/// Entry point for a launch's guest root.
///
/// `want_block_root` is the launch's own decision (`--no-block-root` or
/// `[root] block = false` turn it off); `Ok(None)` means the launch keeps the
/// host-composed virtio-fs root and builds nothing. Every other failure is the
/// crate's refusal: a launch that wanted a block root does not get a share root
/// instead. `intent` is the same digest-keyed image generation the `/nix`
/// overlay is built from.
pub(crate) fn prepare_block_root(
    intent: &HostNixOverlay,
    want_block_root: bool,
) -> Result<Option<RootImage>> {
    let mode = if want_block_root {
        RootMode::Block
    } else {
        RootMode::VirtioFs
    };
    if !mode.is_block() {
        tracing::debug!(
            "cang: the launch asked for no block root; the guest root stays on the share"
        );
    }
    let prepared = image::prepare_root_with(
        mode,
        &source_rootfs(intent),
        &intent.digest_key,
        &HostRootImageBuilder,
    )?;
    let Some(disk) = prepared.as_ref().map(cang_rootfs::RootImage::disk) else {
        return Ok(None);
    };
    tracing::info!(
        image = %disk.path.display(),
        identity = %disk.identity,
        entries = disk.entries,
        status = disk.status.as_str(),
        "cang guest root: read-only farm image on virtio-blk"
    );
    Ok(prepared.map(RootImage))
}

/// `<cache>/<digest_key>/rootfs`, derived from the `/nix` overlay's lowerdir
/// (`.../rootfs/nix`): the digest-keyed image cache entry the launch already has.
fn source_rootfs(intent: &HostNixOverlay) -> PathBuf {
    intent
        .lowerdir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| intent.lowerdir.clone())
}

/// The host's half of a build: the crate decides what an image is and when one is
/// built, and this runs `cp`/`mkfs.btrfs`/`rm` inside the storage namespace.
#[derive(Debug, Clone, Copy)]
struct HostRootImageBuilder;

impl RootImageBuilder for HostRootImageBuilder {
    fn build_image(
        &self,
        source_rootfs: &Path,
        entries: &[String],
        staging: &Path,
        tmp_image: &Path,
        label: &str,
    ) -> Result<()> {
        // The caller clears a leftover tree (through `remove_staging`, in the
        // namespace); this only has to make sure the directory exists.
        std::fs::create_dir_all(staging)
            .with_context(|| format!("failed to create '{}'", staging.display()))?;
        let copy = image::staging_copy_args(source_rootfs, entries, staging);
        run_in_keep_id_namespace(OsStr::new(COPY_PROGRAM), &copy).with_context(|| {
            format!(
                "failed to stage the farm '{}' into '{}'",
                source_rootfs.display(),
                staging.display()
            )
        })?;
        let args = mkfs_args(staging, tmp_image, label);
        run_in_keep_id_namespace(runtime_tool_program(RuntimeTool::MkfsBtrfs), &args).with_context(
            || {
                format!(
                    "mkfs.btrfs failed while building the guest root image '{}' from '{}'",
                    tmp_image.display(),
                    staging.display()
                )
            },
        )
    }

    fn remove_staging(&self, staging: &Path) -> Result<()> {
        if std::fs::symlink_metadata(staging).is_err() {
            return Ok(());
        }
        let args = vec!["-rf".to_owned(), staging.display().to_string()];
        let removed = run_in_keep_id_namespace(OsStr::new(REMOVE_PROGRAM), &args)
            .with_context(|| format!("failed to remove the staging tree '{}'", staging.display()));
        // Cleaning up after a build is never the reason a launch fails, so the
        // crate discards this result; reporting it is the builder's, because the
        // builder is the side that knows why its own removal did not run.
        if let Err(err) = &removed {
            tracing::warn!(
                staging = %staging.display(),
                error = %format!("{err:#}"),
                "could not remove the guest root staging tree"
            );
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cang_rootfs::guest::LABEL;
    use cang_rootfs::image::RootImageStatus;

    /// The image disk the crate hands over, as the session sees it.
    fn disk() -> RootImageDisk {
        RootImageDisk {
            path: PathBuf::from("/state/btrfs-snapshots/root-images/sha256-feedface.raw"),
            label: LABEL.to_owned(),
            identity: "sha256-feedface".to_owned(),
            entries: 2,
            status: RootImageStatus::Built,
        }
    }

    fn overlay(rootfs: &Path, temp: &tempfile::TempDir) -> HostNixOverlay {
        let generation = temp.path().join("workspace").join("nix-overlay");
        HostNixOverlay {
            selected_reference: "localhost/cang:latest".to_owned(),
            image_digest: "sha256:feedface".to_owned(),
            digest_key: "sha256-feedface".to_owned(),
            lowerdir: rootfs.join("nix"),
            upperdir: generation.join("upper"),
            workdir: generation.join("work"),
            mergeddir: generation.join("merged"),
        }
    }

    #[test]
    fn the_attachment_is_the_launcher_contract() {
        let disk = disk();

        let attachment = attachment(&disk);

        assert_eq!(attachment.id, ROOT_IMAGE_DISK_ID);
        assert!(attachment.read_only, "the farm image is never written");
        assert_eq!(attachment.path, disk.path);
    }

    /// `--no-block-root` never reaches the crate: the session decides, and a
    /// decision not to build one is not a failure.
    #[test]
    fn the_opt_out_is_a_decision_at_the_session_boundary() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rootfs = temp
            .path()
            .join("btrfs-snapshots")
            .join("sha256-feedface")
            .join("rootfs");

        let image = prepare_block_root(&overlay(&rootfs, &temp), false)
            .expect("the opt-out is a decision, not a failure");

        assert!(image.is_none());
    }
}
