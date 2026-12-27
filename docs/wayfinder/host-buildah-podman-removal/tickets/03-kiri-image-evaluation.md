---
label: wayfinder:research
title: What does `kiri-image` cover, and what would adopting it cost?
status: resolved
blocked_by: []
claimed_by: "pi (2026-12-27)"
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

## Answer

`notes/03-kiri-image-evaluation.md` evaluates upstream `libracoder/kiri` at
commit `3d37e029730b0d939c4f1ccd3620c447530bab40` (2026-12-27). `kiri-image` is
an Apache-2.0 library crate, `publish = false` / version `0.0.0`, with registry
pull/push, reference and platform parsing, auth/credentials, mirrors and
insecure registries, a `redb`-backed content-addressed blob store with locking,
digest/diff-ID verification, zstd/gzip handling, Docker archive and OCI layout
import/export, and OCI process config (`RunConfig`). It does not extract a
rootfs; extraction lives privately in the binary crate `kiri-init`
(`linux/layers.rs:887-1012`). It does not provide btrfs snapshots, cang's
ownership rewrite, `/nix` overlay, or Buildah-compatible image IDs.

Adopting it costs a pinned workspace dependency (it also pulls `kiri-proto` and
`kiri-zstd`), process-global config/proxy hooks (`set_config_source`,
`set_proxy_source`), an explicit `Store::open` root under cang state, and a
ported or new layer extractor. It saves implementing registry/auth/TLS and
verified archive handling. The evidence supports a hybrid recommendation:
`kiri-image` for references/pull/import/blob verification, cang-owned layer
extraction, ownership, cache, and btrfs/overlay. No cang build, live pull, or
`.#container` import was run; those remain ticket 06 work.
