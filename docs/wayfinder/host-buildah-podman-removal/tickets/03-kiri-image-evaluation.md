---
label: wayfinder:research
title: What does `kiri-image` cover, and what would adopting it cost?
status: open
blocked_by: []
claimed_by:
---

## Question

Evaluate upstream `libracoder/kiri`'s `kiri-image` crate (and only closely
related helpers such as `kiri-zstd`) as the host image client for cang. Pin the
commit you inspected and report facts, not a preference:

- license and notice obligations; workspace `publish = false` / version
  `0.0.0`; how cang would pin or vendor it; dependency closure, edition, and
  platform support;
- public API fit: `Store::open` root and locking, `Client::pull`/`pull_with`,
  `Reference` parsing, platform selection, auth/credential/config sources,
  mirrors and insecure registries, registry trust roots, proxy handling;
- image formats: Docker archive (`dockerTools.buildLayeredImage` output), OCI
  layout, `archive::load`/`save`, `layout::import`, and what happens to `.#container`
  archives;
- layer handling: zstd/gzip media types, diff IDs, digest verification,
  `Store::layer_tar` and the uncompressed tar path, error behavior for missing
  or corrupt blobs;
- the extraction gap: `kiri-image` has no rootfs unpacker; `kiri-init`'s
  `crates/kiri-init/src/linux/layers.rs:897-1012` is private to a binary crate.
  Determine what cang must port or reimplement, under which license, and which
  tests prove whiteout/xattr/ownership parity;
- operational costs: process-global config hooks, extra configuration cang must
  translate from container/buildah config, redb state under cang's state root,
  and any conflicts with cang's existing cache layout.

Compare against a small in-tree OCI client using crates already in cang or the
workspace. Deliverable: `notes/03-kiri-image-evaluation.md` with a requirement
versus capability table, exact upstream paths/line numbers and pinned commit,
open risks, and one recommendation (adopt Kiri, in-tree, or hybrid) with its
cost. Do not settle the final implementation choice; ticket 06 does that.
