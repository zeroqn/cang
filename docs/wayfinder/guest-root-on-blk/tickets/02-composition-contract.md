---
label: wayfinder:grilling
title: What is writable, and where does each writable path go?
status: closed
blocked_by: [01-pivot-vs-pid1, 08-tmpfs-overlay-upper]
claimed_by: "bob + pi (2026-11-29)"
---

## Question

With the root a read-only image and a tmpfs upper (`05-write-regression-levers`),
the host no longer writes *anything* into the guest's root, and the guest's whole
writable surface is the upper. Today it is a host-composed directory: bind grafts
for every launch mount (`crates/cang/src/runtime/vm/prepared_root/mod.rs:113`),
boot-written `/etc` (`prepared_root/etc.rs:30`, with `:46` refusing an `/etc`
that is not a real directory because the image's `/etc` is a store symlink), and
`/.cang_config.json` written into the root (`runtime/launch/config/config/codec.rs:22`).

Decide, with bob in the room, the composition contract:

1. **What stays a graft** (host-side mounts the launch still performs):
   `/workspace`, `/nix`, `~/.cargo`, the cache mounts, the `--guest-init`
   override. Which of them must remain host-visible for `cang exec`, attach and
   the workspace relay to work at all, and which could become guest-side mounts.
2. **What goes on the upper**: `/etc` (hostname, hosts, passwd/group,
   `resolv.conf`), `/var`, `/root`, `$HOME`'s non-grafted parts, and the
   `/run/cang/*.status` files (see `04-host-postmortem-and-preserve-debug`).
   Which of these must survive the guest's death, and which are allowed to be
   RAM that vanishes?
3. **`/.cang_config.json`**: libkrun's init reads it *before* any pivot, from the
   bootstrap root, so it cannot live on the block image or the upper. Say where
   the bootstrap root keeps it and what happens after the pivot.
4. **`require_real_etc_dir`'s rule** (a real `/etc`, not the image's symlink):
   does the overlay make it moot, or does the guest still need the check on the
   *upper's* `/etc`?
5. **`redirect_dir`**: `08-tmpfs-overlay-upper` found that renaming a **lower
   directory** returns `EXDEV` at the default `redirect_dir=follow`, and only
   `redirect_dir=on` makes it work (by writing `trusted.overlay.redirect` into the
   upper). Decide whether the mount passes it: a root tree gets directory renames
   when a package manager moves `/usr/lib/x` or a build's `mv` crosses a
   directory that lives in the lower. Say which of the two, and what `on` costs
   (an extra xattr write per redirected rename, and the redirect's lifetime in
   the upper).
6. **The upper's cap rule**: a fraction of `--mem` (Q5 = b), with the `ENOSPC`
   message naming the cap. Pin the fraction, and say what the guest does when a
   mount (`/tmp`?) should have its own tmpfs instead of sharing the upper's.

Answer as the composition contract: what the bootstrap root holds, what the image
holds, what the upper holds, who mounts what in which order, and the refusal cang
prints when one piece is missing (never a guest booted on the wrong root).

## Resolution (2026-11-29, bob + pi)

Bob answered all six questions; his Q8 answer also sharpened the mechanism, which
is recorded first because it decides how the rest is written.

**0. The mechanism: one rendezvous share, guest-side bind mounts (bob's Q8
refinement).** Today there is exactly **one** virtio-fs device - the root export
(`runtime/vm/libkrun/launcher.rs:451` `fs_device_new(CANG_FS_ROOT_TAG, ...)`) - and
`/workspace`, `/nix`, `~/.cargo` and the caches are all **grafts inside that one
export** (`runtime/vm/prepared_root/mod.rs:113`). A block root cannot be grafted
into, so the export becomes a *rendezvous directory*: `bootstrap/` (the init's own
files) plus one subdirectory per thing the guest must see. The fork's init mounts
that tag as `/` exactly as it does today, pivots into the overlay, and then
**re-exposes the share at a fixed path inside the new root** (a bind of the same
tag, which is the one step that is new); `cang-guest-init` creates each target on
the upper and `mount --bind`s the subdirectory into place, before the prep steps
that need it. Three consequences to honour in the implementation:

