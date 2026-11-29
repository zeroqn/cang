---
label: wayfinder:research
title: What do seccomp and Landlock need for a read-only-root boot with a tmpfs upper?
status: closed
blocked_by: []
claimed_by: "res-confinement (2026-11-29)"
---

## Question

A block-root boot adds two things to a launch that is confined: a **read-write
block device the guest owns** and a **guest-side mount/pivot** path. Settle from
this tree what has to change, with `file:line`:

1. **Host side.** The VM worker's Landlock rules already cover attached disks
   (`runtime/landlock.rs:269`, `disk_rule`) - the root image is one more
   read-only `DiskAttachment` (`runtime/session/mod.rs:532`), and
   `--workspace-disk` already attaches a writable btrfs disk, so say precisely
   what is new: probably nothing, and that "nothing" needs stating (the rule's
   access mode, the read-only flag reaching `block_device_new`, and the bootstrap
   virtio-fs root that still exists because `/init.krun` and the init config live
   on it).
2. **The seccomp policy.** `crates/cang/assets/seccomp/default.json` is enforced
   in the worker, not the guest. Does a root-on-blk launch need any syscall the
   share path does not (`openat` on a block device node, `ioctl`, `pread`/`pwrite`
   paths that only virtio-blk touches)? Cite the syscalls and the tests that pin
   them.
3. **Guest side.** The guest's own confinement is cang-guest-init's business, but
   the pivot - and now the overlay mount - happens in libkrun's init *before*
   guest-init runs (`init-binary/src/main.rs:79`), as root with
   `CAP_SYS_ADMIN`: `mount`/`MS_MOVE`/`chroot`, the tmpfs mount with its `size=`,
   and overlayfs's own copy-up writes. List what the *guest kernel config* must
   have for that (`CONFIG_OVERLAY_FS` is on in all four x86_64 configs;
   `CONFIG_TMPFS_XATTR` decides whether the upper works at all - see
   `08-tmpfs-overlay-upper`), per firmware variant. List what the pivot needs in the guest kernel
   config that the pinned firmware has or lacks (`CONFIG_BTRFS_FS`,
   `CONFIG_VIRTIO_BLK` are on; check `CONFIG_BLK_DEV_INITRD` off is fine,
   `CONFIG_BLK_DEV_LOOP`, `CONFIG_DEVTMPFS_MOUNT`), per firmware variant.
4. **vhost-user / seccomp interaction** if the block device were ever moved off
   the in-process path: a one-paragraph price, not a plan.

Answer with the exact rule/syscall/config deltas and the test that would catch
each one going missing.

## Resolution (2026-11-29)

Detail and every citation: `notes/04-confinement-deltas.md`. No VM was run; every
claim below is a source claim against this tree and linux-7.3.6.

1. **Host side - nothing new in the rule set, two facts are load-bearing.**
   A root image is one more `DiskAttachment` (`runtime/session/mod.rs:532`), and
   `disk_rule` maps `read_only` to `PathAccess::ReadOnly` unchanged
   (`landlock.rs:400-412`); the read-only blk disk already ships as the `/nix`
   lower (`persistent_disks/nix_lower.rs:216-222`). The bootstrap virtio-fs root
   needs only reading: `PreparedRoot` is already a read-only rule
   (`landlock.rs:249-254`) even though the device is created read-write
   (`launcher.rs:451`), and `/init.krun` + `/.krun_config.json` are *virtual*
   overlay entries, not host files (`docs/init.md:32-35`, `launcher.rs:779-785`),
   so a null-fs bootstrap root would be possible in principle
   (`virtio/fs/null_fs.rs:1-4`) but has no `LibkrunApi` constructor
   (`api.rs:50-51`). What *is* load-bearing: (a) the image is opened under
   enforcement - `Block::new` runs at device attach inside
   `vmm_builder_build` (`builder.rs:1509-1519`), after the pre-enter hook that
   applies Landlock (`vm_child.rs:690-693`), so the rule is what lets the open
   succeed; (b) Landlock grants are a union (`landlock.rst:360-362`), so a shared
   image stored under an RW-granted ancestor (the per-task state dir,
   `landlock.rs:275-282`) would be writable in fact - `landlock.rs:544-561`
   labels exactly that `MountEnforced`. Keep the image outside any RW rule, as
   the `/nix` lower does (`nix_lower.rs:73-75`). The flag end to end:
   `model.rs:325-330` -> `launcher.rs:527` -> `api.rs:63` -> `linked.rs:429` ->
   `device_builders.rs:1780` -> `device.rs:286-296` (`O_RDONLY`),
   `:315` (`Raw::open_image(.., false)`), `:342-344` (`VIRTIO_BLK_F_RO`). Proof
   at the guest: `virtio_blk.c:1526-1528` `set_disk_ro`, `/sys/block/vdX/ro`
   (`block/genhd.c:1052-1058`, `:1170`), and a rw mount refused `EACCES` at
   `fs/super.c:1754-1757` (remount at `:1054-1057`). **Arm** (not run): read `/sys/block/vdX/ro`,
   `blockdev --getro`, and try `remount,rw` + `dd` in a guest booted on a
   read-only root image.

