# Every filesystem lever on the workspace write path, and the real finding: it is bimodal, not slow, 2026-11-30

The open question was "what improves the workspace-disk write". Four levers, each
measured in a live guest, none of them moves it - and the measurements explain why.

## The measurement that changes the question

512 MB of `/dev/urandom` with `conv=fsync` into `/nix/store` on the workspace image,
same guest, same size, repeated:

| boot | samples (MB/s) | spread |
|---|---|---|
| default image, new files | 48.9, 252.2, 37.7, 243.8, 146.7, 360.6 | 37.7 - 360.6 |
| default image, in-place overwrite | 93.6, 58.5, 332.5, 358.0, 64.5, 373.7 | 58.5 - 373.7 |
| nodatacow image (attribute verified), new files | 35.1, 326.1, 51.3, 115.3, 229.6, 289.3 | 35.1 - 326.1 |
| ... in-place overwrite | 58.4, 202.4, 345.9, 72.6, 322.0, 74.5 | 58.4 - 345.9 |
| the share, same guest | 81.7, 85.3, 98.3 | 81.7 - 98.3 |

The identical operation ranges **35 to 374 MB/s**. The share is steady at 82-98. So
"the workspace write path is 1.7-3x slower" (notes 22 and 25) was a sample of the
slow mode: its median is comparable to the share, and its **fast mode is four times
the share's**. What is wrong with the workspace upper is not its mean, it is that a
512 MB fsync write can take 1.4 s or 14.6 s with no way to predict which.

## The four levers, and what each measured

| lever | how | result |
|---|---|---|
| metadata profile `-m single` instead of DUP | `mkfs.btrfs -m single` image | 40.9 / 49.9 MB/s - inside the baseline spread; the 592 MiB of metadata reads note 25 recorded are not DUP writes |
| nodatacow on the guest's upper directory | `chattr +C` the upper subtree | measured earlier: 60.0 vs 57.9 MB/s - nothing |
| `discard=async` off | `mount -o remount,nodiscard /workspace` in the guest | 53.6 / 56.9 / 86.6 / 360.6 - alternating inside one boot gave no consistent direction |
| nodatacow **on the image file** (host side, which also disables compression) | see the recipe below | 35.1 - 326.1 MB/s, indistinguishable from the default image |

### The recipe, because `chattr +C` lies

On this host's btrfs, `chattr +C` on a file that already has extents **returns 0 and
silently does nothing** - verified: a 1 MiB file and a sparse 1 GiB file both print
no `C` afterwards. The attribute only sticks on an empty file:

```
: > ws.raw && chattr +C ws.raw && truncate -s 8G ws.raw && mkfs.btrfs -f ws.raw
```

and it survives both the truncate and the mkfs (`lsattr` shows `C` after each step).
That is how the nodatacow arm above was built - so the "no win" is a real result, not
a mis-set attribute.

## Why the variance is probably not a filesystem option at all

The guest's own accounting says the writes leave the guest: `Dirty` is 0 after each
one and `Writeback` is in the hundreds of kB, while `Cached` grows by ~500 MB and is
then reclaimed. So the guest is submitting the extents; what varies is how fast the
*host* accepts 512 MB into a file that it must allocate inside a btrfs image on a
`compress=zstd:1` filesystem, behind a virtio-blk device whose flush may be a noop
(`CacheType::Unsafe` is libkrun's default). A write that lands while the host still
has dirty room is absorbed; one that lands during writeback waits.

That makes the remaining levers **structural, not mount options**:

1. **A block device instead of a file** (loop/LVM/logical volume for the workspace):
   removes the host filesystem's extent allocation and compression from the path.
2. **libkrun's block cache/flush policy** (`CacheType`): if the guest's flush is
   currently a noop, the "fsync" cost is being paid later and at an unpredictable
   moment; making it explicit would move the cost, not remove it, but it would make
   the number mean something.
3. **`compress=` off for the directory holding the images** (host side, no image
   change): zstd is attempted on every extent, including incompressible payloads.

None of these is a mount option, and none is verified.

## What to say to a user until then

A build-heavy task writes into the upper, so its write cost is *unpredictable* rather
than uniformly slow: the same 512 MB write has been measured at 1.4 s and at 14.6 s
in one guest. The share is slower at best but steady. If predictability matters more
than peak, the share is the better `--nix` upper; if peak matters, the image wins four
times over but sometimes loses tenfold.
