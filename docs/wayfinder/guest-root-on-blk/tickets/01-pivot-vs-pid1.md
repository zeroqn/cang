---
label: wayfinder:research
title: Can libkrun's init mount the root overlay, and what survives that pivot?
status: closed
blocked_by: []
claimed_by: "res-boot-shape"
---

## Question

The effort's shape (`05-write-regression-levers`, bob's Q6): libkrun's init
mounts the **read-only root image at `/lower`**, a **tmpfs at `/upper` and
`/work`**, composes overlayfs, `MS_MOVE`s it to `/` and chroots - the same
function that already pivots into a block device
(`deps/libkrun/init/init-binary/src/fs.rs:152` `mount_block_root_device`, with
`/.krun_config.json` loaded first at `init-binary/src/main.rs:75`). Settle from
primary sources in this tree what that costs, with `file:line`:

1. **The fork's init today.** Walk `mount_filesystems()`, `config::load()`,
   `mount_block_root_device()` and `mount_shared_root()` in order
   (`init-binary/src/main.rs:60-95`) and list exactly what a pivot re-creates and
   what it loses: `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`,
   `/sys/fs/cgroup`, the console fds and `TIOCSCTTY` (`main.rs:87-90`), TSI's
   dummy interface, the DHCP client, and the vsock ports that carry console,
   `cang exec` and `cang attach`.
2. **The overlay step itself.** Where does it go in that sequence, what must
   exist before it (the image mounted ro, a tmpfs large enough for
   `/upper`+`/work`), and what does `MS_MOVE` do to an overlay mount?
   (`08-tmpfs-overlay-upper` answers the overlayfs-specific half; this ticket
   owns the init sequence.)
3. **The seams in cang.** `crates/cang-libkrun` (`api.rs`, `linked.rs`) does not
   expose `set_root_disk_remount` (`init-blob/src/config.rs:354`) at all. Say
   what a new `LibkrunApi` method needs to pass through, whether one method can
   carry both "root device" and "overlay it" or whether that is two, and where
   the call belongs in `runtime/vm/libkrun/launcher.rs:727`
   `configure_init_config`.
4. **The cost of the route not taken.** Composing the overlay in
   `cang-guest-init` instead would need a second `/` transition (`pivot_root`
   from a ro root). Say what that would cost and why the fork route was chosen -
   one paragraph, so the rejected alternative is on record.
5. **Refusals.** What the fork must do when the image is missing, is not btrfs,
   or the overlay cannot be composed: fail the boot loudly with a message on the
   console, never boot the empty bootstrap root as the guest's root.

Answer as the init sequence (numbered, with the cang call that drives it), the
`LibkrunApi` delta, and the refusal list.

## Resolution (2026-11-29)

Detail, citations and limits: `notes/03-init-overlay-mount-sequence.md`.

1. **The init today, and the pivot's bill.** Order: stdio ctor (`main.rs:20-59`)
   → `mount_filesystems()` (`main.rs:69`) → `config::load` **before** any pivot
   (`main.rs:72-75`; `docs/init.md:20-21` has steps 3/4 backwards) →
   `mount_block_root_device()` (`fs.rs:152-182`: mount at `/newroot`, `chdir`,
   `MS_MOVE`, `chroot`, and a **second** `mount_filesystems()`) →
   `mount_shared_root()` (`fs.rs:184-193`) → `setsid`+`TIOCSCTTY`
   (`main.rs:83-84`) → DHCP/TSI (`main.rs:91-103`) → env/hostname/rlimits/cwd →
   fork+exec+supervise (`exec.rs:89-148`). **Re-created:** `/proc`, `/sys`,
   `/dev`, `/dev/pts`, `/dev/shm`, `/sys/fs/cgroup` (`fs.rs:179`); the pre-pivot
   instances stay mounted under the shadowed old root (`fs/namespace.c:2736-2758`,
   never unmounted). **Kept:** the console tty and its `TIOCSCTTY` (an fd, not a
   path), the `krun-*` console ports (re-opened from the *new* `/sys`+`/dev`,
   `exec.rs:32-64`), all vsock (a kernel device; the guest side is pure
   `AF_VSOCK` sockets), TSI/DHCP/netns. **Lost:** every path the host wrote into
   the prepared root (`/init.krun`, `/.krun_config.json`, `/.cang_config.json`,
   host `/etc`, all bind grafts, the `--guest-init` override bind) — and two
   things that fail *silently*: libkrun's own exit-code channel (`exec.rs:67-77`
   gates on `statfs("/")` being virtio-fs, so on an overlay root `set_exit_code`
   returns early and the **worker** exits 0 whatever the task did - see the
   correction below) and a store-path exec path that needs `/nix` mounted before
   the workload exec (`runtime/session/rootfs/guest_init.rs:97-126`,
   `exec.rs:140`).
