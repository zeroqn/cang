---
label: wayfinder:research
title: Which host Buildah behaviours must a replacement preserve?
status: resolved
blocked_by: []
claimed_by: "pi (2026-12-27)"
---

## Question

Inventory every host Buildah behavior that a Buildah-free cang must preserve,
replace, or deliberately drop. Read the host code, not only the image-source
module. Cover at least:

- reference and pull policy: default image selection, `--pull-latest`,
  `--pull=missing/always/never`, digest lookup, local `localhost/cang:latest`,
  Buildah inventory selectors, and image ID/digest matching;
- materialization: `buildah from`, `inspect`, `mount`, `umount`, `rm`, OCI
  process-config extraction, image cache metadata, and `find_cang_guest_init`;
- filesystem ownership: rootfs uid/gid normalization, the `/nix/store` 1:1
  rewrite, task btrfs snapshot and delete, root-image preparation, and workspace
  disk resize;
- `/nix`: Buildah storage-namespace lower preparation, host overlay mount and
  unmount in the VM worker namespace, and error/cleanup paths;
- image cache surface: `cang images list/sync/remove`, the Buildah-aligned
  table columns, dry-run and guarded local `rmi` behavior;
- diagnostics/profile keys that expose Buildah names (`buildah_version`,
  `buildah_materializer`) and any compatibility error text.

Separate what users observe (the required behavior) from what is an artifact of
Buildah's storage namespace (`buildah unshare`, Buildah inventory, mount
lifetime). For each required behavior, give `path:line` evidence and say how it
can be tested on a host without Buildah. Deliverable:
`notes/01-host-buildah-parity.md`. Do not choose an implementation here.

## Answer

The host Buildah surface is an image-source/storage-namespace dependency, not a
Podman dependency. `notes/01-host-buildah-parity.md` records the parity
inventory. The required behaviour splits into five areas:

1. **Selection/pull/digest** (`image_source/mod.rs:31-46,352-683`): local
   `localhost/cang:latest` first, canonical fallback, refresh, explicit
   reference, digest reference, pull policies, digest/local-digest/image-id
   fields, and OCI process config.
2. **Materialization/cache/ownership** (`image_source/mod.rs:209-349,811-998`;
   `task/mod.rs:188-409`): early tool check, digest-keyed btrfs cache with
   metadata and `hit`/`miss-populated`/`miss-rebuilt`/`direct-uncached`
   profiles, guest-init discovery, recursive uid/gid 0 -> 1 rewrite,
   `/nix/store` gid 30000 mode 1775, snapshot/cleanup, and preserve-debug.
3. **Root image and `/nix`** (`root_image.rs`; `nix_lower.rs`;
   `nix_overlay.rs`): root-image staging and `mkfs.btrfs`, `/nix` lower image
   build, overlay options with `userxattr`, mount/unmount and cleanup. The host
   overlay already runs in the VM worker's keep-id namespace; its error text
   still names `buildah unshare`.
4. **`cang images`** (`commands.rs`): cache list columns/statuses, selector
   resolution, sync staging, dry-run/real removal, and digest-guarded local
   `buildah rmi`. Buildah inventory rows and `buildah rmi` are artifacts to
   decide in ticket 07.
5. **Diagnostics and smoke tooling**: `buildah_version`/`buildah_materializer`
   profile keys and Buildah-named errors; host smoke scripts load the guest
   image with Podman/Buildah.

The main unmeasured premise is ticket 02: whether cang's keep-id namespace can
own extraction, whiteouts/xattrs, btrfs snapshots, and the `/nix` overlay
without Buildah's storage namespace. Implementation choice stays in ticket 06;
CLI/smoke contract stays in ticket 07.
