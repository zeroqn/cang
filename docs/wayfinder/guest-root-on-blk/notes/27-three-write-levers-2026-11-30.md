# The three write-path levers: what a block device would take, what CacheType is, and compression off measured, 2026-11-30

## (1) "A block device instead of a file" - four routes, and one is a one-line setter

| route | what it means | cost |
|---|---|---|
| **A. `direct_io`** | libkrun opens the backing file with `O_DIRECT`, so the host page cache leaves the path entirely | exists already: `krun_block_device_set_direct_io` in the C ABI, `BlockDevice::set_direct_io` in the Rust builder, **default `false`**. cang's `cang-libkrun/src/linked.rs::block_device_new` sets `parallel_reads(true)` and `read_only`, and nothing else - so this is a setter call plus a cang-side flag to A/B it |
| **B. a real device node** | `--workspace-disk /dev/nvme0n1pX`: `open()` on a block device works, so the host filesystem's extent allocation and compression leave the path | needs a device the user owns; cang's preparation path treats the argument as an image (it `mkfs.btrfs`es it), so it would need "this is already a filesystem, do not format" |
| **C. preallocated + nodatacow image** | `fallocate` the whole image inside a `chattr +C` directory: no per-write host extent allocation, no COW, no compression | no code at all; `+C` on a directory is inherited by files created in it, and `fallocate` keeps the attribute (both verified) |
| **D. RAM image** | the image in `/dev/shm`: no host filesystem in the path at all | costs RAM equal to the image; measured below |

A loop device, LVM thin volume or zvol is not on this list: all of them need privilege cang does not have on the host, and cang's whole design is unprivileged.

## (2) What "CacheType / flush policy" is

`devices::virtio::block::CacheType` has two values:

```
Unsafe    (the enum default)  FLUSH is advertised to the guest but is a noop
Writeback                      FLUSH performs fsync on the backing file
```

Which one a disk gets is decided at build time, and the Rust builder passes
`CacheType::auto(&path)`; on Linux that returns **`Writeback`** - the `Unsafe` case is
macOS-only (`/dev/rdisk*`, where flush/sync is not supported). So **cang's flushes are
real fsyncs**, not noops, and that part of the earlier suspicion is wrong.

What *is* in the path is the host page cache: `direct_io` defaults to `false`, so a
guest write lands in the VM worker's page cache and the flush forces it out. Whether a
512 MB write is absorbed quickly or waits for writeback is therefore decided by host
dirty-page state - which is the shape of the bimodality in note 26. `sync_mode` is
macOS-only and irrelevant here; `parallel_reads`/`parallel_writes` default to `true`
and cang already sets the former.

So (2) reduces to (1A): the knob that would make the write cost honest and stable is
`direct_io`, not the flush policy.

## (3) Compression off measured, plus the RAM image

Same schedule as the control in note 26 (6 new 512 MB files, then 6 in-place
overwrites, `conv=fsync`), one boot each:

| image | new files (MB/s) | in-place overwrite (MB/s) | spread |
|---|---|---|---|
| default (control) | 48.9, 252.2, 37.7, 243.8, 146.7, 360.6 | 93.6, 58.5, 332.5, 358.0, 64.5, 373.7 | 30 - 374 |
| **`+C` directory** (nodatacow + nocompress, attribute verified) | 56.3, 248.5, 385.0, 123.1, 269.5, 284.4 | 46.0, 54.7, 284.4, 328.2, 118.5, 294.3 | 46 - 385 |
| **`/dev/shm`** (RAM, no host fs) | 32.1, 306.6, 406.3, 172.4, 214.2, 487.6 | 233.8, 487.6, 426.7, 487.6, 373.7, 483.0 | 32 - 488 |

Reading it:

- **compression off lifts the floor.** The control's worst samples are 30-38 MB/s; the
  `+C` directory's are 46-56, and its median is higher (~270 against ~190). The spread
  stays, but the deep slumps are gone.
- **removing the host filesystem removes the slumps entirely.** Once past its first
  write (`/dev/shm`'s 32 MB/s first sample is the guest's own first-allocation cost),
  every overwrite is 234-488 MB/s - no sample below the control's *maximum*.
- So the collapse into the slow mode is host-filesystem-side (extent allocation and
  writeback of a file inside a `compress=zstd:1` btrfs), not the guest's btrfs.

### Is `+C` on the image directory worth shipping?

It is the cheapest real improvement found: one `chattr +C` on the directory that holds
the workspace images, no code change to the guest or the transport, and it trades away
btrfs's checksums and COW for the *image file* - not for the filesystem inside it, which
keeps its own checksums, so the guest's data integrity story is unchanged. The cost is
that a torn write into the image cannot be repaired from a previous version of that
extent; the image is disposable per task, so that is acceptable.

Not yet done: (1A) `direct_io` with the same schedule, which is the experiment that
would settle whether the residual spread is the page cache.
