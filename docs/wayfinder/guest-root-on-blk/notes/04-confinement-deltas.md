# Confinement deltas for a read-only root image with a tmpfs upper, 2026-11-29

Evidence for `tickets/06-confinement`. The shape assumed is the redrawn one in
`MAP.md`: the guest root is a **read-only btrfs image on virtio-blk**, shared by
every concurrent guest, composed by libkrun's init into an overlayfs with a
**per-guest tmpfs upper**; the host's prepared root survives only as the
bootstrap virtio-fs root the kernel runs `/init.krun` from.

Sources: this tree at HEAD (`7461c40e`), `deps/libkrun` at its gitlink, and the
pinned guest kernel's own sources unpacked at
`/home/dev/disp/rootblk-20261128T041752Z/kernel/linux-7.3.6/` (sha256 of the
tarball: `8183d475a76a0faffa92d6cd500af421f589dfd0300a0f1060bb875e11d45723`,
`Makefile:1-4` of `deps/libkrunfw` names `linux-7.3.6` +
`v7.3.6-hardened1`). Kernel citations are relative to that unpacked tree.
Nothing here was measured in a VM (no KVM budget was available); the live arms
that would settle the remaining questions are named in place.

---

## 1. Host side: Landlock, the read-only disk, and the bootstrap root

### 1.1 The rules that already exist

`runtime/landlock.rs` is "Host-side Landlock confinement for the cang VM worker"
(`landlock.rs:1-2`); it is applied in the worker's pre-enter hook, with seccomp,
immediately before the VMM is built (`runtime/session/supervisor/vm_child.rs:690-693`).

- The prepared root is **always** a read-only rule:
  `landlock.rs:249-254` pushes `PathCategory::PreparedRoot` /
  `config.task_rootfs` with `PathAccess::ReadOnly`, even though the same root is
  exported by `fs_device_new(CANG_FS_ROOT_TAG, &config.task_rootfs, false)`
  (`runtime/vm/libkrun/launcher.rs:451` - read-write at the device layer).
- Every disk attachment becomes one rule: `landlock.rs:269-271` loops
  `config.disks` through `disk_rule`, and `landlock.rs:400-412` maps
  `disk.read_only` to `PathAccess::ReadOnly` / `ReadWrite`.
- A read-only rule over a **file** collapses to `ReadFile | Execute`
  (`landlock.rs:776-792` intersects with `file_access_rights()` at
  `:794-796`), so it drops `WriteFile`, `Truncate` **and `IoctlDev`**.
- Disks are assembled once, at `runtime/session/mod.rs:532` (`disks.attachments()`),
  with the workspace disk pushed at `:534-537` and the `/nix` lower at `:538-541`.

### 1.2 What is new for a read-only root image: nothing in the rule set

A root image is one more `DiskAttachment` in that same vector, so
`disk_rule` gives it `PathAccess::ReadOnly` with no code change. The precedent
ships today: the `/nix` block lower is a read-only blk disk
(`runtime/launch/components/persistent_disks/nix_lower.rs:216-222`
`read_only: true`), gated on `--workspace-disk` rather than on its own flag
(`nix_lower.rs:373-392`), and the guest mounts it `-o ro`
(`crates/cang-guest-init/src/guest_init/components/disk/nix_lower.rs:35`,
asserted at `:51`).

Two facts are load-bearing even though the rule is unchanged:

1. **The open happens under enforcement.** `BlockDevice::new` in
   `crates/cang-libkrun/src/linked.rs:415-431` only builds a builder
   (`deps/libkrun/src/libkrun/src/api/device_builders.rs:1706-1718` stores
   strings). The file is opened when the device is *attached* - `attach()` at
   `device_builders.rs:1769-1792` calls `devices::virtio::Block::new`, which
   does `OpenOptions::new().read(true).write(!is_disk_read_only).open(...)` at
   `deps/libkrun/src/devices/src/virtio/block/device.rs:286-289`. Attachment
   runs inside `build_microvm` (`src/libkrun/src/vmm/builder.rs:1509-1519`
   `attach_all`), i.e. at `vmm_builder_build` (`launcher.rs:374-377`), which is
   *after* the pre-enter hook (`launcher.rs:368-373`). So the `disk_rule` is
   what lets the image be opened at all; without it the launch dies `EACCES`
   in libkrun, not in the guest.
