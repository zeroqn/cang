# libkrun's init sequence, and what a root pivot re-creates

Evidence for `tickets/01-pivot-vs-pid1.md`. Read-only: nothing in the worktree
was edited and **no VM was booted** (no `/dev/kvm` budget for this ticket), so
every claim below is source-level. Two source trees are used:

- the fork as pinned in this checkout: `deps/libkrun/` (`init/init-binary`,
  `init/init-blob`, `src/libkrun`, `src/devices`), and `crates/cang-libkrun/`,
  `crates/cang/`, `crates/cang-guest-init/`;
- the guest kernel the fork builds, `linux-7.3.6`
  (`deps/libkrunfw/Makefile:1-4`, `+ v7.3.6-hardened1`), unpacked at
  `/home/dev/disp/rootblk-20261128T041752Z/kernel/linux-7.3.6/` from
  `cdn.kernel.org/pub/linux/kernel/v7.x/linux-7.3.6.tar.xz`. Kernel citations
  are `fs/...:N` under that directory. (The map and ticket 08 say "7.3.1"; the
  Makefile says 7.3.6 and that is what is cited here.)

---

## 1. The fork's init today, in order, and what the pivot costs

### 1.1 The sequence as executed

`init/init-binary/src/main.rs`, in the order the code runs on
`--target_os linux`:

| # | step | code |
|---|---|---|
| 0 | open fd 0/1/2 on `/dev/console` (else `/dev/null`), mounting devtmpfs on `/dev` first if needed — a `.init_array` ctor, because the kernel can hand PID 1 closed stdio | `main.rs:15-59` |
| 1 | mount `/dev` (devtmpfs), `/proc`, `/sys`, `/sys/fs/cgroup` (cgroup2), `/dev/pts` (devpts), `/dev/shm` (tmpfs), symlink `/dev/fd` → `/proc/self/fd`; `chmod 0666 /dev/kvm` best-effort | `fs.rs:25-75` |
| 2 | read the init config **from the current (virtio-fs) root** — `/.krun_config.json`, or whatever `$KRUN_CONFIG` names — and apply its `Env` entries to the init's own environment | `main.rs:72-75`; `config.rs:78-155`, env applied at `config.rs:106-115` |
| 3 | `mount_block_root_device()`: mount `$KRUN_BLOCK_ROOT_DEVICE` at `/newroot` with `$KRUN_BLOCK_ROOT_FSTYPE`/`_OPTIONS`, `chdir`, `MS_MOVE` `.`→`/`, `chroot(".")`, then **re-run** `mount_filesystems()` | `main.rs:77-79`; `fs.rs:152-182` |
| 4 | `mount_shared_root()`: `MS_REC\|MS_SHARED` on `/` | `main.rs:80`; `fs.rs:184-193` |
| 5 | `setsid()`, then `ioctl(0, TIOCSCTTY, 1)` (result unchecked) | `main.rs:83-84` |
| 6 | networking: bring `lo` up, optional DHCP on `eth0`, optional TSI `dummy0` 203.0.113.1/24 | `main.rs:91-103`; `env.rs:15-37`, `:105-113`, `:121-175` |
| 7 | one tmpfs from the config's `mounts` array, if any | `main.rs:116-119`; `config.rs:130-141`; `fs.rs:95-104` |
| 8 | `HOME`/`TERM` from `KRUN_HOME`/`KRUN_TERM`, hostname, rlimits, `chdir(workdir)` | `main.rs:121-130`; `env.rs:177-206` |
| 9 | argv: `$KRUN_INIT` + cmdline args, else `cfg.argv`, else cmdline args, else `/bin/sh` | `main.rs:132-160` |
| 10 | optional vsock control server (fork path only; unavailable under `KRUN_INIT_PID1`) | `main.rs:165-174` |
| 11 | fork and exec the workload, supervise it, report the exit code, `sync()`, `reboot(RB_AUTOBOOT)` | `exec.rs:89-127`, `:129-148` |

