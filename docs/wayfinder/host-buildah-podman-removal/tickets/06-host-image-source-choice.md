---
label: wayfinder:grilling
title: Which host image-source implementation and cache contract replaces Buildah?
status: open
blocked_by: ["01-host-buildah-parity", "02-keep-id-rootfs-probe", "03-kiri-image-evaluation"]
claimed_by:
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
