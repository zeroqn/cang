---
label: wayfinder:research
title: Does the pinned 7.3.6 kernel accept a tmpfs upperdir for overlayfs, and what does mounting it cost?
status: closed
blocked_by: []
claimed_by: "res-tmpfs-upper"
---

## Question

The effort's shape (settled in `05-write-regression-levers`): the guest root is a
**read-only btrfs image on virtio-blk** composed as overlayfs with a **tmpfs
upper**. Nothing in this repo has ever used tmpfs as an overlay upperdir - the
`/nix` overlay has a btrfs upper (`docs/wayfinder/nix-upper-on-block`), and the
virtio-fs overlay work (`docs/wayfinder/workspace-virtiofs-performance`) audited
a FUSE upper. Settle, from the kernel line this repo actually boots
(`deps/libkrunfw/Makefile:1-4`, linux-7.3.6) and from primary sources, whether tmpfs passes every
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
   broken or unimplemented on a tmpfs upper at 7.3.6?

Answer with the probe table (probe, satisfied?, citation), the exact mount option
set the fork's init must pass, `MS_MOVE`'s verdict, and a short list of the
failure modes that a live arm must hit first. If part of this is not answerable
from source, say so and name the live arm that would settle it.

## Resolution (2026-11-29)

**Yes - the pinned kernel accepts a tmpfs upperdir, with no probe degrading the
mount.** Audited against `linux-7.3.6` (the actual pin:
`deps/libkrunfw/Makefile:1`; the ticket's "7.3.1" is stale, and the 7.3.1->7.3.6
stable delta touches nothing cited) - evidence and `file:line` in
`notes/05-tmpfs-as-overlay-upper.md`.

1. **Probes.** All of `ovl_make_workdir()`'s (`fs/overlayfs/super.c:682-822`)
   pass on tmpfs: `d_type` is valid (`fs/libfs.c:494-500`); `O_TMPFILE` exists
   (`mm/shmem.c:3904-3931`); **`RENAME_WHITEOUT` is supported and creates the
   char 0/0** (`mm/shmem.c:4049`, `4065-4073` -> `4018-4031`); `trusted.overlay.*`
   xattrs work (`mm/shmem.c:4361-4378`); file handles decode as
   `FILEID_INO32_GEN` (`mm/shmem.c:4473-4484`). The one `-EINVAL` in the sequence
   is the "remote upper" rule (`super.c:778-788`), and tmpfs is not remote
   (no `DCACHE_OP_REVALIDATE`, `util.c:164-167`). `CONFIG_TMPFS`,
   `_XATTR`, `_POSIX_ACL` are `=y` in all four x86_64 configs + aarch64
   (`config-libkrunfw_x86_64:2944-2947`). Hard constraint found: **upper and work
   must be one tmpfs mount** (`super.c:831-834`), so a single `size=` covers both.
2. **Namespace / option.** Default `trusted.overlay.*` is what this guest wants:
   every upper xattr write runs under the *mounter's* creator creds
   (`overlayfs.h:455-461`, `xattrs.c:65-72`), so real-root init keeps
   `CAP_SYS_ADMIN` (`fs/xattr.c:148-152`) regardless of which guest task is
   writing. **`userxattr` is not required and should not be passed** - the probe
   result is identical either way, and it would expose overlay's metadata as
   `user.overlay.*` to guest tasks. Mount-time proof without a live arm:
   `uuid=auto` writes `trusted.overlay.uuid` onto a fresh upper root
   (`util.c:798-855`), and a new random overlay `fsid` therefore appears every
   boot.
3. **`MS_MOVE`: accepted, no overlayfs involvement.** `do_move_mount()`
   (`fs/namespace.c:3765-3837`) is filesystem-agnostic, and the overlay holds
   *private clones* of the upper and of every lower (`super.c:537`, `:1115`), so
   it survives the move and `chroot`. `/` then carries the overlay superblock and
   `statfs("/")` reports the tmpfs's `f_blocks/f_bfree`, i.e. `df /` shows the
   `size=` cap. One ordering rule the current code already satisfies: the move
   must precede `mount_shared_root()` (`fs/namespace.c:3789` refuses a moved
   mount whose parent is shared; `main.rs:79-80`). Consequence: after `chroot`
   the upper tmpfs is not reachable by path.
4. **Cost.** Mounting is free (one sbinfo + root inode, `mm/shmem.c:5002-5127`);
   upper bytes are **`Shmem`** in `/proc/meminfo` (`mm/show_mem.c:76-85`,
   `fs/proc/meminfo.c:105`) and also land in `Cached`. The cap hit is
   `-ENOSPC` from `write(2)` (`mm/shmem.c:223-254`, `3310-3312`) and **SIGBUS**
   from a faulted mmap (`vmf_error`, `include/linux/mm.h:4829-4836`), never a
   filling disk; inode/xattr exhaustion is a second `-ENOSPC`
   (`mm/shmem.c:354-364`, `4250-4266`). `fsync(2)` is `noop_fsync` and returns 0
   (`mm/shmem.c:5233`), overlayfs forwards it (`file.c:442-466`) and its
   copy-up fsync is free on tmpfs (`copy_up.c:358-360`). Pages are swap-backed
   (`tmpfs.rst:103-109`), so zram can absorb pressure - `09`'s arm to quantify.
5. **Failure modes to arm first.** Unlink of a lower file (whiteout = char 0/0 in
   the workdir, hard-linked in, `dir.c:81-115`); rename of a lower file over an
   existing name (`RENAME_WHITEOUT`, `dir.c:1182-1190`); **rename of a lower
   *directory* fails `EXDEV`** at the pinned `redirect_dir=follow`
   (`dir.c:1169-1174`, `overlayfs.h:638-641`) unless the spec passes
   `redirect_dir=on`; copy-up of a lower hard link **breaks the link**
   (`index=off`, `fs/overlayfs/Kconfig:56-57`); `chown`/`xattr` on a lower file
   is a full-data copy-up; plus the `ENOSPC`/`SIGBUS` cap arm, the `fsync`
   returns-0 arm, `st_ino` across copy-up (`xino=off`), and `/proc/mounts`/`df`
   shape after the pivot.

Exact mount option set: tmpfs `size=<cap>,mode=0755` (nothing else; `noswap`
absent, `huge=never` is the config default), then
`lowerdir=…,upperdir=…,workdir=…` on the overlay with **no other option** -
`index`, `metacopy`, `xino`, `nfs_export` are off by config, `uuid=auto`,
`fsync=auto`, and neither `userxattr` nor `volatile`. Nothing was executed: no
live arm ran, so mount-time success, the RAM/copy-up numbers and the `df`/`fsid`
observations remain `09`/`07`'s to establish.