2. **Where the overlay step goes.** Between the image mount and the move: mount
   the image ro at `/lower` (`MsFlags::empty()` today, so `ro` must come in the
   option string — `fs_context.c:31`), mount **one** tmpfs and mkdir upper+work
   in it (upper and work must be on the same *mount*,
   `fs/overlayfs/super.c:830-838`), mount `overlay` at the new root, then
   `MS_MOVE`+`chroot` as now. It must precede `mount_shared_root()`: a moved
   mount whose parent is shared is refused (`fs/namespace.c:3789`). A sized
   tmpfs is **not expressible today**: `mount_tmpfs` passes no data
   (`fs.rs:95-104`), `Mount` has no options field (`init_schema.rs:26-33`), and
   the init only honours one tmpfs entry (`init-binary/src/config.rs:130-141`).
   `MS_MOVE` has no overlayfs veto (`fs/overlayfs/*.c` mentions it 0 times), `/`
   ends up with the overlay superblock (`ovl_statfs`, `super.c:276-292`, so
   `df /` reports the upper's numbers), mounts made *under* the new root travel
   with it and become visible inside, mounts made elsewhere stay shadowed but
   alive.
3. **The cang seams.** `crates/cang-libkrun/src/api.rs:30-45` has the init
   builder; `set_root_disk_remount` (`init-blob/src/config.rs:353-381`) is one
   new `init_builder_*`-shaped method and nothing more — the fork's C ABI already
   exports it (`bindings/init-blob-via-cdylib/ffier-krun_init.json:666-699`), so
   route 2 needs no fork change. **One method cannot carry the overlay**: the
   guest sequence is one mount plus one move (`fs.rs:158-176`), the tmpfs needs a
   `size=` no helper can pass, `Mount` has no options, `set_root_disk_remount`
   deletes every `KRUN_BLOCK_ROOT_*` key on each call
   (`init-blob/src/config.rs:363`), and `Builder::mount` is not in the trait.
   The delta is at least two more pieces of data (upper spec + overlay options)
   plus a new guest-side step = a fork change. The call belongs inside
   `configure_init_config`, after the DHCP block and before `init_builder_build`
   (`launcher.rs:769-779`); the device it names is positional (`/dev/vdX` by
   attach order, disks at `launcher.rs:517-531`, assembled at
   `runtime/session/mod.rs:532-541`), because libkrun's init cannot probe a
   label (`fs.rs:156`) while cang's guest resolves disks by btrfs label
   (`cang-guest-init/.../disk/btrfs.rs:14-54`).
4. **The route not taken.** `cang-guest-init` is not PID 1 (`exec.rs:85-127`;
   cang never sets `KRUN_INIT_PID1`), and by the time it runs the init has set
   `MS_REC|MS_SHARED` on `/` (`fs.rs:184-193`), so `pivot_root` returns `EINVAL`
   on the shared parent mount (`fs/namespace.c:4864-4867`) until the guest
   makes the root private again; the old root would stay visible at `put_old`
   (`:4895-4898`), and `/proc`,`/sys`,`/dev`,`/dev/pts`,`/dev/shm`,
   `/sys/fs/cgroup` would be left on it, so the guest re-implements
   `mount_filesystems()`. All of it after the workload has already started on
   the virtio-fs root, in a process that cannot fail the boot — while the fork's
   init already owns that sequence and fails it (`?` everywhere) before any
   workload exists.
5. **Refusals.** Mount errors already are loud: `?` → `main` returns `Err` →
   `Error: …` on fd 2 = `/dev/console` (`main.rs:20-59`) → PID 1 exits → kernel
   panic. What must be added: (a) a positive "root is required" instruction,
   because a missing `KRUN_BLOCK_ROOT_DEVICE` is indistinguishable from "no
   pivot" (`fs.rs:153-155`) and boots the bootstrap root; (b) `fstype` pinned to
   btrfs, since `try_mount(…, None, …)` walks `/proc/filesystems` and mounts the
   image as whatever accepts it (`fs.rs:125-148`); (c) no `mount_or_busy` in the
   new steps (`fs.rs:11-23` turns `EBUSY` into success, so a stale mount can
   masquerade as a composed root); (d) the overlay's own refusals
   (`super.c:830-838`, `params.c:305-306`, `:322-334`) print in the kernel log
   and land in cang's managed console log, so they need no new channel; (e) the
   exit-code carrier has to move, or every non-virtio-fs boot reports success
   (§1).

## Correction (pi, review of 2026-11-29)

§1's exit-code finding is directionally right but its consequence was overstated.
cang does **not** take a task's exit code from libkrun's `KRUN_EXIT_CODE` ioctl: it
observes it on the attach protocol and writes it host-side into the managed task
dir (`crates/cang/src/runtime/session/supervisor/command.rs:183-193`
`write_observed_guest_exit`, `managed_exit_marker.rs:31-48`), and the worker's own
status is only consulted for the mismatch check
(`command.rs:387-395`; `if status.success() { return Ok(ChildStatus::exited(guest_code)) }`).
So the precise damage of the `statfs("/")` gate is: **the worker's exit status
stops carrying the guest's code**, which (a) removes the signal
`managed_helper_status_is_marker_explained` compares against, (b) makes anything
outside cang that relies on libkrun's exit code (an out-of-tree C ABI harness) see
0 for a failed task, and (c) leaves cang correct only because it has its own
carrier - which is exactly the carrier ticket `04-host-postmortem-and-preserve-debug`
must keep working when the root is no longer a host directory. The fork fix is
one line of policy (accept a non-virtiofs `/` when the pivot config asked for it),
and it belongs to whoever implements ticket `01`'s route.

**The one fact that most constrains the design:** the fork already has the pivot
it needs, so the effort is a *config + guest-sequence* change, not a new boot
loader — but two of the things that come free with a virtio-fs root are not free
any more, and neither of them errors: the guest's exit status (`exec.rs:67-77`)
and the ability to exec a `/nix/store` path before `/nix` exists
(`rootfs/guest_init.rs:97-126`, `exec.rs:140`). Both must be decided before the
image's contents are settled.