- the re-exposure has to happen *in the fork's init* (after the pivot the old root
  is shadowed, not visible), so it is one more init-config field, not a guest trick;
- `/nix` must be mounted before anything execs a store path
  (`crates/cang/src/runtime/session/rootfs/guest_init.rs:97-126`), and `/workspace`
  before the relay starts (`crates/cang-guest-init/src/guest_init/runtime/cang.rs:230-245`
  is where both belong, as named `measure_result` steps);
- a failed bind mount must be a **hard refusal** with a named error - an empty
  target directory is indistinguishable from a guest that mounted nothing, and a
  task would then write into the tmpfs upper and lose the work at exit.

**1. What stays host-directed (Q8 = b).** `/workspace` and `/nix` keep arriving
from the host through the rendezvous share; the app-level mounts (`~/.cargo`, the
sccache/kache dirs, the magic-context dirs) also stay host-backed but are mounted
by the guest rather than grafted by the host, so the fork's init config carries one
share instead of one mount per path.

**2. `/etc` (Q9 = a).** The guest writes it on the upper at boot from values the
init config/env carries - `hostname`, `hosts`, `resolv.conf`
(`runtime/vm/prepared_root/etc.rs:22-34` shows they are three small files computed
per launch). Nothing is baked into the image, and `require_real_etc_dir`'s rule
(`etc.rs:46`: a real `/etc`, never the image's store symlink) is satisfied by
construction because the guest creates the directory on the upper.

**3. `/.cang_config.json` (Q10 = a).** It stays on the bootstrap root, where
libkrun's init reads it before any pivot (`init-binary/src/main.rs:75`), and it is
**not** copied onto the upper: nothing post-pivot reads it, and a second copy is a
stale second source of truth. If a post-pivot consumer ever appears, the value
travels as env, not as a resurrected file.

**4. The upper's cap (Q11 = 25% of `--mem`), printed and named.** With the default
4 GiB guest that is 1 GiB of writable root, against the ~0.35 kB a task-shaped
workload actually writes there (`notes/02`). The launch log carries the number,
and the refusal is a named `ENOSPC` so a task that fills it learns *what* it filled
rather than a bare error. `size=` is on the single tmpfs that carries `/upper` and
`/work` (`notes/05`: overlayfs requires one mount for both), so the cap bounds
copy-up *and* work-dir churn together.

**5. `redirect_dir=on` (Q12).** Renaming a directory that lives in the lower
returns `EXDEV` without it (`notes/05`), which would surface inside a task as a
mysterious `mv` failure; the cost is one `trusted.overlay.redirect` xattr per
redirected rename.

**6. `/tmp` and `/run` are each their own tmpfs (Q13 = b).** `/tmp` already is one
(`runtime/cang.rs:655` `ensure_tmp_tmpfs_mounted`); `/run` becomes one so per-boot
state is not mixed into the writable root and its size does not depend on another
filesystem. **What that means for the guest's status files is not decided here**:
today they land on the root and are therefore host-readable after the guest dies,
and ticket `04-host-postmortem-and-preserve-debug` owns that choice - including a
new, cheap option this resolution exposes: the rendezvous share can carry a
*host-visible* per-task subdirectory, so a status can be written straight to the
host without a new disk or a new channel.

**Still open, and owned elsewhere:** whether the root image carries the store or
leaves it to the `/nix` lower (`03-image-build-and-reuse`, which decides how many
block disks a launch has), the `--workspace-disk` interaction, and mode-versus-
default.

**Confirmed live (2026-11-29, `notes/07-copy-up-and-ram-arm.md`):** the 25 % cap
fails as a clean `ENOSPC(28)` on `write` and `SIGBUS` on a faulted mmap in a
`size=64M` arm, with the guest alive and no OOM kill; `redirect_dir=on` makes a
lower-directory rename work at 0.21-0.27 ms copying no data, against `EXDEV(18)` at
the default; copy-up costs the file's bytes (1 MiB: 2.6 ms; 100 MiB: 38.7 ms) and
`chmod` costs the same as a write; unlinking inside a 1 002-entry lower directory
does not copy the directory; and the lower image stays byte-identical through all
of it. One caveat for anything that identifies files by inode: with `index=off` a
copy-up breaks lower hard links and gives the file a new `st_ino`.
