//! The guest's root: how a launch composes `/`, and the read-only btrfs *farm*
//! image a block launch composes it from.
//!
//! There are exactly two shapes, as [`RootMode`]:
//!
//! - [`RootMode::VirtioFs`] - one host-composed virtio-fs export is `/`, which is
//!   what `--no-block-root` keeps.
//! - [`RootMode::Block`] - the default: libkrun's init mounts a read-only btrfs
//!   image as an overlayfs lower, over a tmpfs upper capped at a quarter of the
//!   guest's RAM ([`plan::upper_mib`]), and pivots into the composed root. This
//!   crate builds that image and owns the plan the composition exists by.
//!
//! # What is in the image, and what is not
//!
//! The image is a *farm*: every top-level entry of the image's rootfs except the
//! two that stay mounts ([`guest::MOUNTED_ENTRIES`]). `/nix` is a mount (the
//! block lower or the host-composed overlay), so a guest write to the store still
//! reaches the host's store, and `/workspace` is a mount, so the guest's tree is
//! still the host's tree. Baking either into the image would shadow the mount the
//! launch is about to graft.
//!
//! # One contract, two halves
//!
//! The host CLI decides and builds; the guest's own init composes the root from
//! the disk it is handed. Both read the same constants and the same rules from
//! here - [`guest`] for the paths and the label the guest sees, [`plan`] for the
//! upper's size and the paths to bind, [`validate`] for what "a usable image"
//! means - so neither half can drift from the other without a compile error.
//!
//! What is deliberately *not* here is execution: running `cp` and `mkfs.btrfs`
//! inside the Buildah storage namespace needs the host's own tool resolution, and
//! mounting the share inside the guest needs the guest's mount helpers. The build
//! is a [`image::RootImageBuilder`] the host implements, and the mount is the
//! guest's.
//!
//! # There is no silent fallback
//!
//! [`mode::OPT_OUT_FLAG`] (`--no-block-root`, or `[root] block = false`) keeps the
//! old virtio-fs root. A launch that did *not* ask for that and whose farm cannot
//! be built or validated fails with a refusal that names what failed and names the
//! flag as the way out: a guest whose `/` is quietly a different shape from the
//! one the launch decided is worse than a launch that refuses.

pub mod guest;
pub mod image;
pub mod mode;
pub mod plan;
pub mod validate;

#[cfg(test)]
mod test_support;

pub use image::{RootImage, RootImageBuilder, RootImageDisk, RootImageStatus};
pub use mode::{OPT_OUT_FLAG, RootMode};
