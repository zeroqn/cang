---
label: wayfinder:prototype
title: What do copy-up and the tmpfs cap actually cost a task?
status: open
blocked_by: [08-tmpfs-overlay-upper]
claimed_by: ""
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
