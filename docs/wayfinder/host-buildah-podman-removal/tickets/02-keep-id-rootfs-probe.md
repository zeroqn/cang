---
label: wayfinder:prototype
title: Can cang extract an OCI rootfs and compose the host path in its keep-id namespace without Buildah?
status: open
blocked_by: []
claimed_by:
---

## Question

Probe the central premise of the Buildah removal in scratch. If cang has no
Buildah storage namespace, can its existing keep-id user namespace own the whole
host filesystem path?

Use the namespace shape cang already launches with
(`crates/cang/src/runtime/session/supervisor/identity.rs:114-137`, plus the
mount/propagation options in `crates/cang/src/runtime/maintenance/namespace.rs`).
With a small OCI rootfs or layer tar, measure and record:

1. **extraction** - unpack regular files, symlinks, hardlinks, directories,
   whiteouts (`.wh.*` and opaque directories), file capabilities/PAX xattrs, and
   representative device/fifo entries as root inside the namespace; state which
   xattr namespace (`trusted.*` vs `user.*`) the overlay consumes;
2. **ownership** - create a btrfs subvolume, extract as uid 0, snapshot it, and
   delete it from the same namespace; compare the owner ids visible inside and
   outside, and check the `/nix/store` rewrite path;
3. **overlay** - mount an overlayfs with the extracted directory as lowerdir,
   a writable upperdir, and a workdir as the host `/nix` overlay does; mount and
   unmount it from the namespace; record whether kernel overlayfs, the
   namespace flags, and the VM worker wrapper allow it;
4. **cleanup** - remove files/directories whose owner is the namespace's root or
   a subordinate id; include an `rm -rf` control from the outer shell.

State one explicit assumption and falsifier: *an extracted rootfs owned by
cang's keep-id namespace supports the required whiteout, ownership, snapshot,
and overlay operations without Buildah's storage namespace.* The falsifier is
any required arm that cannot run without Buildah-specific storage (record the
errno and the exact mount/namespace flags). Deliverable:
`notes/02-keep-id-rootfs-probe.md` with commands, raw read-outs, and one OK/NO
line per arm. Use `pstack-prototype` for the probe, not a production edit. Do
not choose the OCI client here.