Two corrections to the surrounding docs:

- `deps/libkrun/docs/init.md:20-21` lists "3. root disk remount … 4. reads the
  configuration file". The code does the **reverse**: the config is read
  *before* the pivot (`main.rs:72-75`, with the comment saying so).
  Any overlay step that needs config data is therefore fine — the data is
  already in the init's environment and its `cfg` when the pivot runs.
- `fs.rs:150-151`'s doc comment says the function "ask[s] the virtiofs device to
  remove the temporary root"; the body (`fs.rs:152-182`) makes no such request,
  and the only guest→host *control* request the fs device answers is the
  exit-code ioctl (`src/devices/src/virtio/fs/augment_fs.rs:765`); the
  passthrough layer's `VIRTIO_IOC_EXPORT_FD`
  (`src/devices/src/virtio/fs/linux/passthrough.rs:2590-2602`) exports a
  descriptor and has nothing to do with dropping a root. The bootstrap root
  stays a live, mounted (but path-unreachable) mount for the VM's lifetime.

### 1.2 What the pivot re-creates, keeps, and loses

The mechanism, from `fs/namespace.c`: `mount(".", "/", MS_MOVE)` goes through
`do_move_mount()` (`:3765-3837`) into `attach_recursive_mnt()` (`:2634-2781`).
Whole subtrees move ("if the source mount is a tree … applied to each mount in
the tree", `:2625-2626`), and when the target already has a mount on it the new
mount is attached **on top of the topmost overmount** (`where_to_mount()`,
`:2783-2800`), leaving the existing mount attached below (`:2736-2758`). So:

| state | verdict | why |
|---|---|---|
| `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/sys/fs/cgroup` | **re-created** (`fs.rs:179`), and the pre-pivot instances stay mounted under the shadowed root | mounts are not unmounted by `MS_MOVE`; `fs.rs:178`'s own comment: "Re-mount standard filesystems now that we're in the new root" |
| console tty, `TIOCSCTTY` | **kept**, because the tty is an open fd (0), not a path | `main.rs:15-59` opened it pre-pivot; `main.rs:83-84` acts on fd 0 |
| `krun-stdin`/`-stdout`/`-stderr` ports | **re-discovered after** the pivot from the *new* `/sys` and `/dev` | `exec.rs:32-64`, called from `exec.rs:129-131`, i.e. post-pivot |
| vsock (console/exec/attach ports) | **unaffected** — the device and the guest's `AF_VSOCK` sockets are kernel objects; cang's guest side creates sockets, never opens a device node | `cang-guest-init/src/guest_init/runtime/vsock.rs:5-68`; host side `launcher.rs:791-893` |
| TSI `dummy0`, `lo`, DHCP | **unaffected** (netns): both run after the pivot and read `/proc/cmdline` (re-mounted) only | `main.rs:91-103`, `env.rs:105-113` |
| `/proc/mounts`-based "already mounted?" tests | still work, but the shadowed bootstrap mounts are *expected* to be absent from the listing (paths not under the reader's root are skipped) | `fs/proc_namespace.c:117-120` with `seq_file.c:507-531` (`__d_path` → `SEQ_SKIP`). Inference from source, not observed (see Limits) |
| everything the *host* wrote into the prepared root | **gone by path**: `/.krun_config.json`, `/init.krun` (added `one_shot`, `init/init-blob/src/config.rs:414-427`), cang's `/.cang_config.json` (`runtime/launch/config/codec.rs:22-38`), host-written `/etc`, every bind graft of the launch, the `--guest-init` override bind (`runtime/session/rootfs/guest_init.rs:24-35`) | they live on the shadowed virtio-fs mount; nothing can path-walk to it |
| the workload's exec path | must exist **in the new root** — cang's exec path is a store path (`runtime/session/rootfs/guest_init.rs:97-126` → `/nix/store/<hash>-cang-…/bin/cang-guest-init`), and the exec happens at `exec.rs:140`, after the pivot | see §1.3 |
| the guest's exit code | **silently lost** on any non-virtio-fs root | see §1.3 |

`/run` is not a tmpfs before or after the pivot: the only tmpfs the init mounts
from config is one entry (`main.rs:116-119`), `fs.rs:95-104` passes no `data`, and
cang's launch never sets one. `/tmp` becomes a tmpfs only later, from
`cang-guest-init` (`crates/cang-guest-init/src/guest_init/runtime/cang.rs:656-689`,
which bails if `/tmp` is mounted as anything but tmpfs).

### 1.3 Two behaviours that break silently — not "loudly"

Both matter more than any mount detail, because neither produces an error.

**(a) The guest's exit code travels over the root share.**
`exec.rs:67-77` (`set_exit_code`) returns immediately unless
`statfs("/").f_type == FUSE_SUPER_MAGIC` (`0x65735546`,
`include/uapi/linux/magic.h:40`), and only then issues ioctl `0x7602` on `/`.
The vmm side stores that value into a per-VM atomic
(`src/devices/src/virtio/fs/augment_fs.rs:751-776`) and gives it precedence over
the vCPU/reset code (`src/libkrun/src/vmm/mod.rs:552-561`). Every fs device is
wired to the same atomic (`src/libkrun/src/api/device_builders.rs:875`, `:920-921`),
so *any* surviving virtio-fs share could carry it — but only if the guest opens
a path on one instead of `/`.

With `/` as btrfs or overlayfs, `statfs("/")` reports `0x9123683E`
(`magic.h:29`) or `0x794c7630` (`magic.h:39`; overlayfs forces its own magic and
takes the rest of the numbers from the upper —
`fs/overlayfs/super.c:276-292`). `set_exit_code` then does nothing, init still
`reboot(RB_AUTOBOOT)`s (`exec.rs:121-123`), the reset path stops the guest with
`FC_EXIT_CODE_OK` (`vmm/mod.rs:88`, `:632-637`, `:650-656`), and **a failing
guest command is reported to cang as success**
(`crates/cang/src/runtime/session/supervisor/entry.rs:190-216` reads the
worker's status as the guest's).

**(b) A store-path exec cannot run before `/nix` exists.**
cang's exec path is `/nix/store/<hash>-cang-…/bin/cang-guest-init`
(`runtime/session/rootfs/guest_init.rs:22-23`, `:97-126`). Today that resolves
because the host grafts `/nix` into the prepared root. After the pivot it must
resolve *in the new root*, before `exec` at `exec.rs:140`; a missing path there
is exit 127 (`exec.rs:141-147`) and a dead boot. Whatever the image/disk split
decides (`tickets/03`), one of these must hold: the image carries `/nix/store`,
or the init mounts the store disk before the workload exec, or the exec path
becomes a path the image itself provides.

---

## 2. Where the overlay step goes

### 2.1 The insertion point

Between the root device mount and the move. Concretely, inside
`mount_block_root_device()` (`fs.rs:152-182`) — or a sibling function called from
the same block (`main.rs:77-81`) — the sequence becomes:

1. `create_dir_all` for the mount points on the *bootstrap* root (as `/newroot`
   is created today, `fs.rs:158`);
2. mount the image **read-only** at `/lower`: `try_mount` already takes the
   option string (`fs.rs:125-148`), the device mount is `MsFlags::empty()` plus
   `data` (`fs.rs:163-169`), and the `ro` token in the data string sets
   `SB_RDONLY` (`fs/fs_context.c:27-34`, `:51-55`) — today no `MS_RDONLY` flag is
   passed, so the option string has to carry it;
3. mount **one** tmpfs and create two directories in it for upper and work
   (`mount(2)` on tmpfs with `size=`; see 2.2);
4. mount `overlay` with `lowerdir=` (the image), `upperdir=`/`workdir=` (the two
   tmpfs subdirectories) at the new root — `Documentation/filesystems/overlayfs.rst:125-128`;
5. `chdir` + `MS_MOVE` + `chroot` exactly as now (`fs.rs:171-176`), then
   `mount_filesystems()` (`fs.rs:179`).

Ordering constraints that decide this placement:

- **After config load** (`main.rs:75`), because the device/fstype/options arrive
  as environment from the config and are applied to the init's env there
  (`config.rs:106-115`; `fs.rs:153-161` reads `env::var` at the pivot).
- **After `mount_filesystems()`** (`main.rs:69`): the mount points are
  directories on the bootstrap root and the overlay mount is a plain `mount(2)`;
  nothing in the composition needs `/proc`.
- **Before `mount_shared_root()`** (`main.rs:80`). This is the sharp one:
  `do_move_mount()` refuses with `EINVAL` if the *parent* of the source mount is
  shared (`fs/namespace.c:3789`). Today the bootstrap root is private at that
  moment and only becomes `MS_REC|MS_SHARED` at step 4, after the move. Any new
  step that marks `/` shared before the move breaks the pivot.
- **Before the workload exec**, and specifically before anything that has to
  resolve a path in the composed root (§1.3b).

### 2.2 What must exist before the overlay mount

- **The image mounted read-only.** `lower` need not be writable
  (`Documentation/filesystems/overlayfs.rst:98-106`). A read-only upper is refused at mount time
  (`fs/overlayfs/params.c:330-334`), and so is any layer that is not a directory
  (`params.c:305-306`).
- **Upper and work on the same *mount*.** `ovl_get_workdir()` compares
  `upperpath->mnt != workpath->mnt` and fails `EINVAL` with "workdir and upperdir
  must reside under the same mount" (`fs/overlayfs/super.c:830-838`); they must
  also be separate subtrees (`:835-838`), and the prose says the same
  (`Documentation/filesystems/overlayfs.rst:128`). So this is **one tmpfs with two
  subdirectories**, not two tmpfs mounts.
- **A sized tmpfs, which nothing in the fork can express today.**
  `mount_tmpfs()` passes `None` as the data (`fs.rs:95-104`), so a tmpfs mounted
  through it has no `size=` and defaults to half of guest RAM
  (`Documentation/filesystems/tmpfs.rst:77-95`). The config's `Mount` has only
  `{destination, type, source}` — no options field
  (`init/init-blob/src/init_schema.rs:26-33`) — and the init consults `mounts`
  only to pick the first `type=="tmpfs" && source=="tmpfs"` destination that is
  not already a mount point (`init-binary/src/config.rs:130-141`). So the
  `--mem`-derived cap cannot ride the existing mount channel.
- **The overlay mount target**: the directory the move will carry, i.e. what
  today is `/newroot`.

### 2.3 What `MS_MOVE` does to an overlay mount

Nothing overlay-specific: `grep -c MS_MOVE fs/overlayfs/*.c` is 0, and
`do_move_mount`/`attach_recursive_mnt` treat the composed mount like any other.
Three consequences follow from the VFS mechanics rather than from overlayfs:

- **`/` gets the overlay's superblock.** After the move the mount at `/` *is* the
  overlay mount, so `statfs("/")` returns `0x794c7630` with the upper's free/total
  numbers (`fs/overlayfs/super.c:284-289`) — i.e. `df /` inside the guest reports
  the tmpfs cap, and §1.3a's exit-code gate fails.
- **Mounts made under the new root travel with it; mounts made elsewhere do
  not.** The tree moves (`fs/namespace.c:2625-2626`), so an upper tmpfs at
  `/upper` (under the soon-to-be new root) reappears as `/upper` inside the
  composed root and is reachable — and writable — from the guest. An upper
  tmpfs mounted outside the moved tree (e.g. on the bootstrap root) is instead
  left under the shadowed root: still mounted, still the overlay's
  `ofs->upper_mnt`, but unreachable by path. Both work mechanically; which one
  is wanted is a composition decision (`tickets/02`), not a mechanism one.
- **The old root is not detached**, so the virtio-fs export stays mounted for the
  VM's lifetime (§1.1) — and the guest can no longer reach it to unmount it.

---

## 3. The cang seams

### 3.1 What exists

`LibkrunApi` (`crates/cang-libkrun/src/api.rs:20-156`) mirrors libkrun's
object model one call per libkrun function; the init-config half is
`:30-45` (`init_config_builder`, `init_builder_args/env/workdir/rlimits/dhcp`,
`init_builder_build`, `init_config_apply_in`). `LinkedLibkrunApi` keeps libkrun
values in an arena and implements each call by taking the slot, calling the Rust
API and putting it back (`src/linked.rs:203-307`); the init builder methods are
`linked.rs:242-281` and `init_builder_build` `Box::leak`s the built `Config`
(`linked.rs:283-288`, rationale in the module comment `:17-20`).

**`set_root_disk_remount` exists in libkrun and is not exposed by cang.** The
builder method is `init/init-blob/src/config.rs:353-381`; it rewrites
`process.env` with `KRUN_BLOCK_ROOT_DEVICE`/`_FSTYPE`/`_OPTIONS` (`:360-380`),
deleting every existing `KRUN_BLOCK_ROOT_*` entry first (`:363`). The chain to
the guest is:

`Builder` env → serialized `/.krun_config.json` (`config.rs:409-427`) →
read by init (`init-binary/src/config.rs:78-89`) → applied to init's environment
(`:106-115`) → `fs.rs:153-161` `env::var` → `try_mount` (`:125-148`).

It is also already in the fork's C ABI: the committed ffier schema has
`set_root_disk_remount` → `krun_init_builder_set_root_disk_remount`
(`deps/libkrun/bindings/init-blob-via-cdylib/ffier-krun_init.json:666-699`,
regenerated by `make gen-init-blob-bindings`, `deps/libkrun/Makefile:134-138`).
cang binds the Rust API directly (`crates/cang-libkrun/src/lib.rs:1-11`), so the
C surface is irrelevant to cang — but it means **route 2 needs no fork change at
all**.

### 3.2 What a new method must pass, and how many

For the plain `root=/dev/vdX` route (route 2): one method, three scalars —
`(handle, device: &str, fstype: Option<&str>, options: Option<&str>) -> Handle`,
the same shape as every other `init_builder_*` (`api.rs:34-39`). Its
`linked.rs` body is two lines around `builder.set_root_disk_remount(...)`.

For the overlay, **one method cannot carry it**, for four independent reasons:

1. the guest sequence has exactly one intermediate mount point and one final
   move (`fs.rs:158-176`); the composition needs a *second* mount (the tmpfs)
   plus the overlay mount itself, and the tmpfs mount needs a `size=` the
   current helper cannot pass (`fs.rs:95-104`);
2. the config's `Mount` type has no options field and the init ignores
   non-tmpfs entries (`init_schema.rs:26-33`, `init-binary/src/config.rs:130-141`);
3. smuggling the whole thing through `KRUN_BLOCK_ROOT_OPTIONS` is self-defeating:
   `set_root_disk_remount` deletes every env key with that prefix on each call
   (`init-blob/config.rs:363`), and a single `(fstype, options)` pair describes
   exactly one `mount(2)`;
4. cang's trait does not expose `Builder::mount` at all (`api.rs:30-45`), so the
   existing `mounts` channel is unreachable from cang today.

Minimum honest delta is therefore **two pieces of data** beyond the device:
the upper tmpfs spec (target + cap) and the overlay's layer options; whether
that is one method taking five scalars or two methods is a naming choice, but the
guest-side sequence also has to grow a step, i.e. it is a fork change
(`init-binary/src/fs.rs` + `init-blob/src/config.rs` + the init-binary config
parser, which duplicates the schema by hand, `init-binary/src/config.rs:39-62`).
Note that any new `Builder` method is exported to the C ABI automatically
(`#[cfg_attr(feature = "ffi", ffier::export)]` on the impl block,
`init-blob/src/config.rs:243`), so the fork's binding JSON must be regenerated in
the same change.

### 3.3 Where the call belongs in the launcher

`configure_init_config` (`crates/cang/src/runtime/vm/libkrun/launcher.rs:727-787`)
is called from `configure()` at `:441` and closes with
`init_builder_build` (`:779`) + `init_config_apply_in` (`:781-784`). The new
builder call belongs in that function, after the DHCP block (`:769-778`) and
before `:779` — i.e. anywhere in the builder chain, all of which runs before the
config is frozen.

Two things around it that are not free:

- **The device name is positional.** `set_root_disk_remount` takes a literal
  path and the fork's init has no label probing (`fs.rs:156`, `try_mount` mounts
  exactly the string given). cang's block devices are named `/dev/vdX` by attach
  order: disks are attached in `config.disks` order at `launcher.rs:517-531`, and
  `config.disks` is assembled in `runtime/session/mod.rs:532-541` (persistent
  disks, then the workspace disk, then the `/nix` lower). The guest side already
  tolerates renumbering because it resolves by btrfs label, not position
  (`cang-guest-init/src/guest_init/components/disk/btrfs.rs:14-54`; the
  `/dev/vda`-style constants at `components/disk/nix.rs:4`,
  `components/disk/workspace.rs:459`, `components/disk/nix_lower.rs:18` are only
  fast-path preferences). libkrun's init cannot reuse that: `blkid`
  (`btrfs.rs:64-86`) is not available to a static init that runs before any
  store is mounted. So the *letter* must be derived on the host from the disk
  order, or the init must grow a label/`GET_ID` probe (the id is already carried
  as the virtio-blk serial, `deps/libkrun/src/devices/src/virtio/block/device.rs:155-173`).
- **The image disk is a normal disk attachment** with `read_only=true`
  (`api.rs:63`, `linked.rs:415-431`), attached in the same loop as every other
  disk; `configure_init_config` only needs its index, so no reordering of
  `configure()` is required.
- **The test double is a second implementation of the trait.** The recording
  fake implements every method plus a `Call` variant
  (`crates/cang/src/runtime/vm/libkrun/tests.rs:167-…`), so each added method is
  three sites (api.rs, linked.rs, tests.rs).

---

## 4. The route not taken: composing in `cang-guest-init`

Mechanically possible, and refused by the kernel unless the guest first repairs
propagation. Facts:

- `cang-guest-init` is **not PID 1**: unless `KRUN_INIT_PID1` is set, the fork's
  init forks and supervises the workload (`exec.rs:85-127`), and cang never sets
  it (no occurrence of `KRUN_INIT_PID1` in `crates/`).
- By the time guest-init runs, the init has already called
  `mount_shared_root()` (`fs.rs:184-193`, `main.rs:80`), which sets
  `MS_REC|MS_SHARED` on `/` and, recursively, every mount under it
  (`fs/namespace.c:2976-3010`). `path_pivot_root()` then refuses with `EINVAL`
  if the new root's *parent* mount is shared (`. :4864-4867`) — and the new
  root's parent is exactly the shared `/`. So a guest-side `pivot_root` needs
  `mount --make-rprivate /` first (or a private mount to hang the new root on),
  then re-sharing afterwards, i.e. the guest takes over a namespace policy the
  init set.
- `pivot_root` also does not unmount the old root: it attaches it at `put_old`
  (`fs/namespace.c:4895-4898`), so the bootstrap root stays *visible* inside the
  guest unless the guest unmounts it, and it reparents root/cwd of every process
  whose root was the old one (`chroot_fs_refs`, `:4905`, semantics documented at
  `:4909-4932`).
- Everything mounted on the old root is left behind on it: `/proc`, `/sys`,
  `/dev`, `/dev/pts`, `/dev/shm`, `/sys/fs/cgroup` (`fs.rs:25-75`) are attached
  to the shadowed root, so the guest path would have to re-implement
  `mount_filesystems()` and keep the two copies in sync.
- And it comes *after* the workload has already started on the virtio-fs root:
  the exec of `cang-guest-init` itself (`exec.rs:140`) and everything that
  resolves before the pivot.

So the cost of the guest route is not one syscall: it is a second implementation
of the boot-time mount policy (filesystems, propagation, `put_old`, re-mounting
afterwards) in a process that is not PID 1, running after the workload has begun,
with no ability to fail the boot — while the fork's init already owns exactly
that sequence and can fail it before any workload exists (`fs.rs:152-182`).

---

## 5. Refusals

Today's failure behaviour, and what is missing for each case:

- **The mount errors are already fatal and loud.** `mount_block_root_device`
  propagates with `?` (`fs.rs:163-176`), `main` returns `Err`
  (`main.rs:57-181`, `fn main() -> anyhow::Result<()>`), Rust prints
  `Error: <chain>` on fd 2 — which `ensure_stdio` pointed at `/dev/console`
  (`main.rs:15-59`) — and PID 1 then exits, which panics the kernel. That is the
  existing idiom to extend; there is no need for a new reporting channel for the
  console half.
- **"Missing image" is indistinguishable from "not asked".**
  `mount_block_root_device` returns `Ok(())` when `KRUN_BLOCK_ROOT_DEVICE` is
  unset (`fs.rs:153-155`), and the bootstrap root then simply stays the root.
  So a *required* root has to be a positive instruction: either the host always
  calls the setter when the mode is on (and the guest refuses a device it cannot
  mount) or a separate "root is required" marker must exist. Without one, a
  wiring mistake boots the empty prepared root as the guest root — the failure
  the ticket names.
- **"Not btrfs" must be pinned by fstype.** `try_mount(source, target, None, …)`
  walks `/proc/filesystems` and mounts the image with the first fs that accepts
  it, only bailing "no supported filesystem found" when all fail
  (`fs.rs:125-148`). Passing `fstype = btrfs` makes a non-btrfs image a hard
  error instead.
- **`mount_or_busy` swallows `EBUSY`** (`fs.rs:11-23`): a target that is already
  a mount point makes a mount "succeed". The pivot path uses `try_mount`'s plain
  `mount::mount` (`fs.rs:133`, `:143`) so it errors, but any new overlay/tmpfs step must
  use the plain form too, or a leftover mount can masquerade as a composed root.
- **The overlay's own refusals already print to the kernel log** — a shared
  upper/work mount (`fs/overlayfs/super.c:830-838`), a non-directory or
  "weird" layer (`params.c:305-306`, `:322-323`), a read-only upper
  (`params.c:330-334`). They reach the guest console through the kernel, not
  through the init's `eprintln!`; both end up in the managed guest kernel
  console log cang already collects (`launcher.rs:666-698`), so the boot fails
  visibly either way — provided the mount error is propagated (`?`) rather than
  ignored, and provided a positive "root is required" instruction makes
  "composed nothing" an error (§5, second bullet).
- **The exit-code channel needs its own decision.** Whatever refuses a boot, a
  guest that *does* boot on a non-virtio-fs root will report every exit status as
  0 unless `set_exit_code` (`exec.rs:67-77`) learns a second carrier — a
  surviving virtio-fs share (any fs device shares the atomic,
  `api/device_builders.rs:920-921`) or the control socket.

---

## 6. What `Config::apply` writes, and whether an overlay fits there

`Config::apply` (init-blob) is the *only* host→guest channel the fork grows
(its own docs: `deps/libkrun/docs/init.md:32`). What it does:

- adds exactly two overlay files: `INIT_PATH` `/init.krun`
  (`init-blob/src/config.rs:59`, `:414-420`) and `/.krun_config.json`
  (`:421-426`), both `one_shot: true`;
- appends `KERNEL_INIT_ARG` `init=/init.krun` (`:62`) to the payload's cmdline
  (`:162`, `:214`);
- writes **no** `KRUN_INIT_PID1` anywhere — `pid1` mode is only the env var the
  caller may pass via `Builder::env` (`init-binary/src/exec.rs:85-87`; no
  occurrence of `KRUN_INIT_PID1` in `init-blob`). cang does not set it.

Both files land on the **bootstrap** root, which is why the init reads them
before the pivot (`main.rs:72-75`) — and why their content cannot be a source of
guest-side configuration after it. Which also means: the `Mount` list and `tmpfs`
field are *pre-pivot* data with one consumer each
(`init-binary/src/config.rs:130-141`, `main.rs:116-119`), and there is **no way
to express an overlay through `Config` today**: no `fs_type`/`options` field on
`Mount` (`init_schema.rs:26-33`), no `Builder::mount_options`, and non-tmpfs
mounts ignored.

One observation about cang's own channel, unrelated to the overlay but on the
same path: cang writes `/.cang_config.json` into the prepared root
(`runtime/launch/config/codec.rs:22-38`, `{"Env":[…]}` from
`runtime/launch/config/guest_env.rs:41-59`) and sets `KRUN_CONFIG` to it from
inside the init config's `process.env` (`runtime/launch/config/mod.rs:182-185`,
`model.rs:68-69`). On Linux the file path is chosen *before* any config env is
applied (`init-binary/src/config.rs:79` then `:106-115`), so that redirect cannot
take effect on the file that carries it; the guest env actually reaches the guest
through the *builder's* env, which the launcher merges before building
(`launcher.rs:735-739`). No reader of `/.cang_config.json` exists under
`crates/` (grep for `cang_config.json`). Under the pivot design this file's
location stops mattering at all, since nothing after the pivot can read the
bootstrap root.

