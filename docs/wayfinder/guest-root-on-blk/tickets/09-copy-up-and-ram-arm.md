---
label: wayfinder:prototype
title: What do copy-up and the tmpfs cap actually cost a task?
status: closed
blocked_by: [08-tmpfs-overlay-upper]
claimed_by: "proto-copyup-arm"
---

## Question

The redraw replaces "writable btrfs root" with "read-only image + tmpfs upper",
which removes the measured journal cost (`05-write-regression-levers`) and
introduces two costs nobody has measured in cang:

1. **Copy-up.** The first write to a file that lives in the lower copies the
   whole file into the upper. For a root made of store symlinks that is mostly
   trivial - a symlink copy-up is a symlink - but `/etc` files, anything a
   package manager rewrites, and any **directory** copy-up (a whole directory
   tree when a file inside is renamed/removed) are not. Measure: a single-file
   rewrite of a 1 MiB lower file, a 100 MiB lower file, an `unlink` inside a
   directory with 1 000 lower entries, a `rename` over a lower file, and
   `chmod`/`chown` on a lower file - wall time each, and bytes copied into the
   upper (`/proc/meminfo Shmem`, before/after).
2. **The tmpfs cap.** With `size=` derived from `--mem` (`05`, Q5), what a
   writer sees at the cap: `ENOSPC` from `write(2)`? A `SIGBUS` on an mmap'd
   write? Does the guest stay alive and report it, or does the OOM killer get
   involved through shmem accounting? Measure it by filling the upper to the cap
   and then past it, and quote the errno and the guest's survival.

Use the arm machinery in `tools/root-on-blk/` (worktree `proto/root-blk`, commit
`861a654f`): the probe already mounts the same tree from a btrfs image on
virtio-blk, so an overlay can be composed on top of it inside one ordinary
guest - lower `/mnt/cang-proto`, upper a tmpfs - without waiting for the fork's
init to grow the overlay step. That composition is the *first* arm and it is
also the fixture for `08`'s probe table if any probe is only answerable live.

Answer with a table of (scenario, wall time, bytes copied into the upper),
the cap's exact failure mode, and a recommendation for the cap fraction that
`02-composition-contract` should pin.

## Proposal (needs bob's reaction)

Live, four boots, one ordinary `--mem 4` guest, the same btrfs image mounted
read-only on virtio-blk and composed as overlayfs over a tmpfs upper *inside* the
guest. Numbers and recipe: `notes/07-copy-up-and-ram-arm.md`; consoles
`/home/dev/disp/rootblk-20261128T041752Z/logs/ovl-ovl{1,2,3,4}.console`.

**1a. Copy-up is a whole-file data copy, always, and its cost is the file.**
`metacopy` is off at the pin (`fs/overlayfs/params.c:41`,
`config-libkrunfw_x86_64-kvm-lto:2906`), and `copy_up.c:282`'s
`vfs_clone_file_range` cannot work btrfs->tmpfs, so every copy-up runs the 1 MiB
chunk loop. With the guest's cache dropped and the image warm on the host
(median of 3): 1 MiB = **2.6 ms**, 100 MiB = **39 ms**, and a `chmod` on those
same files costs **2.7 ms / 37 ms** - identical, i.e. a metadata change is a full
data copy. `Shmem` grows by exactly the file (976 kB, 102 236 kB). Symlink
copy-up is a symlink: `utime` on a store symlink = **0.2-0.25 ms**, 1 symlink and
1 directory in the upper, 0 regular bytes.

**1b. The millisecond-vs-second spread in the 100 MiB rows is the *lower's* page
cache, not the upper.** Same copy measured 37 ms (guest cache dropped, image warm
on the host), 27-264 ms (warm arms), and **219-3 159 ms** when the image's own
bytes are cold - a copy-up reads the whole file from btrfs over virtio-blk before
writing it to tmpfs. The design should quote "the file's size at the transfer
rate of the image's reads", never a single number; and since a task writes
~0.35 kB to the root (`notes/02` §3), the rows that matter are the sub-millisecond
ones.

**1c. A directory is never copied.** `unlink` of one name inside a 1 002-entry
lower directory: **0.61-0.65 ms** first (0.14-0.25 ms afterwards), and the upper
receives an *empty* directory plus one char 0/0 whiteout. Second unlink 0.42 ms,
new file 0.45 ms. The design's "directory copy-up" fear is unfounded for the
merge paths; the real cost is per whiteout, not per entry.

**1d. `rename` over a lower file is fine (0.31-0.38 ms, one whiteout for the old
name); `rename` of a lower directory is `EXDEV` at the default and works with
`redirect_dir=on` (0.21-0.27 ms, 2 dirs in the upper, 0 data copied, rename-back
0.01 ms).** That is `tickets/02`'s question answered live: pin
`redirect_dir=on` in the composition spec, or a package manager's
`mv /usr/lib/<pkg>` fails.

**1e. `index=off` breaks lower hard links on copy-up** (x: ino 1271->76,
nlink 2/2 -> 1/2, y untouched) and `xino=off` means inode numbers are per-layer,
though a single-link path's `st_ino` did stay the lower's number across its
copy-up. Nothing may key a cache on `st_ino`.

