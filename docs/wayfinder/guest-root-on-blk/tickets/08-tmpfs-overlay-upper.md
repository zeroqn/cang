---
label: wayfinder:research
title: Does the pinned 7.3.1 kernel accept a tmpfs upperdir for overlayfs, and what does mounting it cost?
status: open
blocked_by: []
claimed_by: ""
---

## Question

The effort's shape (settled in `05-write-regression-levers`): the guest root is a
**read-only btrfs image on virtio-blk** composed as overlayfs with a **tmpfs
upper**. Nothing in this repo has ever used tmpfs as an overlay upperdir - the
`/nix` overlay has a btrfs upper (`docs/wayfinder/nix-upper-on-block`), and the
virtio-fs overlay work (`docs/wayfinder/workspace-virtiofs-performance`) audited
a FUSE upper. Settle, from the kernel line this repo actually boots
(`deps/libkrunfw`, 7.3.1) and from primary sources, whether tmpfs passes every
probe, with `file:line`:

1. **`ovl_make_workdir()`'s probes**, in order: which of them tmpfs satisfies -
   the work-dir emptiness/rename check, the `d_type`/`RENAME_WHITEOUT` check that
   `ovl_check_rename_whiteout()` does with a char device 0/0, and the xattr
   check. For each: does the *pinned* kernel and the *pinned firmware config*
   pass it? `CONFIG_TMPFS`, `CONFIG_TMPFS_XATTR`, `CONFIG_TMPFS_POSIX_ACL` in
   `deps/libkrunfw/config-libkrunfw_x86_64*`.
2. **Which xattr namespace**, and the mount option that follows: `trusted.*`
   (needs `CAP_SYS_ADMIN` in the mount's user namespace: the guest's init is
   root, so presumably fine) versus `userxattr` (the option the guest would have
   to pass, and what it changes - `user.overlay.*` keys visible to the guest).
   Say which one the pinned kernel needs for a tmpfs upper and whether the
   probe result differs.
3. **`MS_MOVE` of an overlay mount**: the pivot does `mount --move` on the
   composed root (`deps/libkrun/init/init-binary/src/fs.rs:152-183`). Does
   overlayfs object to being the moved mount, and does `/` end up with the
   overlay's own superblock? Cite the overlayfs/`fs/namespace.c` paths that
   decide it.
4. **What tmpfs costs as an upper**: memory accounting (shmem, not page cache),
   what an `ENOSPC` from a `size=` cap looks like to the writer, what happens to
   `fsync(2)` on a tmpfs file (does it return 0 without a barrier - and does
   overlayfs forward it), and whether `/proc/meminfo`'s `Shmem` is where the
   upper's usage shows up (the guest already samples meminfo for its own
   statuses).
5. **The failure modes to test first**: whiteout creation on `unlink` of a lower
   file, renaming a lower file over another, `copy-up` of a file with a hard link
   in the lower, and `chown`/`xattr` on a lower file. Which of these are known
   broken or unimplemented on a tmpfs upper at 7.3.1?

Answer with the probe table (probe, satisfied?, citation), the exact mount option
set the fork's init must pass, `MS_MOVE`'s verdict, and a short list of the
failure modes that a live arm must hit first. If part of this is not answerable
from source, say so and name the live arm that would settle it.
