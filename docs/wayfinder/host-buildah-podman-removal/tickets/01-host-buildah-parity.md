---
label: wayfinder:research
title: Which host Buildah behaviours must a replacement preserve?
status: open
blocked_by: []
claimed_by:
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
