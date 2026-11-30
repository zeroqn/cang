# Arm A versus arm B, three fresh boots each, 2026-11-30

The series that note 20 could not stand behind: **three boots per arm, and for arm B
a fresh workspace image per boot** (`mkfs.btrfs -L CANG_WORKSPACE`, reflink copy per
replicate), because a reused workspace disk clones the previous generation into the
new `/nix` upper and makes the second and third boot measure nothing. Every copy-up
row below has `before=no`, i.e. the file really was absent from the upper.

Clock: `/proc/uptime`. Payloads: `/dev/urandom` (incompressible, so the campaign
filesystem's zstd cannot flatter a write).

| row | arm A: upper on the share | arm B: upper on the workspace disk |
|---|---|---|
| copy-up, 167.6 MB lower file | 9.15 / 9.46 / 7.63 s → **9.15** | 8.47 / 4.83 / 8.40 s → **8.40** |
| write 512 MB into `/nix/store`, fsync | 99.0 / 80.6 / 117.7 MB/s → **99.0** | 82.1 / 47.5 / 59.7 MB/s → **59.7** |
| read 167 MB from the block lower | 0.30 / 0.89 / 0.13 s → **0.30** | 3.36 / 3.08 / 0.87 s → **3.08** |
| read the same 167 MB from the upper | 0.03 / 0.05 / 0.02 s → **0.03** | 0.17 / 0.28 / 0.02 s → **0.17** |
| `nix build`, 256 MiB incompressible output | 47.54 / 43.12 / 42.46 s → **43.12** | 23.85 / 14.96 / 13.63 s → **14.96** |
| `nix-store --verify-path` on that output | 0.19 / 0.23 / 0.20 s | 0.30 / 0.47 / 0.24 s |

## What the three rows say, with the spread

- **Copy-up is a wash.** 9.15 s versus 8.40 s medians, and the spreads overlap
  (7.63-9.46 versus 4.83-8.47). Note 20's single-sample "2.8x faster on the share"
  does **not** survive replication; that was one boot of each, not a property.
- **Raw store writes favour the share**, 99.0 versus 59.7 MB/s, again with
  overlapping spreads but a consistent direction across all three pairs.
- **The build favours the workspace disk**, 43.12 versus 14.96 s, and every one of
  the nine pairs runs that way - this is the one row with a clear separation.

## The build row is still unexplained, and now it matters

A 256 MB output cannot explain 43 s versus 15 s: at the measured write speeds that
is 2.6 s versus 4.3 s of writing, and generating the bytes from `/dev/urandom` is
sub-second. The post-build hash is 0.2-0.3 s on both. So the difference lives
somewhere else in the build path, and the two candidates are shaped differently:

- the daemon's sandbox bind-mounting a store that is itself an overlay over a FUSE
  share, versus the same over a btrfs image on a block device;
- nix's own per-path bookkeeping (create, chmod, normalise) over that store.

The instrument that separates them is `strace -f -c` on the `nix-daemon` for the
duration of one build on each arm, comparing syscall counts and time by class
(openat/create/unlink versus write). That has not been run.

## Corrected claims

- Note 20 said copy-up on the share was 2.8x faster. **Withdrawn** - one sample
  each, and the replicated medians are within noise of each other.
- Note 20 said the build ratio was "unexplained, not a loss". It now **is** a
  replicated difference (3/3 pairs), so it is a real cost of the share upper that
  nothing measured here attributes.
