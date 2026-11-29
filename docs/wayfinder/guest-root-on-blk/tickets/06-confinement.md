---
label: wayfinder:research
title: What do seccomp and Landlock need for a read-only-root boot with a tmpfs upper?
status: open
blocked_by: []
claimed_by: ""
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
