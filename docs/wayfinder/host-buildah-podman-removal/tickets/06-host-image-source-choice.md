---
label: wayfinder:grilling
title: Which host image-source implementation and cache contract replaces Buildah?
status: resolved
blocked_by: ["01-host-buildah-parity", "02-keep-id-rootfs-probe", "03-kiri-image-evaluation"]
claimed_by: "pi (2026-12-27)"
---

## Question

Choose the replacement image-source implementation and its durable contract,
using ticket 01's parity inventory, ticket 02's keep-id probe, and ticket 03's
Kiri evaluation. Settle:

- adopt `kiri-image` with a ported/upstreamed layer extractor, an in-tree OCI
  client and extractor, or a hybrid, with the reason and the dependency pin;
- the rootfs extraction implementation: where whiteout/opaque handling,
  xattrs/capabilities, hardlinks, uid/gid normalization, and `/nix/store`
  ownership live, and which tests prove parity;
- the namespace owner for extraction, btrfs staging/snapshot/delete, host
  `/nix` lower preparation, and `/nix` overlay mount/unmount; reuse cang's
  keep-id launcher or introduce another helper, based on ticket 02's result;
- cache/store layout under cang's state root, image metadata (digest, image ID,
  OCI config), pull policies, offline behavior, local `.#container` import, and
  how existing Buildah cache entries are migrated, ignored, or refused;
- what leaves `crates/cang/src/runtime/host_tools.rs` and runtime diagnostics
  (`RuntimeTool::Buildah`, `buildah_version`, `buildah_materializer`), and what
  replaces the host helper contract.

Do not implement; record the decisions and the concrete replacement boundary so
ticket 07 and the implementation handoff can proceed.

## Answer

Settled with bob on 2026-12-27, using the parity inventory (notes/01), keep-id
probe (notes/02), and Kiri evaluation (notes/03):

- **Image client:** adopt `kiri-image` from upstream `libracoder/kiri` pinned
  to commit `3d37e029730b0d939c4f1ccd3620c447530bab40` (or a reviewed later
  commit), with its `kiri-proto`/`kiri-zstd` workspace companions and
  Apache-2.0 notice. Cang owns extraction, ownership, cache, btrfs, and overlay.
- **Layer extraction:** adapt Kiri's `untar_in` extraction rules into a
  cang-owned module under Apache-2.0 attribution. Translate OCI whiteouts to
  char `0:0` and opaque directories to `user.overlay.opaque`; filter `trusted.*`
  PAX xattrs; preserve `user.*` and `security.capability`; handle hardlinks,
  symlinks, FIFO, path confinement; skip non-FIFO devices on EPERM; perform the
  uid/gid 0 -> 1 rewrite and `/nix/store` gid 30000/mode 1775 rewrite.
- **Cache layout:** keep the shared digest-keyed rootfs cache at
  `$STATE/cang/microvm/images/btrfs-snapshots/<digest-key>/{rootfs,metadata}`
  and add the `kiri-image` Store under the shared image cache (for example
  `$STATE/cang/microvm/images/oci`). Existing Buildah-created cache entries
  remain readable by digest and metadata; new pulls/imports populate the same
  rootfs cache format.
- **Namespace owner:** extraction, ownership rewrite, btrfs snapshot/delete,
  root-image staging, `/nix` lower build, and `/nix` overlay run in cang's
  keep-id namespace; the stale `buildah unshare` diagnostics and hints are
  rewritten. The host `/nix` overlay option string already includes `userxattr`.
- **Buildah fields:** drop `image_id` and `image_local_digest` where there is no
  equivalent; keep selected reference and manifest/config digests. Rename
  `task_rootfs_materialization:buildah_version` and
  `:buildah_materializer` to source-neutral profile keys (for example
  `image_source_version` and `image_materializer`), and update diagnostics
  docs. Ticket 07 decides `cang images` columns and selectors.
- **Runtime boundary:** remove `RuntimeTool::Buildah` and the host Buildah
  helper contract; `cang` no longer resolves Buildah. Local `.#container`
  archive import uses the new store/import path (mechanics in ticket 07).

Ticket 07 still settles `cang images` list/sync/remove and host-smoke import
surface.