2. **Where the image lives decides whether Landlock or only the filesystem
   enforces read-only.** Landlock grants are a union: "One policy layer grants
   access to a file path if at least one of its rules encountered on the path
   grants the access" (`linux-7.3.6/Documentation/userspace-api/landlock.rst:360-362`).
   The repo already encodes this: `landlock.rs:544-561` labels a read-only rule
   `MountEnforced` (rather than `LandlockEnforced`) when a *writable* rule covers
   an ancestor, and `landlock.rs:1076-1099` tests that case. A shared root image
   therefore must not sit under a path the policy grants read-write - the
   per-task state dir (`landlock.rs:275-282`, managed session and profile output
   both grant `task_state_dir` RW) is exactly such a path. `<state>/microvm/images/`
   is not, and that is where the `/nix` lower keeps its image
   (`nix_lower.rs:73-75`).

Nothing else in the host model changes: the worker's retained-fd inventory
(`landlock.rs:602-700`) runs before the VMM is built, so a disk fd opened later
is never "unexpected"; the image lock that keeps a rebuild from replacing an
image a live guest is reading (`nix_lower.rs:113-163`) is a lock idiom the shared
root image will need for the same reason, not a confinement object.

### 1.3 The bootstrap virtio-fs root

`/init.krun` and `/.krun_config.json` are **not** host files: `init-blob` writes
both as in-memory virtual entries into the `FsOverlay` and appends
`init=/init.krun` to the payload cmdline (`deps/libkrun/docs/init.md:32-35`;
`Config::apply`). cang drives exactly that: `krun_init_config_apply_in(init_config,
overlay, payload)` at `launcher.rs:779-785`, and the root `FsDevice` gets that
overlay at `launcher.rs:454-457`. Consequences:

