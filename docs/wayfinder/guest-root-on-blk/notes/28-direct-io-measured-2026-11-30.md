# Route A measured: `direct_io` engages, and does not fix the bimodality, 2026-11-30

## What was built

`CANG_BLOCK_DIRECT_IO=1` opens the **writable** disk with `O_DIRECT`:

- `cang-libkrun`: a new `block_device_set_direct_io(handle, bool)` on the `LibkrunApi`
  trait, implemented in `linked.rs` over `BlockDevice::set_direct_io`.
- `cang`: `disk_direct_io(disk_id, read_only, enabled)` - the workspace disk only,
  never a read-only one, since the root image and the `/nix` lower are read-heavy and
  served by pooled parallel reads that direct I/O would bypass the page cache for - and
  the call made between `block_device_new` and `add_device`, so the device is
  configured before it is attached. Unit-tested for all five cases
  (`direct_io_applies_to_the_writable_workspace_disk_only`).
- An environment seam, not a CLI flag: it becomes a flag only if it earns one.

## Proof it engaged

An strace of the VM worker (`--seccomp=trace:…`) shows **two** opens of the image, and
the second is the data path:

```
openat(AT_FDCWD, "…/ws.raw", O_RDWR|O_CLOEXEC)          = 114   (build_disk_image_id)
openat(AT_FDCWD, "…/ws.raw", O_RDWR|O_DIRECT|O_CLOEXEC) = 115   (imago storage, our flag)
```

Without that trace the A/B below would have been uninterpretable: the worker's debug
lines reach neither the console nor `helper.stderr.log`, and the sandboxed VM process's
fds are unreadable from the unprivileged parent - so "no visible change" could as
easily have meant "the flag never applied".

## The A/B, 12 writes per arm, one boot each

| arm | samples (MB/s) | median | min | max |
|---|---|---|---|---|
| `CANG_BLOCK_DIRECT_IO=0` | 32.1, 89.7, 169.0, 110.1, 71.2, 326.1, 336.8, 124.3, 308.4, 324.1, 105.1, 312.2 | ~147 | 32.1 | 336.8 |
| `CANG_BLOCK_DIRECT_IO=1` | 44.5, 88.1, 58.3, 237.0, 393.8, 166.8, 373.7, 120.2, 396.9, 136.2, 403.1, 165.7 | ~166 | 44.5 | 403.1 |

**The bimodality is unchanged**: both arms swing across a 10x range, both contain
~40 MB/s and ~400 MB/s samples. Direct I/O lifts the floor (32 -> 44 MB/s) and the
median by about 13%, which is weak evidence at two boots given the known boot-to-boot
variance, and it costs the host page cache for every write.

So the host page cache is **not** what produces the slow mode. With the page cache
gone, the remaining suspects are inside the guest filesystem (`discard=async` trims,
extent allocation, journal commits) or in the transport's request handling - which
means the next family to test is the guest's own btrfs mount and `mkfs` tuning
(`commit=`, `autodfrag`, `nodesize`), not another transport knob.

## Verdict

Route A is **implemented, proven engaged, and not enough**. It stays behind the
environment seam, off by default, as the instrument that ruled the page cache out. It
does not become a CLI flag.
