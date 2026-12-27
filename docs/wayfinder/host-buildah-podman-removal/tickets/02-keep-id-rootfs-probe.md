---
label: wayfinder:prototype
title: Can cang extract an OCI rootfs and compose the host path in its keep-id namespace without Buildah?
status: resolved
blocked_by: []
claimed_by: "pi (2026-12-27)"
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

## Observations

`notes/02-keep-id-rootfs-probe.md` and the two raw logs record the scratch
probe run with the exact keep-id namespace flags. All required arms passed:

- uid/gid maps, full namespace capabilities, btrfs subvolume create/snapshot/delete;
- ownership rewrite `0:0`, `1:1`, `1000:1000`, and `/nix/store` `0:30000` mode
  `1775` (outside: inner 0 -> host 165536, inner 1 -> host 165537, gid 30000 ->
  host 195535);
- whiteout char `0:0` mknod and `user.overlay.opaque` succeed; `trusted.*` xattr
  and arbitrary device mknod fail with EPERM as expected;
- overlay mount with `lowerdir=lower2:lower1,upperdir=...,workdir=...,userxattr`
  hides the whiteout and opaque entries, shows FIFO, and writes to upper;
- `user.demo` and `security.capability` survive tar extraction and `getcap`;
- outside `rm -rf` of a subuid-owned protected directory fails with permission
  denied; cleanup inside the namespace succeeds.

Recommendation: **OK to proceed without Buildah's storage namespace**, with
extraction translating `.wh..wh..opq` to `user.overlay.opaque`, whiteouts to
char `0:0`, filtering `trusted.*` PAX xattrs, and skipping non-FIFO devices on
EPERM. Awaiting bob's verdict to resolve this prototype gate.

## Answer

Gate accepted by bob's continuation on 2026-12-27 after the recommendation.
All probe arms in `notes/02-keep-id-rootfs-probe.md` passed: keep-id namespace
capabilities, btrfs subvolume create/snapshot/delete, whiteout `0:0`,
`user.overlay.opaque`, ownership rewrite including `/nix/store` `0:30000`,
overlay mount with `userxattr`, and outside `rm -rf` refusal. Extraction must
translate `.wh..wh..opq` to `user.overlay.opaque`, whiteouts to char `0:0`,
filter `trusted.*` xattrs, and skip non-FIFO devices on EPERM. The prototype is
throwaway and was cleaned.
