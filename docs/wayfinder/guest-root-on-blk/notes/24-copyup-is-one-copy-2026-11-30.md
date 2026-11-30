# "Double copy" was wrong: one copy, and a clone is available on one filesystem, 2026-11-30

I described arm B as paying "overlayfs's data copy **plus** btrfs's own COW". That
framing is wrong and this note corrects it, with the accounting that proves what
actually happens.

## What a copy-up really is

Overlayfs materialises a lower file in the upper once: it creates the upper file and
copies the bytes into it. Nothing about the destination filesystem makes that a
*second* copy of the payload - btrfs taking COW on the extents it just wrote is how
those bytes get stored, not a duplicate of them. The same is true on arm A, where the
destination write crosses FUSE to the host's filesystem.

So there is **one copy** in both arms, and the difference is only where that one copy
lands and how fast that place accepts it.

## What the accounting shows

100 MB file, lower on the workspace btrfs, two uppers, one boot:

| upper | copy-up | `btrfs filesystem du -s` of the upper | upper `st_blocks` |
|---|---|---|---|
| **same filesystem** (a sibling directory on the workspace btrfs) | **0.06 s** | Total 100.00 MiB, **Exclusive 0.00 B**, Set shared **100.00 MiB** | 204800 |
| **cross filesystem** (the rendezvous share) | **1.91 s** | 102400 KiB (real bytes) | 204800 - |

`Exclusive 0.00 B` with `Set shared 100.00 MiB` is the proof, not an inference: the
upper file holds **no extents of its own** and points at the lower's. That is a
reflink clone - overlayfs reaches `copy_file_range`, btrfs turns it into an extent
clone, and no payload bytes move. 0.06 s versus 1.91 s is **32x** for the same file
in the same boot.

## Which case each arm is actually in

- **Arm A** (upper on the share): cross-filesystem, unavoidable - the upper is a host
  directory behind FUSE and the lower is a block image. Real copy.
- **Arm B as it ships**: also cross-filesystem, which is the part my earlier
  phrasing obscured. The lower is the content-keyed block image on `/dev/vdd`; the
  upper is a directory inside the workspace image on `/dev/vdc`. Two devices, so no
  clone. That is why the replicated copy-up medians came out equal (9.15 s versus
  8.40 s for 167.6 MB, note 22) - both arms pay a real copy today.
- **Arm B with the store on the workspace disk** would be same-filesystem, and there
  the copy would be a clone. That is a placement decision, not a mount option.

## The ways to actually avoid the copy, and their prices

1. **Put the lower and upper on one btrfs** - the clone above, 32x cheaper, and the
   only lever that removes the copy rather than rescheduling it. Price: the image's
   store has to exist on the workspace disk (a per-workspace store tree instead of one
   content-keyed lower shared by every image of the same content), plus the seeding.
2. **Make `/nix` effectively read-only in practice** - builds create *new* store
   paths and copy up no file at all, which the build measurements already show. Zero
   cost, and it is what already happens for ordinary builds.
3. **A tmpfs upper for `/nix`** - the copy lands in RAM: same bytes, no disk write,
   volatile, and it competes with the workload's memory. It moves the cost, it does
   not delete it.
4. **No overlay at all** - serve the store read-only and build into a store on the
   workspace (`--store`). Removes copy-up by construction; the price is leaving the
   standard store layout, where a build's output is a normal `/nix/store` path.

Option 1 is the only one that changes the copy-up number itself, and it is the same
lever note 21 identified from the timing alone. Nothing here makes metacopy
interesting (note 23): it defers the copy of an operation nobody performs, while
these act on the copy a task does perform.
