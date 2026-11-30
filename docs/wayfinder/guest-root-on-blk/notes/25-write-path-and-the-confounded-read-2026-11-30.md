# Why arm B writes slower, and why its "slower reads" were never a read difference, 2026-11-30

One guest, both paths, so nothing here compares across boots. Arm B (workspace disk),
`/nix` lower `/run/cang/nix-lower` on `/dev/vdd`, upper on `ws.raw` (`/dev/vdc`).

## The write difference is real and inside one boot

512 MB of `/dev/urandom` with `conv=fsync`, same guest, same source:

| destination | time | throughput |
|---|---|---|
| the workspace-disk upper (`/nix/store`, guest btrfs on `/dev/vdc`) | 17.56 s, then 9.92 s on a second sample | **29.2, 51.6 MB/s** |
| the rendezvous share (`/cang-share`, FUSE to the host) | 6.27 s | **81.7 MB/s** |

`/proc/diskstats` says where the time went. For the two 512 MB writes into the
workspace image (`/dev/vdc`):

- **1.03 GiB written** (sectors 104 -> 2 112 592) for 1.0 GiB of payload - the
  payload, at guest level, plus its metadata;
- **592 MiB read** from `/dev/vdc` (sectors 6 064 -> 1 217 232) while writing nothing
  but new files - btrfs read-modify-writing its own metadata on a file-backed
  device;
- **18.4 s of device write time** (`ms writing` 104 -> 18 431).

So the workspace upper's write cost is the *second* filesystem: the guest btrfs
allocates extents, checksums every block, commits a journal and issues
`discard=async` trims into an image that the host then stores with its own COW. The
share path is one filesystem's work (the host's), reached through FUSE. That is the
"two layers" cost - not two copies of the payload (note 24), but two filesystems'
metadata and commit work for the same bytes.

## The read row was a page-cache artefact, and note 22's is withdrawn

The same 167.6 MB lower file, read four times in this boot with a guest
`drop_caches` before each:

| when | time | implied throughput |
|---|---|---|
| first read, cold | 2.63 s | 64 MB/s |
| immediately again (warm) | 1.91 s | 88 MB/s |
| after a 512 MB write into the upper | 1.10 s | 152 MB/s |
| after a 512 MB write through the share | 0.68 s | 246 MB/s |

The reads got *faster* as the boot went on, and `/dev/vdd` served only **205 MiB** of
the ~668 MB read (sectors 444 976 -> 864 520): the rest came from the host's page
cache. The guest cannot drop that cache - `drop_caches` inside the guest only drops
the guest's - and every one of these images lives on the host filesystem.

That is the whole explanation for arm A's 0.30 s against arm B's 3.08 s in note 22:
arm A's lower image was resident on the host, arm B's was not. **Note 22's read row is
withdrawn** as a comparison between arms; what it actually measures is host cache
state at the moment each boot happened to run.

## What a clean read comparison needs

Either the host drops its caches between boots (`echo 3 > /proc/sys/vm/drop_caches`
on the host, outside the guest), or each measurement is preceded by reading a file
large enough to evict the image from the host cache, or the row is reported as
"whatever the host cache held" and not compared across arms.

## Levers, and the one that looked promising but is not

- `chattr +C` (nodatacow) on the upper subvolume: measured earlier at 60.0 vs
  57.9 MB/s for the same 256 MB + fsync test - **no win**, so btrfs COW is not the
  cost; the metadata/commit work is.
- Turning off `discard=async` for the workspace image would remove the trims, not
  measured here.
- Making the workspace a block device instead of a file on the host's btrfs removes
  the host's file-level COW for the image, not measured here.