---

## Limits

- **No VM was booted**, so nothing here is a live observation. In particular:
  (a) that the shadowed bootstrap mounts are skipped by `/proc/mounts` is inferred
  from `__d_path`/`SEQ_SKIP` (`fs/proc_namespace.c:117-120`,
  `fs/seq_file.c:507-531`), not watched; (b) that a *rw* btrfs mount of a
  virtio-blk device created with `read_only=true` fails is assumed from the
  device flag (`linked.rs:429`) and not verified; (c) that the exit code really
  reads 0 on an overlay root follows from `set_exit_code`'s `statfs` gate and
  `ovl_statfs` forcing `OVERLAYFS_SUPER_MAGIC`, both read from source.
- **No overlay was mounted** in this ticket's name: tmpfs-as-upperdir (xattr,
  `RENAME_WHITEOUT`, the work-dir probes) belongs to
  `tickets/08-tmpfs-overlay-upper`, which owns the probe table and the failure
  modes; this note only states the mount-order and `MS_MOVE` mechanics.
- The exact `/dev/vdX` a cang launch would hand the init depends on
  `runtime/session/mod.rs:532-541`'s assembly order for the *actual* launch
  shape, which is `tickets/02`/`tickets/03` territory; the note records the
  mechanism (positional naming) and not a chosen index.
- The arm that would settle the live half of §1.3: boot once with
  `init_builder_set_root_disk_remount` wired to the existing prototype image and
  run `sh -c 'exit 3'`, then read (i) `statfs` magic of `/` from the guest,
  (ii) the VM worker's exit status in cang, (iii) `/proc/mounts` and
  `/proc/self/mountinfo` for the shadowed bootstrap mounts, (iv) that
  `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/sys/fs/cgroup` and the
  console ports all work after the pivot. Nothing in this note replaces that arm.