2. **Seccomp - no delta.** The worker's 105-syscall `main_thread` allowlist
   (`assets/seccomp/default.json:2-3`, `seccomp.rs:681-689`) already covers the
   whole regular-file block path: `openat`, `newfstatat`/`statx`, `fcntl`,
   `fstatfs`, `preadv`/`pread64`, `pwritev`/`pwrite64`, `fsync`, `fallocate`
   (imago 0.2.6 `file.rs:110-160`, `:190`, `:252`, `:333`, `:367`, `:412`,
   `:535`, `:573`, `:741-766`; ioctls exist only for block/char devices,
   `file.rs:1093-1110`). The read-only device *removes* `pwrite*`, `fallocate`
   and `fsync` from what it can issue rather than adding anything. Pool threads
   are created after the filter and inherit it (`seccompiler-0.5.0/src/lib.rs:312-313`,
   cang uses the flags-0 form). `mount`/`umount2`/`pivot_root` are guest-side and
   deliberately absent - pinned by `seccomp.rs:1196-1204`. Pins per need exist
   (`seccomp.rs:1264-1284`, `:1230-1242`, `:1286-1298`); **gap**: no test names
   the block path's syscalls, so a removal there fails at boot, not in CI.

3. **Guest kernel config - all four variants agree, nothing is missing.** The
   four `deps/libkrunfw/config-libkrunfw_x86_64*` differ in 47 keys, all
   toolchain/LTO/compression; every filesystem/block key is identical:
   `CONFIG_OVERLAY_FS=y`, `CONFIG_TMPFS=y`, `CONFIG_TMPFS_XATTR=y`,
   `CONFIG_TMPFS_POSIX_ACL=y`, `CONFIG_SHMEM=y`, `CONFIG_BTRFS_FS=y`,
   `CONFIG_VIRTIO_BLK=y`, `CONFIG_BLK_DEV=y`, `CONFIG_DEVTMPFS(_MOUNT)=y`,
   `CONFIG_ZSTD_DECOMPRESS=y`; `CONFIG_TMPFS_QUOTA=n` (not needed),
   `CONFIG_BLK_DEV_LOOP=y` (not needed - the image is a virtio-blk disk).
   `CONFIG_BLK_DEV_INITRD=n` is fine *and* decisive: `usr/Makefile:15` links
   `initramfs_data.o` only under that symbol and no config sets
   `CONFIG_INITRAMFS_SOURCE`, so the kernel has no initramfs and must mount the
   virtio-fs root to run `/init.krun` - `root=/dev/vda` is not available, the
   block root is only reachable through the pivot the fork already performs
   (`init-binary/src/fs.rs:152-182`), which its own live test exercises
   (`test_root_disk_remount.rs:96-113`). Because `fs.rs:167` mounts with
   `MsFlags::empty()`, read-only has to arrive in the **options string** (`"ro"`),
   which the VFS turns into `SB_RDONLY` (`fs/fs_context.c:31`, `:52-66`,
   `:103-105`). Negative finding worth keeping: the tmpfs upper's
   `MS_NOEXEC`/`MS_NOSUID` are inert for the merged view - exec's permission
   test is on the overlay mount's path (`fs/exec.c:117-124`, `:786-791`,
   `overlayfs/file.c:198-235`, `:28-58`). `CONFIG_OVERLAY_FS_METACOPY=n` only
   sets a default (`overlayfs/params.c:41-42`), so the mount option still
   exists, with a `redirect_dir=on` dependency (`params.c:916-930`).

4. **vhost-user - one paragraph, and no.** The frontend is in the fork but not in
   cang's build (`crates/cang-libkrun/Cargo.toml:17-22` lacks the feature;
   `libkrun/Cargo.toml:21`); enabling it plus a device that reports
   `process_shareable_memory` flips **all** guest RAM to memfd-per-region
   (`vmm/builder.rs:828`, `:2235-2248`), needs `VHOST_USER_PROTOCOL_F_CONFIG` for
   the config space (`vhost_user/device.rs:340`), and needs a third confined
   helper (a new seccomp asset beside `render-server.json`, a third Landlock rule
   set beside `landlock.rs:820`). It buys nothing measured: the residual block
   cost is guest page fill, which a backend cannot remove
   (`nix-upper-on-block/notes/12:55-60`, `notes/11:44-49`), and the copy it would
   parallelise is already gone (`notes/09:50-61`, `notes/23:52-60`).

**The one fact that most constrains the design:** the read-only mode of the root
image is enforced by Landlock *only if* the shared image lives outside every
read-write-granted ancestor - Landlock unions rules, so a shared image inside the
per-task state dir would be writable in fact while reporting `MountEnforced`
(`landlock.rs:544-561`, `landlock.rst:360-362`).

**Tests that would catch each rule going missing:** scenario/order unchanged -
`runtime/vm/libkrun/tests.rs:738-751` (add the root image as a third
`Call::BlockDeviceNew(..., true)`), `nix_lower.rs:1303-1316` (`read_only`
attachment), `seccomp.rs:1177-1204` + one new per-need block test; **missing
today:** any assertion over `deps/libkrunfw/config-libkrunfw_*` (a lost
`CONFIG_OVERLAY_FS` fails at boot) and any test over the read-only chain inside
`deps/libkrun`'s block device.