- The bootstrap root can be an *empty* server: `deps/libkrun/src/devices/src/virtio/fs/null_fs.rs:1-4`
  exists for exactly this ("booting from a block device where the virtiofs root
  only needs init.krun"), and the fork's own live test boots that way
  (`deps/libkrun/tests/test_cases/src/test_root_disk_remount.rs:96-113`).
- cang's `LibkrunApi` cannot build one: the trait has `fs_device_new(tag, path,
  read_only)` only (`crates/cang-libkrun/src/api.rs:50-51`), no null-fs
  constructor, so today the bootstrap root is a host directory and the
  `PreparedRoot` read-only rule is the right one for it. A null-fs bootstrap
  would need a new API method and would have *no* host path to grant.
- The guest config that *is* a host write is cang's own `/.cang_config.json`
  (`vm_child.rs:643-645` `write_guest_config_to_rootfs`, written into the root
  at `runtime/launch/config/codec.rs:22`). It lives on the root export, so it
  must move to the bootstrap root or the upper (`tickets/02-composition-contract`).

### 1.4 The read-only flag end to end

`DiskAttachment.read_only` (`runtime/launch/config/model.rs:325-330`) is passed
straight through: `launcher.rs:517-531` → `api.rs:63` →
`linked.rs:415-431` (`BlockDevice::new`, `set_parallel_reads(true)`,
`set_read_only(read_only)`) → `device_builders.rs:1780` →
`device.rs:273-345`, where the flag does four things:

| site | effect |
|---|---|
| `device.rs:286-289` | the image file is opened `O_RDONLY` (`write(false)`) |
| `device.rs:293-296` | imago's storage is opened with `write(false)` |
| `device.rs:313-317` | `Raw::open_image(file, false)` - writes are refused by the format layer too |
| `device.rs:342-344` | `VIRTIO_BLK_F_RO` is advertised; `is_read_only()` at `:390-392` reads that bit |

### 1.5 What proves it at the guest

Kernel side, in order:

- The driver obeys the feature bit: `linux-7.3.6/drivers/block/virtio_blk.c:1526-1528`
  - `/* If disk is read-only in the host, the guest should obey */ if (virtio_has_feature(vdev, VIRTIO_BLK_F_RO)) set_disk_ro(vblk->disk, 1);`
- `set_disk_ro` sets `GD_READ_ONLY` and sends a uevent
  (`linux-7.3.6/block/genhd.c:1580-1591`), and that bit is what
  `/sys/block/vdX/ro` reports (`block/genhd.c:1052-1058` `disk_ro_show`,
  attribute at `:1170`).
- A read-write mount of that device fails at superblock setup:
  `linux-7.3.6/fs/super.c:1754-1757` (`setup_bdev_super`:
  `if ((mode & BLK_OPEN_WRITE) && bdev_read_only(bdev)) return -EACCES;`), and a
  later `remount,rw` fails at `fs/super.c:1054-1057`.

So the guest-visible proof is three read-outs, none of which needs a write:
`/sys/block/vdX/ro` = `1`, `blockdev --getro /dev/vdX` = `1`, and a
`mount -o remount,rw` / `mount -t btrfs -o rw` that returns `EACCES`. **Arm to
run** (no live arm was available here): boot a guest whose root image is attached
read-only and read those three; also `dd if=/dev/zero of=/dev/vdX` - it must
fail, and with the device ro it fails before any request is queued.

### 1.6 One hypothetical that *would* need a new rule

A regular file image is fine, but a root image that were a **block device node**
(not a file) would need `IoctlDev` for imago's size probe:
`imago-0.2.6/src/file.rs:1093-1110` issues `BLKGETSIZE64` for block/char
devices only, and a read-only file rule does not carry `IoctlDev`
(`landlock.rs:776-796`). cang attaches regular files today; this is a note for
anyone who changes the image backing, not a delta.

---

## 2. The seccomp policy

### 2.1 Its reach

`crates/cang/assets/seccomp/default.json` is a single `main_thread` filter of
**105 syscalls** with `"mismatch_action": "trap"` (`default.json:2-3`),
installed in the VM worker (`seccomp.rs:681-689`
`apply_compiled_enforce_policy`; `docs/security.md:109-111` "installs it in the
VM worker immediately before the VMM is built"; `docs/security.md:116-117`
"This is cang host-helper filtering only. It does not change guest Podman's
seccomp profile"). It is applied with `seccompiler::apply_filter`
(`seccomp.rs:683`), which is flags 0 - the **calling thread**
(`seccompiler-0.5.0/src/lib.rs:312-313`, `apply_filter_all_threads` at `:324-326`
being the TSYNC variant cang does not use). Threads created afterwards inherit
it, which is what covers virtio-blk's I/O pool: the pool threads are spawned at
device activation (`worker.rs:157-260` `IoPool::new`), after the filter.

### 2.2 What the block path actually calls

On the *regular-file* images cang attaches (`DiskFormat::Raw`, `linked.rs:417`),
the whole I/O path in imago 0.2.6 is positional I/O and file metadata - it
issues **no ioctl** (the ioctl paths at `file.rs:794-819` and `:1109-1126` are
guarded by `file_type().is_block_device()` / char device, `file.rs:1096-1098`):

| imago operation | source | syscall | in the policy? |
|---|---|---|---|
| open (read-only) | `file.rs:110-160`, `do_open_sync`; `device.rs:286` | `openat` | yes |
| size + device id | `file.rs:1093-1098` `metadata()`; `device.rs:124` | `newfstatat`/`statx` | yes |
| access mode probe | `file.rs:535` `fcntl(F_GETFL)` | `fcntl` | yes |
| filesystem info | `file.rs:573` `fstatfs` | `fstatfs` | yes |
| reads (pooled, direct) | `file.rs:185-200` `libc::preadv`; `:741-760` `libc::pread` | `preadv`, `pread64` | yes |
| writes (never, when ro) | `file.rs:240-260` `pwritev`; `:766` `pwrite` | `pwritev`, `pwrite64` | yes |
| flush/sync (never, when ro) | `file.rs:367` `libc::fsync` | `fsync` | yes |
| write-zeroes / discard (never, when ro) | `file.rs:333`, `:412` `libc::fallocate` | `fallocate` | yes |
| pool threads | `worker.rs:157-260` | `clone3`, `mmap`, `mprotect`, `futex`, `rseq`, `set_robust_list`, `madvise`, `eventfd2`, `epoll_*`, `sched_getaffinity` (`worker.rs:391` pool sizing) | all yes |

**Net delta: none.** Every syscall the read path needs is already in the 105 and
is exercised in production by the shipped writable workspace disk *and* by the
shipped read-only `/nix` lower. The read-only image does not add a syscall; it
*removes* `pwrite*`, `fallocate` and `fsync` from the set this device will ever
issue, because the guest cannot mount it read-write (§1.5) and `VIRTIO_BLK_T_FLUSH`
only reaches `flush()+sync()` under `CacheType::Writeback`
(`worker.rs:770-778`; the cache type comes from `CacheType::auto`
`device_builders.rs:1777`, `device.rs:70-76`, i.e. `Writeback` on Linux).

### 2.3 The guest's own mounts are invisible here

`mount`, `umount2`, `pivot_root`, `chroot`, `setns`, `unshare`, `*_mount`,
`fsopen`/`fsmount`/`fsconfig` are **absent from the policy by construction** - the
worker never mounts anything. cang's host-side mounts are done by the *parent*,
through the `mount` binary (`runtime/vm/prepared_root/mod.rs:239-280`
`bind_mount`/`remount_read_only`), before the worker exists; the post-VM
unmounts are the reason `umount2` is explicitly excluded and pinned:
`seccomp.rs:1196-1204` `packaged_default_seccomp_policy_excludes_post_vm_cleanup_syscalls`.
So the init's `mount`/`MS_MOVE`/`chroot` and the overlay's copy-up are guest
kernel work and need nothing from `default.json`.

### 2.4 The tests that pin it

There is a per-need allowlist test style, each asserting one device's syscalls
are present, so a removal fails `cargo test` instead of a boot:

| test | pins |
|---|---|
| `seccomp.rs:1177-1184` `packaged_default_seccomp_policy_compiles` | the policy compiles and has `main_thread` |
| `seccomp.rs:1264-1284` `..._allows_virtio_rtc_syscalls` | `clock_getres`, `timerfd_create`, `timerfd_settime` |
| `seccomp.rs:1230-1242` `..._allows_sigaltstack` | `sigaltstack` |
| `seccomp.rs:1286-1298` `..._allows_clock_nanosleep` | `clock_nanosleep` (mimalloc) |
| `seccomp.rs:1206-1228` `..._allows_gpu_drm_worker_syscalls` | `readlink`, `uname`, `sched_setaffinity`, `setpriority`, `sched_setscheduler`, `gettid`, `sysinfo` |
| `seccomp.rs:1196-1204` `..._excludes_post_vm_cleanup_syscalls` | `umount2` **not** allowed |

**Gap:** no test asserts the block path's own syscalls (`openat`, `preadv`,
`fcntl`, `fstatfs`, `fsync`, `fallocate`). They are currently only covered
indirectly (they are in the same allowlist for other reasons). If the effort
wants a CI gate rather than a boot-time SIGSYS, that is one more test in the
`:1264` shape.

---

## 3. Guest side: what the pivot and the overlay need from the pinned kernel

### 3.1 The sequence that exists

`deps/libkrun/init/init-binary/src/main.rs:67-81`:

1. `fs::mount_filesystems()` (`fs.rs:25-75`): `/dev` devtmpfs, `/proc`, `/sys`,
   `/sys/fs/cgroup`, `/dev/pts`, `/dev/shm`.
2. `config::load(...)` **before** any pivot (`main.rs:72-75`) - `/.krun_config.json`
   lives on the bootstrap root.
3. `fs::mount_block_root_device()` (`fs.rs:152-182`): `create_dir_all("/newroot")`,
   `try_mount(device, "/newroot", fstype, MsFlags::empty(), options)`, `chdir`,
   `MS_MOVE` onto `/`, `chroot`, then **`mount_filesystems()` again** (`fs.rs:179`)
   so `/dev`, `/proc`, `/sys`, `/dev/pts`, `/dev/shm` exist inside the new root.
4. `mount_shared_root()` (`fs.rs:184-193`, `MS_REC|MS_SHARED`).

The overlay composition belongs between (2) and (3): mount the image ro at
`/lower`, tmpfs at `/upper` + `/work`, `mount("overlay", "/newroot", "overlay",
…)`, then the same `MS_MOVE`/`chroot`/re-mount tail. The mount flags are fixed
`MsFlags::empty()` (`fs.rs:167`), so "read-only" has to come from the **options
string**: `set_root_disk_remount(device, fstype, Some("ro"))`
(`deps/libkrun/init/init-blob/src/config.rs:353-381` pushes
`KRUN_BLOCK_ROOT_OPTIONS`), and the VFS turns that into `SB_RDONLY`
(`linux-7.3.6/fs/fs_context.c:31` `{ "ro", SB_RDONLY }`, `:52-66`
`vfs_parse_sb_flag`, `:103-105` "Certain standard options (for example "ro") are
translated into flag bits without going to the filesystem", `:239-242`
`generic_parse_monolithic`). The `.krun_config.json` must be read before the
pivot either way, so the bootstrap root cannot be dropped
(`main.rs:72-75`, `docs/init.md:32-35`).

The guest's own confinement does not interfere: `cang-guest-init` installs no
seccomp filter and no Landlock domain (only capability-bounding-set drops in
`crates/cang-guest-init/src/guest_init/process.rs:77-82`), and it runs after the
pivot anyway.

### 3.2 The config symbols, per firmware variant

All four x86_64 configs in `deps/libkrunfw/` were parsed and diffed. The four
differ in **47 keys**, every one of them toolchain/LTO/image-compression/
`DEFERRED_STRUCT_PAGE_INIT`; **no filesystem, block, tmpfs or overlay key
differs**:

| symbol | x86_64 | x86_64-lto | x86_64-kvm | x86_64-kvm-lto |
|---|---|---|---|---|
| `CONFIG_OVERLAY_FS` | y | y | y | y |
| `CONFIG_TMPFS` | y | y | y | y |
| `CONFIG_TMPFS_XATTR` | y | y | y | y |
| `CONFIG_TMPFS_POSIX_ACL` | y | y | y | y |
| `CONFIG_TMPFS_QUOTA` | n | n | n | n |
| `CONFIG_SHMEM` | y | y | y | y |
| `CONFIG_BTRFS_FS` | y | y | y | y |
| `CONFIG_BTRFS_FS_POSIX_ACL` | n | n | n | n |
| `CONFIG_VIRTIO_BLK` | y | y | y | y |
| `CONFIG_BLK_DEV` | y | y | y | y |
| `CONFIG_VIRTIO_PCI` / `CONFIG_VIRTIO_MMIO` | y | y | y | y |
| `CONFIG_BLK_DEV_INITRD` | n | n | n | n |
| `CONFIG_BLK_DEV_LOOP` | y | y | y | y |
| `CONFIG_DEVTMPFS` / `CONFIG_DEVTMPFS_MOUNT` | y | y | y | y |
| `CONFIG_ZSTD_DECOMPRESS` (btrfs zstd, if the image is built with it) | y | y | y | y |
| `CONFIG_CRYPTO_CRC32C` / `CONFIG_CRYPTO_XXHASH` (checksums) | y | y | y | y |
| `CONFIG_OVERLAY_FS_METACOPY` | n | n | n | n |
| `CONFIG_OVERLAY_FS_INDEX` | n | n | n | n |
| `CONFIG_USER_NS` / `CONFIG_SECURITY` | y | y | y | y |

Which variant actually ships on x86_64: the pin's asset is
`libkrunfw-x86_64-kvm-lto.tgz` (`nix/pins.nix:267-275`), built from
`config-libkrunfw_x86_64-kvm-lto` (`deps/libkrunfw/MakefileLto:24-27`), and the
tag on the pin equals the submodule HEAD (`v5.6.2-cang.7`). The non-LTO local
build renames `config-libkrunfw_x86_64-kvm` over the base name
(`nix/pkgs/libkrunfw.nix:145`), so `config-libkrunfw_x86_64` is never the config
of a cang build. Since all four agree on every symbol above, **no variant lacks
anything this design needs.**

### 3.3 `CONFIG_BLK_DEV_INITRD` off: fine, and it is what forces the bootstrap root

`usr/Makefile:15` links `initramfs_data.o` only under `CONFIG_BLK_DEV_INITRD`, so
with it off the kernel has **no initramfs at all** - not a boot-loader one and
not a built-in one (`CONFIG_INITRAMFS_SOURCE` is absent from all four configs).
The kernel therefore must mount the root from the virtio-fs device
(`rootfstype=virtiofs` in the default cmdline,
`deps/libkrun/src/libkrun/src/vmm/vmm_config/kernel_cmdline.rs:5-6`) and execute
`/init.krun` from the `FsOverlay`. That is fine for this design - and it also
means `root=/dev/vda` as the *kernel's* root is not available under the pinned
config, because `/init.krun` is a virtual overlay entry, not a file in the image
(`docs/init.md:32-35`). The block root can only be reached through the pivot,
which is what `test_root_disk_remount.rs:96-113` demonstrates live with a
`FsDevice::new_null("/dev/root")` bootstrap.

### 3.4 What the guest kernel needs for the rest of the pivot

- the block root: `CONFIG_BLK_DEV` + `CONFIG_VIRTIO_BLK` (both y) and
  `CONFIG_DEVTMPFS`/`_MOUNT` for `/dev/vda` (the init mounts devtmpfs itself at
  `fs.rs:31` and again after the pivot at `fs.rs:179`);
- the lower: `CONFIG_BTRFS_FS` (y), plus a decompressor if the image is built
  compressed (`CONFIG_ZSTD_DECOMPRESS` y);
- the upper: `CONFIG_TMPFS` + `CONFIG_SHMEM` (y). Whether tmpfs passes
  overlayfs's probes is `tickets/08-tmpfs-overlay-upper`, not this ticket; the
  symbols it depends on - `CONFIG_TMPFS_XATTR`, `CONFIG_TMPFS_POSIX_ACL` - are
  present in all four;
- the overlay itself: `CONFIG_OVERLAY_FS` (y);
- **not** needed: `CONFIG_BLK_DEV_LOOP` (the image is a virtio-blk disk, never
  loop-mounted), `CONFIG_BLK_DEV_INITRD` (see above), `CONFIG_TMPFS_QUOTA`
  (`size=` works without it).

### 3.5 A negative finding: the upper's `MS_NOEXEC` does not matter for exec

The fork's tmpfs helper mounts `MS_NOEXEC|MS_NOSUID|MS_NODEV|MS_RELATIME`
(`fs.rs:95-104`). If the upper were mounted with it, copied-up executables would
*not* become unexecutable, because the exec permission test runs on the merged
path, not the layer's: `open_exec` checks `path_noexec(&file->f_path)`
(`linux-7.3.6/fs/exec.c:786-791`) on the file the VFS opened on the overlay
mount, while overlayfs keeps the real file private
(`fs/overlayfs/file.c:198-235` `ovl_open`, `:28-58` `ovl_open_realfile` /
`backing_file_open`, which builds a *separate* `struct file` for the real path).
`path_noexec` reads `path->mnt->mnt_flags` (`fs/exec.c:117-124`). So the flags
that govern the guest's root are the **overlay mount's**; the tmpfs's
`nodesuid`/`nodev`/`noexec` are inert for the merged view. (Worth knowing so the
implementation does not try to "fix" exec by loosening the upper's flags.)

### 3.6 `CONFIG_OVERLAY_FS_METACOPY=n` does not remove the `metacopy` mount option

Being `n` only sets the default: `fs/overlayfs/params.c:41-42`
`ovl_metacopy_def = IS_ENABLED(CONFIG_OVERLAY_FS_METACOPY)` feeds
`module_param_named(metacopy, ...)`, and the option is parsed regardless
(`params.c:174`, `:683-685`). It does carry a dependency the upper design must
respect: `metacopy=on` requires `redirect_dir=on` (`params.c:916-930`, which
*disables* metacopy otherwise) and is mutually exclusive with `userxattr`
(`params.c:991-1010`) and with `nfs_export` (`params.c:959-990`). `redirect_dir`
follows the same pattern (`params.c:14-17` `ovl_redirect_dir_def =
IS_ENABLED(CONFIG_OVERLAY_FS_REDIRECT_DIR)`, consumed as a default at
`params.c:120-123` and `:826`). This is a config fact, not a recommendation: the
mount option set is `tickets/08`'s call.

### 3.7 The tests

- **No test in this repo asserts any guest kernel config symbol.** `grep` for
  `config-libkrunfw` / `CONFIG_OVERLAY_FS` over `crates/` and `nix/` returns
  nothing; `deps/libkrunfw` is a submodule with its own CI. A variant that lost
  `CONFIG_OVERLAY_FS` or `CONFIG_VIRTIO_BLK` would fail at **boot**, not in CI.
  The natural home is `crates/cang-repository-tests` (per `AGENTS.md`, that crate
  owns Nix/documentation invariants), reading the four config files and asserting
  the symbol table in §3.2.
- The fork's own pivot test exists and is live: `deps/libkrun/tests/test_cases/src/test_root_disk_remount.rs`
  (NullFs bootstrap + `set_root_disk_remount("/dev/vda", Some("ext4"), None)`,
  guest asserts `/block-marker`, that `/init.krun` is gone, and that `/proc` and
  `/dev` were re-mounted). It pins the *route*, not the ro/overlay step; it also
  shows the bootstrap overlay must pre-create `dev`, `proc`, `sys`, `newroot`
  (`:100-106`).
- The read-only end-to-end chain (§1.4-1.5) has no in-tree test at any layer:
  `device.rs:342-344` is untested in the fork, and the only cang-side pin is the
  *call* (`runtime/vm/libkrun/tests.rs:738-751` asserts
  `Call::BlockDeviceNew(handle, id, path, read_only)` for both disks, both
  `false`) plus `nix_lower.rs:1315` asserting the `/nix` lower is `read_only`.
  A root-image ticket should add a third `Call::BlockDeviceNew(..., true)` to
  that expected-call list - that is the one line that fails CI if the flag is
  dropped between `DiskAttachment` and `block_device_new`.

---

## 4. Price of moving the block device off the in-process path (vhost-user)

The fork already carries a vhost-user frontend
(`deps/libkrun/src/libkrun/Cargo.toml:21` `vhost-user = ["devices/vhost-user",
"krun_display"]`, `src/devices/src/virtio/vhost_user/device.rs:332-360`
negotiating `VhostUserProtocolFeatures::CONFIG`/`MQ`/`BACKEND_REQ`), but cang
does not build it: `crates/cang-libkrun/Cargo.toml:17-22` enables `blk`, `net`,
`gpu`, `input` only. Turning it on is not a flag: a device that reports
`process_shareable_memory` flips **all** guest RAM to one memfd per region
(`src/libkrun/src/vmm/builder.rs:828` `use_vhost_user = requirements.iter().any(|r| r.process_shareable_memory)`,
`:2235-2248`), which changes the host-side memory model (and interacts with the
udmabuf/zero-copy path, `:831`), needs `VHOST_USER_PROTOCOL_F_CONFIG` for the
config space so the guest still learns the capacity and the RO bit
(`vhost_user/device.rs:340`), and needs a **second confined process**: today only
the worker gets `default.json` and the render server gets its own asset
(`crates/cang/assets/seccomp/render-server.json`,
`render_server.rs:289-356`) plus its own Landlock rule set
(`landlock.rs:820-870` `apply_render_server_rules`), so a vhost-user backend
would be a third profile and a third rule set, plus a Unix-socket/`SCM_RIGHTS`
handoff in the parent. And it buys nothing measured: the block path's remaining
cost is the guest's page-cache fill, which a vhost-user backend cannot remove
(`docs/wayfinder/nix-upper-on-block/notes/12-read-wall-is-page-allocation.md:55-60`,
`:11-guest-read-path-ceiling.md:44-49`), and its parallelism only recovers a copy
the fork's pooled direct-to-guest reads already removed
(`notes/23-no-mount-option-and-no-locality-gain.md:52-60`,
`notes/09-direct-to-guest-reads.md:50-61`). One paragraph, one verdict: no.

---

## Limits

- **Nothing was run.** No VM was booted (no `/dev/kvm` budget), so every claim
  about the guest is a source claim about 7.3.6 or about the fork's code, not an
  observation. The arms that would close the gaps: (a) a read-only root image
  attached and checked with `/sys/block/vdX/ro`, `blockdev --getro` and a
  `remount,rw`/`dd` refusal (§1.5); (b) the whole launch under the *default*
  seccomp policy with pooled reads on a read-only disk (`--workspace-disk`
  already exercises the same syscall set, but not this device); (c) the guest's
  `mount -t overlay` of a tmpfs upper, which is `tickets/08`'s arm.
- **tmpfs as an overlay upper is not settled here.** I verified only the config
  symbols it depends on are present in all four variants; whether `ovl_make_workdir`
  passes on a tmpfs upper at 7.3.6 is `tickets/08-tmpfs-overlay-upper`.
- **`MS_MOVE` of an overlay mount** is likewise `tickets/08`/`01`.
- **The upper's `size=` cap and its `ENOSPC`** are `tickets/09` and `02`.
- **The seccomp pool-thread inheritance claim** is from the kernel's inheritance
  rule plus `apply_filter`'s flags-0 semantics (`seccompiler-0.5.0/src/lib.rs:312-313`,
  `:328-336`); I did not read back a live `/proc/<tid>/status` `Seccomp:` line in
  a guest.
- **The bootstrap root's shape is undecided** (`FsDevice::new_null` is not in
  `LibkrunApi`); §1.3 states only what exists and what a null-fs bootstrap would
  cost in the policy.
- Side observation, outside this ticket: `nix/pkgs/libkrunfw.nix:90-91` still
  names `linux-7.3.5` / `v7.3.5-hardened1` while `deps/libkrunfw/Makefile:1-4`
  (and the `v5.6.2-cang.7` tag the pin names) is on 7.3.6, so `.#cang-dev`'s
  local kernel build names a tarball the fork no longer fetches. The shipped
  firmware is the prebuilt asset, so this does not affect any clone here.
- `deps/libkrun/tests` and the fork's unit tests were read, not executed.
