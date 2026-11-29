---
label: wayfinder:map
title: Booting cang's guest root from a btrfs block image
---

## Destination

A **decided, specified** design for serving the guest root as a **read-only
shared block image composed by the guest as overlayfs over a per-guest tmpfs
upper**, so the root's metadata stops paying a FUSE round trip per entry while
nothing a task writes ever touches a disk. The destination is the spec plus an
ADR, not the implementation:

- the boot sequence (bootstrap virtio-fs root -> libkrun's init mounts the image
  ro, tmpfs `/upper`+`/work`, composes the overlay, pivots, re-exposes the
  rendezvous share) and its `LibkrunApi` delta;
- where every writable path goes (the upper) and what stays a graft, plus the
  upper's cap rule;
- how the one image per digest is built, keyed and published, and what that
  replaces (`/nix`'s block lower, or the farm, or both);
- what replaces host-side visibility of a dead guest's statuses;
- the residual costs (overlay copy-up, tmpfs RAM) measured live, and the live
  arms that decide it.

"The way is clear" means no decision is left before someone builds it - or, if a
ticket kills it (the overlay-upper viability question below is the sharpest), the
map ends by recording that verdict with its number.

**Status 2026-11-29:** the decisions are made - the pinned 7.3.6 kernel accepts a
tmpfs upper, the init sequence is specified, the writable surface and the
rendezvous-share mechanism are decided, the image is priced and keyed, and the
copy-up/cap costs are measured live. What is left on the map is the **acceptance-arm
set** (`07`) that a real boot is scored against.

**Redrawn 2026-11-29** after the write-regression grill
(`tickets/05-write-regression-levers`): bob's shape is a **read-only image shared
by all guests** with a **tmpfs upper**, not a per-task writable btrfs root. The
measured 1.7-1.8x write regression
(`notes/01-root-on-blk-arm-2026-11-28.md`) belongs to the *rejected* design and is
kept only as its price; the costs that matter now are overlay copy-up and tmpfs
RAM (`tickets/09-copy-up-and-ram-arm`), and the design lives or dies on whether
the pinned 7.3.6 kernel accepts tmpfs as an upperdir
(`tickets/08-tmpfs-overlay-upper`).

## Notes

**Domain.** cang's guest root is ONE host-composed directory shared over virtio-fs
and mounted as `/`: `runtime/vm/libkrun/launcher.rs:451` `fs_device_new(CANG_FS_ROOT_TAG,
&config.task_rootfs, false)`, where `task_rootfs` is the *prepared root*
(`runtime/session/supervisor/vm_child.rs:642` `with_root_export(prepared_root.root())`).
The prepared root is built on the host: the task rootfs snapshot bind-grafted in
(`runtime/vm/prepared_root/mod.rs:113`) then every launch mount grafted at its
target, plus boot-written `/etc`
(`runtime/vm/prepared_root/etc.rs:30` `materialize`, and `:46`
`require_real_etc_dir` insists `/etc` is a *real directory* and not the image's
symlink) and `/.cang_config.json` written straight into the root
(`runtime/launch/config/codec.rs:22`). The launch's disks are assembled at
`runtime/session/mod.rs:532`.

**The fork already ships the pivot.** `deps/libkrun/init/init-blob/src/config.rs:354`
`set_root_disk_remount(device, fstype, options)` writes `KRUN_BLOCK_ROOT_*` into
the init config; `deps/libkrun/init/init-binary/src/fs.rs:152`
`mount_block_root_device()` mounts it, `MS_MOVE`s it over `/` and chroots, and
`init-binary/src/main.rs:75` loads `/.krun_config.json` *before* that pivot
(`:79`). The pinned firmware has `CONFIG_BTRFS_FS=y` and `CONFIG_VIRTIO_BLK=y` in
all four x86_64 configs and `CONFIG_BLK_DEV_INITRD` **off**
(`deps/libkrunfw/config-libkrunfw_x86_64:2869`, `:1515`, `:243`), so no initramfs
is needed. `crates/cang-libkrun` does not expose that call yet: the seam is
`LibkrunApi` + `linked.rs` + one call inside `launcher.rs:727`
`configure_init_config`.

**The measured price is in hand.** `notes/01-root-on-blk-arm-2026-11-28.md`
(6 live boots, both `/nix` shapes): a cold walk of the root's own tree is **12.2x**
slower on virtio-fs (761 vs 62 us per entry), 200 PATH stats **6.5x**, exec a
wash, and fsync'd writes **1.7-1.8x slower on blk**. The root tree is a
4 792-symlink farm into `/nix/store` plus 17 MB, so the farm is cheap and the
store is where the volume is - and the store already has a block path.
Share the same bytes across arms and hold everything else equal (the arm lives
in `tools/root-on-blk/` on branch `proto/root-blk`, commit `861a654f`).

**The redrawn shape, and what it costs.** The image is read-only and shared by
every concurrent guest, so there is no per-task image copy and no guest btrfs
journal on any write; the task's writes live in a tmpfs upper whose size cap
comes from `--mem`, and the overlay is mounted by libkrun's init, extending the
pivot at `deps/libkrun/init/init-binary/src/fs.rs:152`
(`set_root_disk_remount`, `init-blob/src/config.rs:354`, is not exposed by
`crates/cang-libkrun` yet). Two consequences found while grilling: `/etc` and
`/.cang_config.json` must be produced by the guest or the bootstrap root, not
written into the root by the host; and **`/run` is not a tmpfs in the guest
today** (`init-binary/src/fs.rs:24-70`, guest-init's `/run/cang` sits on the
root), so the guest's status files would move from "readable on the host after a
dead guest" to "gone with the RAM" - `tickets/04-host-postmortem-and-preserve-debug`.

**Standing preferences for this effort.** The "fewer blk" rule from
`docs/wayfinder/workspace-virtiofs-performance/MAP.md` applies: a new block disk
has to displace work from an existing one, and a blk lever that only saves a
comma is out. `--seccomp=off --landlock=off` arms are for comparison only; any
"it pays" claim needs a confined guest. Consult the `wayfinder` and
`domain-modeling` skills when resolving.

## Decisions so far

- [Is the measured write regression acceptable, or which lever fixes it?](tickets/05-write-regression-levers.md)
  (2026-11-29): designed away - the root image is read-only and shared, the
  writable layer is a `--mem`-capped tmpfs upper, and the 1.7-1.8x belongs to the
  rejected writable-btrfs-root design. No write lever ships; `noatime` is
  unconditional.

- [Can libkrun's init mount the root overlay, and what survives that pivot?](tickets/01-pivot-vs-pid1.md)
  (2026-11-29): the pivot is already in the fork - the overlay belongs between the
  image mount and the `MS_MOVE`, before `mount_shared_root()`, with **one** tmpfs
  carrying `/upper`+`/work` and `/` ending on the overlay's superblock. One
  `LibkrunApi` method cannot carry it (the mount needs data and a guest-side
  step), the fork's C ABI already exports the setter, and `root=/dev/vda` is
  unreachable because `CONFIG_BLK_DEV_INITRD=n` - the bootstrap virtio-fs root is
  mandatory.

- [What do seccomp and Landlock need for a read-only-root boot with a tmpfs upper?](tickets/06-confinement.md)
  (2026-11-29): zero seccomp delta (the 105-entry allowlist already covers the
  block path, and `mount`/`umount2` are guest-side and pinned absent), Landlock
  already grants a read-only image via `disk_rule`, and all four firmware configs
  carry `OVERLAY_FS`/`TMPFS*`/`BTRFS_FS`/`VIRTIO_BLK`. Load-bearing: the image must
  live **outside every read-write-granted ancestor**, or its `ReadOnly` rule is
  theatre - which constrains where the image is stored.

- [Does the pinned 7.3.6 kernel accept a tmpfs upperdir for overlayfs?](tickets/08-tmpfs-overlay-upper.md)
  (2026-11-29): **yes, every probe passes** - `d_type`, `O_TMPFILE`,
  `RENAME_WHITEOUT` (tmpfs mints the char 0/0), xattrs, fh decode - with
  `trusted.*` and no `userxattr`; `MS_MOVE` carries the overlay; one tmpfs bounds
  `/upper`+`/work` under one `size=`, its cap is `ENOSPC` on `write` and `SIGBUS` on
  a faulted mmap, and `fsync` is a noop. Constraint it exposed: renaming a **lower
  directory** is `EXDEV` unless the mount passes `redirect_dir=on`.

- [What is writable, and where does each writable path go?](tickets/02-composition-contract.md)
  (2026-11-29): one **rendezvous** virtio-fs share (the bootstrap root) holds a
  subdirectory per thing the guest must see, and the fork's init re-exposes it
  inside the new root after the pivot so `cang-guest-init` can `mount --bind` each
  target in place; `/etc` is written by the guest on the upper; `/.cang_config.json`
  stays on the bootstrap root and is never copied; the upper's cap is 25 % of
  `--mem`, printed, with a named `ENOSPC`; `redirect_dir=on`; `/tmp` and `/run` are
  each their own tmpfs. A failed bind mount is a hard refusal, never an empty
  directory.

- [What do copy-up and the tmpfs cap actually cost a task?](tickets/09-copy-up-and-ram-arm.md)
  (2026-11-29): copy-up costs exactly the file's bytes (1 MiB: 2.6 ms, 100 MiB:
  38.7 ms, and `chmod` the same as a write); unlinking inside a 1 002-entry lower
  directory does not copy the directory; a lower-directory rename is `EXDEV(18)`
  without `redirect_dir=on` and 0.21-0.27 ms with it; the cap fails as a clean
  `ENOSPC(28)` / `SIGBUS` with the guest alive and no OOM kill; `fsync` on the upper
  is free; and the read-only lower stays byte-identical throughout. Do not key on
  `st_ino` - `index=off` gives a copied-up file a new inode and breaks lower hard
  links.

- [How is the shared read-only root image built, keyed and published?](tickets/03-image-build-and-reuse.md)
  (2026-11-29, closed on bob's `go`): the image carries the **farm only** - 7.74
  MiB exclusive, 0.48 s, built by the `/nix` lower's own
  `mkfs.btrfs --rootdir --reflink --shrink` in `buildah unshare` - and the store
  stays the `/nix` lower, because a store in the root image would put every store
  write in the root's volatile upper and would rebuild 279 MiB/41 s per image
  digest instead of keying on store content. Images live in `image_cache_dir()`
  (outside the Landlock read-write ancestors), publish temp+rename under
  `ImageLock`, key on **content** (never the digest - `fsid` differs), and a cold
  miss blocks for the build rather than falling back. At most three block devices;
  the "fewer blk" rule was written about hand-grown disks, which this is not.

- [What replaces host-side access to a dead guest's statuses and root?](tickets/04-host-postmortem-and-preserve-debug.md)
  (2026-11-29): statuses are written through the **rendezvous share** into a
  host-visible per-task directory, so a dead guest's `scx`/`nix-prep`/`podman-prep`/
  `fd-pressure`/`responsive` statuses are readable on the host with no new device
  and no new channel; `--preserve-debug` keeps the state dir, the console log and
  those statuses and never materialises the tmpfs upper; a dead guest's root is
  inspected offline from the image recipe, not by mounting it; and the refusal
  names what is preserved and where.

## Not yet specified

- Whether three virtio-blk devices cost anything measurable at boot (root image,
  container store, `/nix` lower); `03` records the two-device fallback.
- Whether root-on-blk is a mode (`--root=blk`) or the default, and the refusal a
  non-btrfs state root gets (today's task-rootfs backend already needs btrfs, so
  this may be a non-question).
- aarch64 and the `-kvm-lto`/`-kvm` firmware variants: same defconfig symbols,
  untested.
- Documentation shape for "the root is disposable": where build output belongs
  (`/workspace`), and what a task loses when it dies mid-write. Now a writing
  decision rather than a technical one - the copy-up numbers bound it.
- Whether the upper's 25 % cap needs a floor for sub-2 GiB `--mem` launches.

## Out of scope

- 9p, a FUSE client in the guest, or virtiofsd: the fork has none of them
  (`deps/libkrun/src/devices/src/virtio/`), and adding one is a different effort.
- Any host-side sync-back of the guest root: the guest image is authoritative
  (`docs/wayfinder/workspace-virtiofs-performance/MAP.md`).
- DAX (`docs/wayfinder/workspace-virtiofs-performance` settled its own levers).
- Making the root image writable per task (the design the arm measured). It is
  rejected, and its numbers stay in `notes/01` as its price.
- Keeping host-side `find`/`du` performance on the root as a goal in itself -
  the shares that stay are measured on their own merits.
