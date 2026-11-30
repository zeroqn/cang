# The write "bimodality" is growth vs reuse, not a mount option, 2026-11-30

One boot, one image, five sub-arms, the same 512 MB `/dev/urandom` + `conv=fsync`
write. This is the experiment that names the slow mode instead of guessing at it.

| arm | what differs | samples (MB/s) |
|---|---|---|
| **A** | a new file each time, **never unlinked** | 32.0, 49.2, 67.3, 50.4, 48.9, 46.5 |
| **B** | write, then **unlink** (every earlier arm's pattern) | 68.0, 135.8, 306.6, 279.8, 330.3, 139.1 |
| **C** | `nodiscard` + unlink | 324.1, 284.4, 146.7, 282.9 |
| **D** | `commit=5` + unlink | 160.0, 266.7, 162.5, 294.3 |
| **E** | `autodefrag` + unlink | 164.6, 140.3, 200.8, 259.9 |

## What this says

**The difference is whether the write reuses freed extents or grows the filesystem.**
Arm A never frees anything, so every write allocates new extent and new data block
groups - and it is uniformly slow, 32-67 MB/s with no fast sample at all. In arm B the
previous 512 MB has just been freed, so the next write lands in existing allocated
space - 279-330 MB/s once it settles.

`btrfs filesystem df` tracks it: `Data single, total` 3.01 GiB before, **7.01 GiB**
after the growth arm, `Metadata` used 4.78 MiB. Chunk allocation and the metadata that
comes with it is the slow path; reusing already-allocated space is the fast one.

**Every mount option tested is inert**: `nodiscard` (C), `commit=5` (D) and
`autodefrag` (E) all land in the 140-330 MB/s band that arm B already occupies, i.e.
none of them touches the growth path.

This also explains the contradictory numbers collected earlier in this effort (notes
22, 25, 26, 28): each arm's writes were preceded by a delete or not, and the image's
free space differed, so the samples tracked allocation state rather than the transport.
Note 26's "bimodal" is really "growing versus reusing".

## What it means for a task

A build that writes **new** store output grows the filesystem and runs at 32-67 MB/s -
slower than the rendezvous share's steady 82-98 MB/s. A rebuild that replaces files
reuses freed extents and runs at 280-370 MB/s - four times the share. So the same
workspace write path is worse or better than the share depending on a property of the
workload, not of cang.

## Levers that would touch the growth path, and why they are not obviously worth it

1. **Prime the image**: write a large file at creation and delete it, so later writes
   find pre-allocated chunks. The priming itself pays the slow path once, so for a task
   that writes less than the primed size it is a straight loss; for one that writes much
   more it could win. Unmeasured, and the arithmetic does not obviously favour it.
2. **A different filesystem for the workspace** (ext4/xfs allocate per-file extents
   without btrfs's 1 GiB chunk machinery). This is not a mount option but a change of
   what the workspace image is - and the guest's `/nix` upper lives inside that
   filesystem and is seeded with btrfs subvolume snapshots, so it would have to move
   somewhere else first.
3. **Nothing in cang's transport.** The page cache was ruled out by direct I/O (note
   28); the mount options are ruled out here; what remains is the guest filesystem's
   own allocation policy.

## Verdict

No mount option improves the workspace write path, and the reason is now known: the
slow mode is filesystem growth, which is what writing new data *is*. The honest
statement for a user is the one in "What it means for a task" - and the one thing worth
doing is documenting it, not tuning it.
