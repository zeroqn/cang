# The write census and the like-for-like re-measure, 2026-11-29

Second campaign on the same arm, run to answer three questions the first campaign
left open (`notes/01-root-on-blk-arm-2026-11-28.md`): was the 1.7-1.8x write
regression an artefact of comparing mismatched filesystem policies, what does a
task actually write on the root's own tree, and where in the write path does the
time go? Full log with every citation:
`/home/dev/disp/rootblk-20261128T041752Z/GRILL-facts.md` (412 lines); consoles
`logs/grill-*.console` in the same campaign dir.

## 1. The confound does not survive

Same boot, same image, three mount policies for the blk arm, arms alternating
inside each of three repetitions (ms, median of 3):

| workload | virtio-fs root | blk default | blk host policy | blk `nodatacow` |
|---|---|---|---|---|
| 200 x 4 KiB create+fsync+unlink | **969.9** | 2 027.3 (2.09x) | 2 035.1 (2.10x) | 2 022.7 (2.09x) |
| 40 x 64 KiB write+fsync+read+unlink | **248.0** | 403.1 (1.63x) | 405.2 (1.64x) | 403.9 (1.63x) |

`host policy` is the host's own string for the state root
(`compress=zstd:1,ssd,discard=async,space_cache=v2,user_subvol_rm_allowed`), and
compression was genuinely in force (128 MiB of zeros moved btrfs `Data used` by
0 B under `compress=zstd:1` and 4 MiB under `compress-force`; `st_blocks` and
`btrfs filesystem du` are blind to it). A second boot replicated both ratios
(2.00x / 1.63x). **The gap is not a policy artefact.**

## 2. All of it is the fsync path

| workload | virtio-fs root | blk default |
|---|---|---|
| the same 200 creates, **no fsync** | 156.4 ms (0.78 ms/op) | **6.5 ms (0.033 ms/op)** |
| 40 x rewrite an existing 4 KiB + fsync | 375.7 ms | 804.3 ms |

Without an fsync the block arm is **~24x faster**; with one, each fsync costs
~10 ms on blk against ~4 ms on the share, and that is the whole regression. The
blk arm's fsync is a guest btrfs commit+barrier, then `VIRTIO_BLK_T_FLUSH`
(`deps/libkrun/src/devices/src/virtio/block/worker.rs:770-778`) which
`sync_all()`s the **entire 256 MiB image file**; the share's fsync is
`libc::fsync` of one 4 KiB host file
(`src/devices/src/virtio/fs/linux/passthrough.rs:2149-2168`). Whether btrfs's
fsync cost scales with image size is **not measured** - a smaller image was not
tried, and that is the one number that would tell a writable-image design what it
would pay as the guest's disk grows.

## 3. What a task actually writes on the root

Census boot (`logs/grill-census2.console`, `/nix` on virtio-fs): a task-shaped
workload (`nix-instantiate --version`, python imports + `py_compile`,
`cargo --version`, `rustc --version`, `touch`/`mkdir` under `/var`, `/etc`, `/tmp`,
and a `cargo init` + `cargo build` in `/workspace`).

| mount | new paths | new bytes |
|---|---|---|
| the root's own tree | 11 (`/etc/cang-grill-x`, `/etc/cang-grill-y`, `/var/cache/grill/**`, `/var/tmp/a`) | **289 B** of files + 64 B of directory growth, and `statvfs` free-space delta **0** |
| `/workspace` | 40 | **9 095 554 B** |
| `/nix/var` | 2 | 39 B (plus the daemon's `-wal`/`-shm` checkpointed away) |
| `/tmp` (tmpfs) | 1 | 2 B |

The root's own tree takes **~0.35 kB** per task; a build takes megabytes, and it
takes them on `/workspace`. Toolchain version probes wrote nothing measurable
anywhere.

Two facts the census needed and that surprise:
- **`/` and `/home`/`/root` share `st_dev`** in the guest (25), because the
  `$HOME` binds are grafts inside the same virtio-fs connection, so `find -xdev`
  cannot separate them from the root tree - the census used an explicit top-level
  exclusion list instead.
- `/var/log` does not exist in the guest root at all (the write failed `ENOENT`),
  and `/var/tmp` did not exist until the workload made it.

## 4. What this settles, and what it does not

Settled for the grilling session (`tickets/05-write-regression-levers`, closed
2026-11-29): the regression is real for a **guest-owned writable btrfs**, it is
entirely the fsync/commit path, no mount policy removes it, and a task writes
almost nothing to the root - so the design question is not "which lever" but
"does the root need to be writable at all". Bob's answer: it does not (read-only
shared image + tmpfs upper).

Not established: anything about a real pivot boot; how the blk fsync cost scales
with image size; whether the gap separates "two journals" from "virtio-blk flush
latency"; guest kernel internals (the pinned kernel's sources are not vendored in
this tree - `deps/libkrunfw` carries configs and patches, not `fs/*.c`).