**2. The cap fails as a clean, local, recoverable disk-full - never an OOM.**
`size=64M` tmpfs: `write(2)` of 1 MiB chunks wrote exactly 67 108 864 B then
**`ENOSPC(28)`**; a faulted `mmap` (after an `ftruncate` to 96 MiB that succeeds)
dies `SIGBUS` at 66 060 288 B in a forked child; `oom_kill` stayed **0**, the
guest stayed alive (`MemAvailable` 3.5 GiB), and after deleting the file the same
write succeeded again. Identical with that tmpfs as an **overlay's upper**
(`write(2)` into the merged view: 67 108 864 B then `ENOSPC`, `df /` = 65536/65536
100%, partial file readable, `unlink` frees it). So: `ENOSPC` for syscalls,
`SIGBUS` for faulted mappings, no guest death, and `df /` reports the cap - the
failure is legible to whatever caused it.

**3. Cap fraction: I recommend pinning `upper = 25 % of --mem`, floor 512 MiB**
(1 GiB at `--mem 4`), as a *runaway bound*, not a workload budget. What the work
shows: the census says a task writes ~0.35 kB to the root, so 1 GiB is ~6 orders
of magnitude of headroom; it is 10x the largest file this arm copied up; and it
leaves the guest's two other default-half-of-RAM tmpfs consumers (`/tmp`,
`/dev/shm`) real room, because the caps are ceilings and the observed failure is
`ENOSPC`, not memory pressure. Whatever bob picks, the spec must also say, in the
docs: `df /` in the guest reports this cap (not the image size), a write into `/`
that exceeds it fails `ENOSPC`/`SIGBUS`, and build output belongs on
`/workspace`. Open for bob: whether 25 % is the number, or whether the cap should
instead be per-task configurable (which would put it on the `--mem`-derived
surface `05` Q5 already described).

**What this does not establish** (also in the note's Limits): no pivot, so the
init ordering/`MS_MOVE`/exit-code carrier stay `tickets/01`'s; `--seccomp=off
--landlock=off` throughout; no concurrent-guest sharing; and the fixture's
100 MiB file is synthetic (the real root entries are 17 MB, so no real copy-up
approaches it).

## Resolution (2026-11-29, `proto-copyup-arm` + pi)

Four boots with the shipped composition built *inside* an ordinary guest (the
fork has no overlay step yet): the campaign's btrfs image mounted `ro` as the
lower, **one** 1 536 MiB tmpfs carrying `/upper`+`/work`, `redirect_dir` varied per
arm. Evidence and the full tables: `notes/07-copy-up-and-ram-arm.md`.

**The composition is what the design says it is.** `stat -f` on the overlay
reports `overlayfs` with 393 216 blocks x 4 096 = 1 610 612 736 B - exactly the
tmpfs's `size=`, so `df /` reports the cap; a write succeeds immediately with **no
remount step**; a write to the lower returns `EROFS`; and `btrfs filesystem df` of
the lower is **byte-identical before and after every copy-up**, which is the
read-only image's proof that a task cannot write it.

**1. Copy-up costs the file's bytes, and nothing more.** 1 MiB: 2.6 ms, `Shmem`
+976 kB. 100 MiB: 38.7 ms, `Shmem` +102 236 kB. `chmod` of the same 100 MiB file:
37.1 ms - **identical to a one-byte write**, so it is a full data copy (metacopy is
off and a btrfs->tmpfs clone is impossible). Cold, the same 100 MiB copy ranged
**219-3 159 ms**, and that spread is the *lower's* page cache, not the upper. The
practical rule for the composition contract: a root made of store symlinks and
small `/etc` files copies up in microseconds; a task that rewrites a large image
file pays its bytes once per boot.

**2. No whole-directory copy worry.** Unlinking inside a 1 002-entry lower
directory costs 0.61-0.65 ms and puts an empty directory plus one char-0/0
whiteout in the upper - the lower's other 1 001 entries are not touched. Renaming
over a lower file: 0.31-0.38 ms. Renaming a lower **directory**: `EXDEV(18)` at
the default, **works with `redirect_dir=on`** at 0.21-0.27 ms and copies no data -
which ratifies ticket `02`'s decision with a number.

**3. The cap fails cleanly, and never through the OOM killer.** With `size=64M`,
`write(2)` stopped at exactly 67 108 864 B with **`ENOSPC(28)`**, and a faulted
mmap died with **`SIGBUS`** at 66 060 288 B in the forked child that owned it - the
guest survived (`MemAvailable` 3.5 GiB), `oom_kill` stayed 0, and the space was
recoverable by unlinking. So the cap is a local, attributable failure: a task that
fills it learns what it filled. `fsync` on the upper costs 0.001 ms against
3.5-5.4 ms through the virtio-fs root.

**4. Do not key on `st_ino`.** `index=off` (the default) means a copied-up file
does not share the lower's inode, and a lower hard link is broken by copy-up; any
tool that identifies files by inode across a copy-up will be wrong.

**Recommendation on the cap (bob's call, and ticket `02` already fixed 25 %):**
25 % of `--mem`, as decided - at `--mem 4` that is 1 GiB, some 3 million times a
task-shaped workload's real root writes (`notes/02`: ~0.35 kB). The arm also
suggested a **512 MiB floor**; I have not adopted it, because `--mem` accepts any
positive GiB (`crates/cang/src/cli/mod.rs:1276-1285`) and at `--mem 1` a 512 MiB
floor would exceed the 25 % rule. Worth a decision only if sub-2 GiB launches are
a real target, and then it belongs in `02`, not here.

**Not established:** the pivot, init ordering and `MS_MOVE` (this arm composes the
overlay inside a normally booted guest, so ticket `01`'s sequence stays a source
claim); behaviour under real seccomp/Landlock (`=off` throughout); concurrent
guests sharing one image; and a single stable number for a cold 100 MiB copy.
