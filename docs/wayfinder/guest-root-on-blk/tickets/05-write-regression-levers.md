---
label: wayfinder:grilling
title: Is the measured write regression acceptable, or which lever fixes it?
status: closed
blocked_by: []
claimed_by: "bob + pi (2026-11-29)"
---

## Question

The arm measured fsync'd writes **1.7-1.8x slower** on the block root than through
virtio-fs (`notes/01-root-on-blk-arm-2026-11-28.md`): 200 x 4 KiB create+fsync+
unlink took 2 032 ms on blk against 1 147 ms on the share, and 40 x 64 KiB
write+fsync+read+unlink 415 ms against 248 ms.

Decide whether a root-on-blk launch accepts that, and if not, which lever pays
for it.

## Resolution (2026-11-29, bob + pi)

**Designed away, not fixed.** The block root is a **read-only image shared by
every guest** (bob's Q3 answer: "rootfs images is readonly in root blk"), and each
guest composes it as overlayfs with a **tmpfs upper** (Q2). Nothing a task writes
ever reaches the image, so the guest's btrfs journal - the thing the 1.7-1.8x
actually paid for - is not in the shipped path at all.

The decisions this ticket settles:

1. **The bar is a census, not a synthetic loop** (Q1 = b): the write cost is
   judged against what a task really writes on the root's own tree. The root's
   disposable tree is mostly store symlinks; the real write volume lives on the
   grafts (`/workspace`, `/nix`'s upper, `~/.cargo`, `/tmp`), and the census
   (`_facts-part1.md`, campaign dir) is the evidence for that claim.
2. **One fs policy for the image; none for the upper** (Q2, Q4): the image is
   read-only, so `nodatacow`, compression and `commit=` have nothing to tune on
   the write path; `noatime` is unconditional (it is free and every arm should
   have it). The confound fix (mount the arm's image with the host's
   `compress=zstd:1,ssd,discard=async`) is history now - it is the rejected
   design being measured fairly.
3. **The image itself promises nothing about unclean death** (Q3), because it is
   never written; what it does need is a crash-safe *build* (write a temporary
   image, `rename` it into place, as `persistent_disks/nix_lower.rs` already does
   for the `/nix` lower). The upper is RAM: an unclean kill loses exactly what a
   task had written, which is today's behaviour too (a per-task btrfs snapshot,
   deleted at exit - `runtime/session/rootfs/image_source/mod.rs:263`,
   `runtime/session/mod.rs:521`).
4. **Upper storage: tmpfs with a `--mem`-derived size cap** (Q5 = b), so a
   runaway write is a clean `ENOSPC` naming the cap instead of a guest kill; the
   exact fraction is ticket `02-composition-contract`'s to pin.
5. **The overlay is mounted by libkrun's init** (Q6 = a), extending the pivot it
   already performs (`deps/libkrun/init/init-binary/src/fs.rs:152`): image ro at
   `/lower`, tmpfs at `/upper` + `/work`, compose, `MS_MOVE` to `/`, then
   re-mount `/proc`/`/sys`/`/dev`.

**What the numbers mean now.** They are the *rejected design's* price (a writable
btrfs root inside the guest), kept in `notes/01` behind a correction banner so
nobody re-proposes it blind. Two facts underneath them, established the same day:

- `fsync` is real on both arms, so this was never a flush-no-op artefact:
  `FUSE_FSYNC` reaches `libc::fsync`/`fdatasync` on the passthrough fd
  (`deps/libkrun/src/devices/src/virtio/fs/linux/passthrough.rs:2149-2168`,
  `fsync_flags` bit 0 = datasync, `server.rs:851`), and cang's `no-flush:on`
  removes only `FUSE_FLUSH` (`passthrough.rs:2122-2124`), never `FUSE_FSYNC`. On
  blk, `VIRTIO_BLK_T_FLUSH` -> `diskfile.flush()` + `sync()`
  (`devices/src/virtio/block/worker.rs:770-778`).
- The gap is the extra filesystem layer the guest would own: guest btrfs COW +
  journal + csum inside the raw image, then the host's btrfs on the image file
  (which is what the arm's `mkfs.btrfs --rootdir` defaults left untuned).

**A second campaign (`notes/02-write-census-and-like-for-like.md`) put the facts
under that judgement:** the gap survives a like-for-like mount policy (2.09x
becomes 2.10x), `nodatacow` does not move it either, and - the decisive row - the
same 200 creates *without* an fsync are **24x faster** on blk (6.5 ms against
156 ms), so the entire regression is the fsync/commit path, where the blk arm
`sync_all()`s the whole 256 MiB image file. The census is equally blunt: a
task-shaped workload wrote **~0.35 kB** to the root's own tree (11 paths) against
9.1 MB to `/workspace`. So the bar in (1) is met by a wide margin, and it also
says the rejected design's write cost would rarely have been paid - the case for
the redraw rests on the design being simpler, not on the synthetic loop.

**Residual cost, moved to its own tickets.** Overlay **copy-up** (a first write
to any lower file copies it whole into the upper) and tmpfs **RAM pressure** are
what a task now pays; they are measured by
`09-copy-up-and-ram-arm`, and tmpfs's viability as an overlay upperdir is
`08-tmpfs-overlay-upper`.

**Invalidated / redrawn by this answer:** `03-image-build-and-reuse` (no per-task
image), `02-composition-contract` (the whole writable surface now belongs to the
upper), `04-host-postmortem-and-preserve-debug` (see the `/run` finding below),
and the map's Destination.

**A finding this grill produced for ticket 04:** `/run` is *not* a tmpfs in the
guest today - libkrun's init mounts `/dev`, `/proc`, `/sys`, `/sys/fs/cgroup`,
`/dev/pts`, `/dev/shm` only (`init-binary/src/fs.rs:24-70`), and guest-init
creates `/run/cang` on the root (`crates/cang-guest-init/src/guest_init/components/env.rs:9`).
So `scx.status`, `nix-prep.status`, `podman-prep.status`, `fd-pressure.status`
and `responsive.status` currently land on the task's root snapshot, which is a
*host directory* the host can read after a dead guest. On a tmpfs upper they land
in RAM and vanish with the VM.
