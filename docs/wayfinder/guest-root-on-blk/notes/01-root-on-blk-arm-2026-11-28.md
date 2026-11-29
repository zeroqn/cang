# The root-on-blk arm, 2026-11-28

Raw evidence for the effort's starting price. The arm is `tools/root-on-blk/`
(branch `proto/root-blk`, commit `861a654f`); the consoles, per-boot rc files and
the images live in the campaign directory
`/home/dev/disp/rootblk-20261128T041752Z` (NOTES.md there is this file).

> **Correction (2026-11-29).** This measured a **writable btrfs root inside the
> guest** - the design the effort then rejected (`tickets/05-write-regression-levers`).
> The shipped shape is a **read-only image shared by every guest** with a tmpfs
> upper, which has no guest journal on the write path at all, so the 12.2x/6.5x
> read wins below still describe the transport, while the **1.7-1.8x write
> regression is the rejected design's price** and not a cost of the new one. Read
> the write rows as "what a guest-owned btrfs costs", never as "what root-on-blk
> costs". The residual costs are overlay copy-up and tmpfs RAM
> (`tickets/09-copy-up-and-ram-arm`).

Question this exists to answer: if cang's guest root were a btrfs image on
virtio-blk instead of one virtio-fs share, what changes for the bytes a root
tree actually serves?

## What was measured

One guest, two views of the *same* root tree:

- `root` — the launched root filesystem (`/dev/root`, virtiofs), i.e. today's
  shape. The image's root entries are a 4 792-symlink farm into `/nix/store`
  plus ~17 MB of non-store bytes.
- `blk` — a btrfs image (`tree.raw`, label `CANG_PROTO_TREE`, 256 MiB) holding
  an identical copy of those entries, attached on virtio-blk (`/dev/vdb`) and
  mounted read-write at `/mnt/cang-proto` in the same guest.

Entry counts agree (`5 133` vs `5 124`; the 9 extra in `root` are guest-created
entries under `/var`), the symlink count is identical (4 792), and both mounts
report 4096-byte blocks. The arms alternate inside each repetition so a warming
cache hits both alike; "cold" is repetition 0, "warm" is the median of 1-2.

Two boot shapes, because `/nix` is served differently in each:

- `*-blkstore` — `--workspace-disk`, so `/nix` is the guest-composed overlay
  over the read-only btrfs lower on virtio-blk (the shipped fast store path).
- `*-vfstore` — no workspace disk, so `/nix` is the host-composed overlay on
  virtio-fs (the shipped default store path).

Excluded `home`, `root`, `tmp` from the farm walk: in the guest they hold the
launch's bind mounts (measuring them would measure other shares, not the root).

## Numbers (ms, median with min-max over 6 boots unless noted)

| workload | arm | cold | ratio | warm | ratio |
|---|---|---|---|---|---|
| walk + lstat + readlink of the farm (5 133 entries) | virtiofs (root) | 3 907 (2 687-5 111) | **12.2x slower** | 374 (317-509) | 8.3x |
| same | btrfs on blk | 320 (239-383) | | 45 (25-206) | |
| 200 PATH-name `stat`s under `bin/` | virtiofs | 18.4 (7-32) | 6.5x slower | 1.2 | 1.2x |
| same | blk | 2.8 (1-9) | | 1.0 | |
| 60 spawns of `bin/sh` | virtiofs | 395 (266-642) | 1.4x | 249 | 1.0x |
| same | blk | 288 (221-368) | | 261 | |
| 200 x 4 KiB create + fsync + unlink | virtiofs | 1 147 (1 054-1 226) | **0.56x (blk 1.8x slower)** | 1 089 | 0.53x |
| same | blk | 2 032 (2 024-2 038) | | 2 062 | |
| 40 x 64 KiB write + fsync + read + unlink | virtiofs | 248 (247-535) | 0.60x (blk 1.7x slower) | 249 | 0.58x |
| same | blk | 415 (403-562) | | 432 | |

Per-entry cost of the cold farm walk: **761 us/entry** on virtio-fs against
**62 us/entry** on blk (warm: 73 vs 9 us).

The store, measured separately in the same boots (72 897 entries, 3 boots each
shape): cold metadata walk **4 793-5 014 ms on blk vs 7 755-8 735 ms on
virtiofs** (~1.7x). Store *reads* are not comparable here: 20 files
(295 MB) took 2.9-4.0 s on virtiofs and 8.1-10.9 s cold on blk, but the blk image
is a separate page cache from the store files it reflinks, so the two arms had
different host cache states. Prior campaigns (wayfinder nix-lower notes) settled
the store's own cold-read gap with dedicated arms; this run does not re-settle it.

## Reading it

- **A root tree is a metadata workload, and virtio-fs pays a round trip per
  entry.** Every cang task boots a fresh guest, so the cold column is what a task
  actually sees: 761 us of guest-visible latency per root entry on virtio-fs
  against 62 us on blk.
- **Writes go the other way.** Root-on-blk writes are 1.7-1.8x *slower*: they
  run through the guest's own btrfs (COW + journal + barrier per fsync) instead
  of the host's btrfs snapshot behind virtio-fs. A root that writes a lot
  (`/var`, package installs, logs) pays that.
- **Exec is a wash** (1.0-1.4x, within noise): process creation plus the store's
  dynamic linking dominate, and the store is the same in both arms here.
- The farm is only 17 MB / 4.8 k entries, so this is not a big win in absolute
  time: ~3.6 s per cold full walk of the root's own tree, saved on blk. The
  store is where the volume is, and it already has a block path (`/nix` lower).

## What this does NOT measure

- A real pivot boot (`root=/dev/vda`, guest-init as PID 1). The farm image was
  mounted *inside* a normally-booted guest, so boot itself, `/etc` delivery and
  the guest-init contract are untested.
- `--seccomp=off --landlock=off` (both arms, so identical, but not the shipped
  confinement). The extra disk is a prototype seam (`CANG_PROTO_EXTRA_DISK`
  read in `runtime/session/mod.rs`), not a CLI surface.
- Host cache differences between boots: the farm walk cold median varies 2 687-
  5 111 ms across boots for that reason; the A/B *inside* one boot is the
  trustworthy comparison, and it was consistent in all 6.

## Artifacts

- campaign: `/home/dev/disp/rootblk-20261128T041752Z` (tree.raw, ws.raw, farm/,
  `logs/cang-<label>.console`, `logs/<label>.rc`, per-boot driver logs)
- tool and probe: `tools/root-on-blk/` in the `proto/root-blk` worktree
  (`prepare-images.sh`, `run-boot.sh`, `probe.py`)
- binary under test: patched cang 0.26.3 from that worktree
  (`/nix/store/vi1pdskr...-cang-0.26.3`), image `localhost/cang:latest`
  (0.26.1 release campaign image) in the release campaign's btrfs graphroot
