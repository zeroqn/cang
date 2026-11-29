# The full acceptance set, first green run, 2026-11-29

`arms/run13` (campaign `/home/dev/disp/rootblk-20261128T041752Z`), six arms, every
launch a real guest: **30 passed, 9 failed, 2 records** - up from 5/9 on the boot
arm alone two hours earlier.

Command, for reproducibility:

```
tools/guest-root-arms/run-arms.sh --surface env \
  --cang <cang>/bin/cang --guest-init <cang>/bin/cang-guest-init \
  --image ghcr.io/zeroqn/cang:latest --storage-conf <cfg>/containers/storage.conf \
  --out-dir <campaign>/arms/run13 --root-image <campaign>/tree.raw \
  --root-image-label CANG_PROTO_TREE --non-btrfs-dir <ext4 dir> \
  --empty-root-image <floor image> --expect-root-entries 5133 --min-walk-ratio 1.5 \
  --rendezvous-path /cang-share --mem 4
  --arms boot,compose,confined,copyup,compare,refusals
```

Note `--guest-init`: without it a launch uses the **image's** cang-guest-init
(0.26.0 in `ghcr.io/zeroqn/cang:latest`), not the one built from the tree - which
is why the first `/run` and `/etc` fixes appeared to do nothing.

## Green, and what they establish

- **`boot` 9/9**: `/` is overlayfs over the read-only btrfs image, one tmpfs at
  25% of `--mem` carries upper and work, a write to `/` lands in Shmem on no block
  device, the bootstrap paths are gone, `df /` reports the cap.
- **`compose` 8/9**: `/workspace`, `/nix` (696 store entries), `~/.cargo` and the
  cortexkit/dirge paths are bound from `/cang-share` with `bind_failures=0`;
  `/etc` is a real directory with all five files, written by the guest;
  `/run` is its own tmpfs and its statuses parse.
- **`confined` 4/4**: the whole block path runs under the **shipped** seccomp and
  Landlock defaults, and the image is still read-only at the guest.
- **`copyup` 6/6**: a write into the lower is `EROFS(30)`; copy-up costs the
  file's bytes; **the cap fails at exactly 1 072 693 248 B with `ENOSPC(28)`,
  kills nobody (`oom_delta=0`) and is recoverable**; `df /` reads the cap at 100%;
  the lower's `btrfs filesystem df` is byte-identical before and after.

## Red, and why each one is not the same kind of red

**A real finding about what the design buys (`compare-walk-ratio 0.97x`).** The
farm alone walks in ~102 ms on the share and ~106 ms on the overlay: at this size
there is nothing to win. `notes/01`'s 12.2x came from the **store** (72 897
entries), which this arm excludes. The honest conclusion: a block root buys its
metadata win only with the store behind it, which is the `/nix` lower's job - the
root's own farm is cheap either way. That strengthens `03`'s farm-only decision
and weakens "root on blk" as a standalone headline.

**Real gaps, still unimplemented (4 refusal rows).** `missing` and `corrupt` now
exit 1 but with the wrong message; `nonbtrfs` and `degenerate` still **boot**
(`leaked=2 of 4`). Nothing refuses an image by name yet: the launch consumes
whatever it is given and the init fails later. This is ticket `07`'s remaining
work - the refusals are part of the implementation, not the harness.

**Parameter and tool issues (4 rows).** `compose-root-walk` wants 4580 while this
image's farm has **5133** entries (the expectation was the ticket-03 farm's count;
`--expect-root-entries 5133` passes it). `compare-shapes-differ` reports `blk=?`
because the probe classifies a shape by a field the newer composition no longer
sets. `compare-no-per-task-image-copy` flags `cang-containers.raw` - the
containers-store disk, not an image copy - so its pattern is too broad. All three
are the tool's, not the design's.

## What this run cost

Nine launches, ~80 s wall, all in one campaign dir. No harness failure: every
console was captured, every row scored, both `RECORD` rows emitted.
