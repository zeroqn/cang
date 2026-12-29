# Images, storage, and memory

## Image selection

Cang resolves and pulls images through its own shared image store (`kiri-image`)
and extracts layers with cang's own OCI layer extractor: with no image option,
cang first checks `localhost/cang:latest` in its local store/cache and uses it
without pulling when present, otherwise uses `ghcr.io/zeroqn/cang:latest` with
pull-if-missing. The flake's canonical `.#container` output builds that local
`localhost/cang:latest` archive; import it with `cang images import <archive>
--name localhost/cang:latest`. `--pull-latest` refreshes the canonical image
before cache lookup, and `--image` uses exactly the supplied image reference
with pull-if-missing. `--image` and `--pull-latest` are mutually exclusive.

### Published image compression

`publish_image.yml` and `publish_dev_image.yml` push the image with skopeo
(`--dest-compress-format zstd --dest-compress-level 12
--dest-force-compress-format`), not with `docker push`.
The flake's `.#container` archive carries uncompressed layer tars, and Docker
publishes those as they are - a pull of this image used to transfer all 8.4 GB of
layers. Per-layer zstd brings the same ten layers to 2.5 GB (measured; per-layer
`gzip -6` would be 3.0 GB), so the published manifest is OCI with
`application/vnd.oci.image.layer.v1.tar+zstd` layers. Cang's image client reads
that media type and sniffs each layer's real compression (gzip, zstd, or plain
tar) before extraction; Docker Engine's graphdriver does not read zstd layers, so
`docker pull` is not a supported way to obtain the cang image.

`--dest-force-compress-format` matters because GHCR still holds these layers as
the uncompressed tars the pre-zstd pushes uploaded. Without it skopeo finds a blob
by its uncompressed digest, reuses it, and records it under a `+gzip`/`+zstd`
media type that its bytes do not have; cang's extractor sniffs the real
compression and reads the layer anyway, but the manifest then lies about every
one of those layers.

Compressing layers does not by itself make a changed layer cheaper: a layer whose
content changed is still re-downloaded in full. Cang's shared store keeps blobs
content-addressed and verifies each digest and layer diff ID when it imports or
pulls them.

## Image cache management

Cang exposes a local image-store and cache management surface:

```bash
cang images import ./image.tar.gz --name localhost/cang:local
cang images list
cang images sync ghcr.io/example/cang:dev
cang images sync sha256:ba5a514
cang images remove --dry-run sha256:feedfacecafe
cang images remove sha256:feedfacecafe
cang images remove ghcr.io/example/cang:d
```

`cang images import <archive> [--name REF]` accepts a Docker archive or an OCI
layout (directory or tar) and imports it into the shared content-addressed store
under `$STATE/cang/microvm/images/oci`, verifying blob digests and layer diff
IDs. It prints the recorded reference and digest. Malformed, truncated, missing,
or oversized archives are rejected. `--name` records the imported image under
the given reference; without it the archive's own tags (or config digest) are
kept.

`cang images list` is read-only and reports the five columns `REPOSITORY`,
`TAG`, `DIGEST`, `CACHE`, and `PATH`. Cached rows are digest-keyed under
`$STATE/cang/microvm/images/btrfs-snapshots/<digest-key>/{rootfs,metadata}` with
status `complete`, `incomplete`, or `invalid`. Shared-store images without a
cached rootfs appear as `CACHE=uncached`; `PATH` is the relative cache entry path
for cached rows and `<none>` for uncached rows.

`cang images sync <reference-or-selector>` materializes a btrfs rootfs cache
entry for an image and moves a tag to its current registry digest:

- Tag references pull the current manifest from the registry first, even when
  the tag is already cached locally, and update the shared-store tag record. If
  the registry pull fails (for example offline, or for a tag imported only
  locally from an archive), cang prints a warning and falls back to the local
  shared-store or cached image. The old digest's cache entry is kept and can be
  removed with `cang images remove <digest>`.
- Digest selectors (`@sha256:...`, `sha256:...`, `sha256-...`, or a matching
  digest prefix) stay pinned to that exact digest and reuse its cached copy
  when complete, never a retagged image. If a unique cached row carries a
  friendly name, syncing its digest keeps that name on the row.
- Repository/tag prefixes are resolved against cached rows. A tag selector
  matching several cached digests that all carry the same tag resolves to that
  tag (normal after a tag move); a selector matching different image
  references still fails as ambiguous before staging.

Progress is written to stderr while sync runs: `sync:` lines for the current
stage (pull, unpack into staging rootfs, cache snapshot, or cache update) and
`pull:` lines for manifest resolution, layer downloads at 25% steps, cached or
completed layers, and mirror fallback. The final `synced` TSV line stays on
stdout so scripts can read stdout alone.

`cang images remove <image-selector>` removes a matching btrfs cache entry and
its matching shared-store image record. It accepts exact digests (`sha256:...`),
digest keys (`sha256-...`), and unique repository/tag or digest prefixes.
Ambiguous selectors fail before any mutation, and unrelated images are kept.
The store record is removed only when its recorded digest matches the target
digest; a missing or mismatched record is reported as skipped while the cache
entry is removed. Shared layer blobs still referenced by another image are
retained. `--dry-run` resolves the same selector and guards without mutating
state and reports every cache/store action it would take.

## Task rootfs backend

Cang uses **task rootfs backend** terminology for the host-side mechanism that
materializes the clean task root filesystem. The default backend is
`btrfs-snapshot`: cang keeps a digest-keyed btrfs image-source snapshot cache
under its per-user image state directory and snapshots that cached source into a
fresh per-task rootfs on same-digest restarts. Cache misses create a btrfs
subvolume, run cang's OCI layer extractor inside cang's keep-id user namespace
(whiteouts become char `0:0` nodes, opaque directories become
`user.overlay.opaque=y`, `trusted.*` PAX xattrs are filtered while `user.*` and
`security.capability` are preserved, uid/gid 0 is rewritten to 1 recursively, and
`/nix/store` is set to `0:30000` mode 1775), validate exactly one executable
`cang-guest-init`, and snapshot the task rootfs into the digest-keyed source
cache with metadata. Cache hits snapshot the cached rootfs without
re-extracting. Existing digest-keyed cache entries remain readable by digest and
metadata; there is no `auto` backend and no copy/reflink fallback for the default
btrfs path. The cache lives at
`$STATE/cang/microvm/images/btrfs-snapshots/<digest-key>/`.

The guest **root** is a separate object from the task rootfs material above, and
it is served from a read-only, digest-keyed block image carrying the image's root
entries, composed as overlayfs by libkrun's init over a per-guest tmpfs upper of
`--mem / 4`, with the store staying the `/nix` lower. That is the launch
**default**; `--no-block-root` (or `[root] block = false`) boots the previous
single virtio-fs export instead, and a root image that cannot be built fails the
launch rather than falling back. See
[ADR 0010](adr/0010-guest-root-on-readonly-block-image.md) for the decision and its
measured trade-offs. Root writes are RAM: they die with the task, and a root file
large enough to matter costs its bytes in the upper when it is copied up.

## Host `/nix` overlay

For `/nix`, normal cang launches now use a workspace-scoped host kernel
overlayfs rather than attaching `cang-nix.raw`. The lowerdir is the selected
image cache rootfs under
`$STATE/cang/microvm/images/btrfs-snapshots/<digest-key>/rootfs/nix`; the
upper, work, merged, and lease files live under the workspace slug state root at
`$STATE/cang/<workspace-slug>/nix-overlay/`. Host-overlay launches run the VM worker in
cang's keep-id user namespace, so the worker mounts and later unmounts the
overlay in the namespace that can see the selected image-cache lowerdir. The mount still happens immediately
before prepared-root grafting, and the merged view is bound to guest `/nix`.
Existing `cang-nix.raw` files are not migrated or deleted automatically.
When a mutable image tag resolves to a new digest, the host-overlay lowerdir
follows the newly selected image cache entry while the workspace-scoped upper,
work, and merged directories are reused. This intentionally preserves packages
or files written into the overlay upperdir while exposing updated lower-image
store objects that are not shadowed by upperdir entries or overlay whiteouts.
It is not a Nix database merge or repair step: persistent Nix profiles, gcroots,
database rows, and whiteouts can still describe a mixed state and may require
manual cleanup or a workspace overlay reset if they become inconsistent.

- `/nix` prep is signaled to the guest with `CANG_NIX_OVERLAY=1`, and
  `CANG_NIX_HOST_OVERLAY=1` says a host-composed overlay was grafted at `/nix`
  for it to keep; a launch that serves both layers from the block disk sends only
  the first, because it grafts none (see the next section). No `/nix` disk
  id/label is emitted in either mode.
- host-overlay `/nix` runs in cang's keep-id user namespace
  (`unshare`/`newuidmap`/`newgidmap`); permission-denied kernel overlay failures
  can be reproduced with `cang unshare -- sh -c ...`, because plain
  outer-namespace `mount -t overlay` lacks the required idmap context.
- Nested/rootless Podman storage uses the workspace-scoped
  `cang-containers.raw` btrfs disk by default. The host exposes that disk as
  `CANG_CONTAINERS` / `cang-containers` for guest rootless container storage,
  and guest Podman uses the `btrfs` storage driver.
- `cang --container-store raw-disk` remains accepted as an explicit
  compatibility spelling for the only supported container-store backend.
  `--container-store bind` is not supported, and cang does not migrate old
  host-directory container stores.

### `/nix` on the block devices, driven by the workspace disk

The host overlay above is only what a launch keeps when the block lower cannot be
served. **Every launch builds the block lower**: the read-only btrfs image of the
image's store, mounted in the guest at `/run/cang/nix-lower`, and the *guest* composes
the overlay over it. Reading the store off a block device is what pays: `find
/nix/store` 206-215 ms against 864-2033 ms and `du -s` 267 ms against 9.2-10.4 s with
the same tree over virtio-fs.

What the workspace disk decides is only where the **writable upper** lives:

- **with `--workspace-disk`** (the btrfs tree in the directory that flag names,
  described in [usage](usage.md)) the upper is a generation directory inside that
  tree, so store writes are guest-local;
- **without one** the upper is the host's own generation directory under the task's
  state, reached over the rendezvous share at `/cang-share/nix-upper`, which the host
  seeds exactly as it does for its composed overlay.

Either way `/nix` has one mount and the guest composes it. There is no flag for any of
it: the `--nix=lower:...,upper:...` axis this section used to describe is gone, and
the guest-side `CANG_NIX_LOWER_*` variables remain as the contract between the halves.

The upper is one generation directory per image digest inside the tree:

    /workspace/.cang/nix/<digest-key>/          btrfs subvolume
    /workspace/.cang/nix/<digest-key>/upper     overlayfs upperdir
    /workspace/.cang/nix/<digest-key>/work      overlayfs workdir

The *generation* directory is the subvolume, not the upper: a btrfs subvolume root
cannot be an overlayfs upperdir (every write returns `EXDEV`, with nothing in
`dmesg`). `upper` and `work` are plain directories inside it, which is also what
makes a generation snapshot-able: children that are plain directories are cloned
in constant time, where a nested subvolume would not be copied into a snapshot at
all.

The host prepares none of it - a raw image is not mountable rootless - so the guest
seeds the generation itself, as root, right after it mounts the workspace disk and
before it composes the overlay. A new digest is a `btrfs subvolume snapshot` of the
previous generation (constant time, zero bytes) with its work dir emptied, and the
image's own Nix DB is staged from the read-only lower, which *is* the image's
`/nix`. A generation that already exists is left completely alone, so a second boot
of the same image writes nothing.

`/nix` then has exactly **one** mount. The host grafts nothing at `/nix` for this
pairing - its own overlay would be a virtio-fs-backed `/nix` covered by the
guest's, reachable by no access and read by a guest whose overlay had failed - so
`CANG_NIX_HOST_OVERLAY` is not set, the mount point is a plain directory (the
rootfs snapshot's), and the guest's `overlay /nix overlay
lowerdir=/run/cang/nix-lower,upperdir=…` is the only `/nix` in `/proc/mounts`.
Every path under `/nix` is therefore on the block devices. Because there is no
overlay underneath it, a failure here fails `/nix` prep with a named reason
instead of reporting success over a store that was never composed.

The upper shares the workspace image's capacity, so it grows with it:
`--workspace-size` sizes the image at creation, `cang workspace serve` grows the
image itself before it mounts it (when the tree's recorded free space is under a
tenth of it and the host keeps twice the step's headroom), and the guest expands
btrfs to the new device size on the next mount. A one-shot `--workspace-disk`
launch does not auto-grow: `cang disk resize --workspace-disk PATH SIZE` is the
command, and `docs/usage.md` states the split plainly. Measured with the block pair, against the
host-composed overlay in the same run, same image,
`tools/nix-lower-cang-smoke`: `find /nix/store` 2422 ms against 8508 ms,
`du -s /nix/store` 2833 ms against 11228 ms, and a cold read of the store's 20
largest files 8932 ms against 5894 ms - metadata work is what the disk wins, cold
data reads are what the host's page cache wins.

- The image is built with `mkfs.btrfs -q -L CANG_NIX_LOWER
  --rootdir=<image rootfs>/nix --reflink --shrink` inside cang's keep-id user
  namespace and cached at
  `<state>/cang/microvm/images/btrfs-snapshots/nix-lower/<identity>.raw` with a
  `.state` sidecar naming the image and its store paths. It is ~12 GiB
  apparent; it is reused while that identity is unchanged, so only the first
  launch after an image or store change pays the build (tens of seconds), and
  the guest's own work starts correspondingly later on that launch. Delete the
  `nix-lower` directory to reclaim the space or force a rebuild.
- It needs `mkfs.btrfs`/`btrfs` (`btrfs-progs`) on the host, plus free space
  under the state root for one image per cached image generation.
- The guest half lives in the `cang-guest-init` the launch actually runs, so an
  image built by an older cang (guest-init 0.17.2 or earlier) ignores the
  switch; cang reads that binary before building anything and says so:
  `cang: /nix block lower skipped: '<path>' predates block mode`.
- The build is priced before it starts: with the target on the image store's
  own filesystem `--reflink` shares the extents, so only a 512 MiB floor is
  required, and across filesystems the tree's apparent size is. A filesystem
  that cannot hold it is refused up front rather than left to a multi-gigabyte
  `mkfs.btrfs` that fails late.
- A lower that cannot be built keeps the host-composed overlay and says so on
  stderr - `cang: /nix block lower unavailable, keeping the host-composed overlay:
  <err>`. Once the block pair *is* served there is no overlay to fall back to, so a
  guest-side mount failure fails `/nix` prep by name (`cang-guest-init: … (upperdir
  '…', lowerdir '/run/cang/nix-lower')` in the guest's status file and log) rather
  than reporting a `/nix` that was never composed.

## What writing to the workspace disk costs

The workspace image is a btrfs filesystem inside a file, served through virtio-blk
from the directory cang owns, so a write into it costs whatever btrfs charges for
the bytes *and* whatever the host filesystem charges for the file's extents.
Measured with 512 MB of incompressible data and `conv=fsync`, inside one guest, the
deciding variable turned out to be neither the transport nor any mount option, but
**whether the write is growing the filesystem or reusing freed space**:

- **growing** - new files, nothing deleted, so every write allocates fresh extents and
  new data block groups: **32-67 MB/s**, uniformly;
- **reusing** - the previous file was deleted, so the next write lands in space that
  already exists: **280-370 MB/s** once it settles, roughly four times the same
  service's rendezvous share (a steady 82-98 MB/s);
- the growth is visible in `btrfs filesystem df`: `Data, single: total` 3.01 GiB ->
  7.01 GiB across six such writes.

`discard=async`, `commit=`, `autodfrag` and a `nodatacow` upper (on the image and on
its directory) all measured inside the reusing band, i.e. **none of them touches the
growth path**; `direct_io` on the disk was measured too, and only lifted the floor from
32 to 44 MB/s while leaving the spread intact. So there is no knob to set here.

What this means in practice, because it is the workload and not cang:

- a build that writes **new** store output runs at 32-67 MB/s, slower than the same
  data over the share would be;
- a rebuild that replaces files runs at 280-370 MB/s, four times faster than the share;
- the numbers in older notes that looked contradictory were each sampling one of these
  two states.

Two changes would touch the growth path, and neither is obviously worth it: priming a
new image by writing and deleting a large file (which pays the slow path once, and is a
straight loss for any task that writes less than the primed size), and moving the
workspace to a filesystem that allocates per file without btrfs's 1 GiB chunk
machinery (which the guest's `/nix` upper depends on, since it is seeded with btrfs
subvolume snapshots).

Two host-side levers were re-measured against the growth path on 2026-12-09 and do not
move it either: a `FS_NOCOW` (+C) image file - 126 host extents against the default
image's 1615, i.e. 12x less fragmented - ran the same never-unlink writes at
19.9-55.5 MB/s against the default image's 18.6-77.8, so it bought nothing, and the
block device's `max_sectors_kb` is already 4096 KiB, so request size is not the knob.
What does change the growth path is the *writer's* I/O mode: the same 512 MB into fresh
space, in the same boot on the same image, at `oflag=direct` ran at 155-259 MB/s against
24-33 MB/s buffered, because btrfs's direct write path skips the delalloc and
ordered-extent machinery the buffered writer waits on. cang cannot set that for a
workload (and `tar` has no such knob), so it is a fact to know about a bulk import, not
a switch.

## Guest memory and zram swap

When `--mem` is omitted, cang now sizes the direct-libkrun VM to 80% of host
memory rounded down to whole GiB, matching the libkrun VM memory policy. Pass
`cang --mem <GiB>` to override that default. The image ships the compiler cache
[kache](https://github.com/kunobi-ninja/kache) as `RUSTC_WRAPPER` (upstream's
pinned static-musl release assets, `nix/pkgs/kache-prebuilt.nix`), and guest
bootstrap points it (`KACHE_CACHE_DIR`) at `/home/dev/.cargo/kache`, inside the
cargo home cang already mounts, with the daemon's socket and locks in the
guest's `/tmp/kache`.

Guest bootstrap also reserves CPU cores for the session itself. The workload -
the shell's children, every `cang exec` command, and every `rustc` they start -
is confined to the first `N-2` vCPUs (`N` = the guest's vCPU count), and the shell
gets `CARGO_BUILD_JOBS=N-2` when it has not set one; a two-vCPU guest reserves one
core and a one-vCPU guest reserves none. Measured on a 26-vCPU guest: the workload
reads `nproc` 24 and `Cpus_allowed_list 0-23`, the session supervisor keeps `0-25`
(586/586 samples during a storm), and every `rustc` inherits the mask (4 426
samples). The two reserved cores carry only the guest's own kernel threads (2% to
18% busy depending on the arm) while the same build without the bound leaves its
least-busy core at 87.8% - what the bound guarantees is that the *workload* never
uses them. The bound cost the build nothing: it was 3.8% faster with 10.4% less
CPU time and 13.2% less peak anonymous memory, because cargo's own job count
follows the mask. It is an affinity mask rather than a cgroup CPU quota on
purpose: a `cpu.max` quota caps throughput but leaves every CPU busy (least-busy
73%), and a quota over the whole guest cost 2.15x the build's wall time.
`/run/cang/responsive.status` records the decision (`state`, `cpus`, `reserved`,
`mask`, `cargo_build_jobs`); `CANG_GUEST_RESPONSIVE=0` turns these levers off
without touching the OOM protection below.

`nix build` is inside that bound too, but not by inheritance: a build delegates to
the guest's `nix-daemon` (`NIX_REMOTE`), so the builders are the daemon's children
and inherit *its* affinity, and the daemon is started by the `/nix` prep worker
rather than by the session. Guest bootstrap therefore confines the daemon at spawn
(`components/nix/root.rs`), which puts it and every builder it forks on the same
cores - measured on a default launch: `nix-daemon` `Cpus_allowed_list 0-23` with
its `oom_score_adj` still `-1000`, and a builder caught mid-build on `0-23` with
the chain `sh -> nix-daemon(build) -> nix-daemon`. The consequence to know about is
that everything routed through the daemon is confined, including `nix eval` and
`nix develop`; a build run without the daemon (local store) was already confined,
because then the builders are the client's children.

cang also attaches the virtio-balloon device. libkrun implements free-page
reporting and host-driven inflation, but this does not make `--mem` elastic:
the guest still sees the memory it was configured with, and the guest kernel's
virtio-mem is off. What it buys is host-side reclamation. When the guest reports
or inflates pages it has freed, the VMM discards that part of the guest RAM
mapping with `madvise(MADV_DONTNEED)` for anonymous RAM or `madvise(MADV_REMOVE)`
for shared memfd RAM, so the host gets those physical pages back instead of
holding every page the guest has ever touched until the VM exits. Device
shared-memory windows stay excluded from the balloon ranges. This is visible on
the host as the VM worker's RSS dropping while the guest runs on, and in the
guest as a bound driver under
`/sys/bus/virtio/drivers/virtio_balloon/` (the pinned kernel builds the driver
in).

Because the balloon can only return what the guest has already freed, an idle
guest that still holds a few hundred megabytes of page cache - the image's
`/nix` store, files read over virtiofs - keeps that memory away from the host at
exactly the moment the host starts swapping. The helper therefore watches the
host's own pressure and asks the guest to release the cache. Samples run at
1 Hz: `full avg10` from `/proc/pressure/memory`, whose `full` line counts only
time that every runnable task was stalled; the swap-out rate from
`/proc/vmstat`; and, when the launch got a worker cgroup, that cgroup's own
`memory.pressure` so a busy neighbour on a shared host is not read as this
guest's problem. `/proc/<worker>/smaps_rollup` - summed over the worker's
process tree, because the guest's RAM mapping lives in the sandboxed child -
adds two facts the host otherwise cannot attribute: how many of *this* guest's
pages the host has swapped out, and how much of the guest is resident at all.

A host-pressure trigger alone does not release anything while the host has its
reserve in hand. A host that is swapping out pages, this guest's own swapped-out
pages, or its cgroup's pressure releases without that check: `MemAvailable` can
still count reclaimable page cache while the host swaps anonymous guest RAM.
Three rules keep the release proportionate, because a watcher that drops the
guest's whole cache once a second is a page-cache treadmill that makes the
pressure worse:

1. **A deficit, not a feeling.** For a host-pressure trigger the amount to give
   back is `reserve - MemAvailable`, where the reserve is 5% of host RAM floored
   at 512 MiB. A stalling host with its reserve in hand releases nothing, and a
   second cang task on the same host does nothing once the first one has helped.
2. **cang's own cache first.** The rootfs and `/nix` lower images are read
   through the host page cache and hold the same bytes the guest is caching.
   The helper drops them with `posix_fadvise(POSIX_FADV_DONTNEED)` - no guest
   cooperation, no guest risk, and the kernel will not invalidate dirty pages,
   so a writable image's data is untouched - and only then asks the guest.
3. **A rolling budget.** A structurally over-committed host keeps the deficit
   forever. Once one launch has given back half its guest RAM inside a
   ten-minute window it stops and logs a warning naming the cause, instead of
   stripping the guest every release.

The guest ring is unchanged: a `ReclaimMemory` frame over the exec control
channel, `1` written to `/proc/sys/vm/drop_caches`, and a reply carrying the
growth in `MemFree` that the release produced. The log line reports both sides -
what the guest freed and what the host actually gained - so an over-release is
visible rather than assumed:

```text
host memory pressure: released guest and image page cache triggers=["swap-out"] deficit_before_kib=2097152 deficit_after_kib=0 image_files=3 image_freed_kib=1048576 guest_freed_kib=412320 host_available_delta_kib=2097196 worker_swap_delta_kib=-402944
```

The guest kernel's free-page reporting then hands those pages back through the
same mapping-aware discard path as above, so the VM worker's RSS drops while the
guest keeps running. The guest pays for it by re-reading whatever it had
cached: `drop_caches` never discards dirty pages, so a guest in the middle of a
write keeps its data, and only the page cache goes, not the dentry and inode
slabs. A release is rate-limited to one per 30 seconds plus a per-launch offset
derived from the worker's pid, so several tasks on one host do not all release on
the same second and then all stay quiet for a whole window.

`CANG_MEMORY_RECLAIM=0` turns the watcher off and `CANG_MEMORY_RECLAIM_IMAGES=0`
leaves cang's own page cache alone. `CANG_MEMORY_RECLAIM_PSI_FULL` (percent,
default 1), `CANG_MEMORY_RECLAIM_SWAP_OUT` (4 KiB pages per second, default 64)
and `CANG_MEMORY_RECLAIM_WORKER_SWAP` (KiB per second of this guest's own pages,
default 1024) move the triggers - a threshold of `0` fires on the first sample,
which is how the release path is exercised on a host under no pressure.
`CANG_MEMORY_RECLAIM_RESERVE_MIB` overrides the reserve, and setting it above
the host's `MemAvailable` is how an arm forces a deficit on a host with memory to
spare.

The guest's own `drop_caches` is deliberately all-or-nothing: a byte-counted
reclaim needs the workload inside a guest cgroup (`memory.reclaim`), and
nothing measures cang's guests as reclaim-bound yet. When a release over-shoots,
`deficit_after_kib` and `guest_freed_kib` say so.

### Guest RAM the host cannot swap blindly

Guest RAM is one anonymous mapping, and KVM touches do not age the host's LRU, so
the only guest page the host kernel ever sees a reference to is one that has
already been swapped out and faulted back in. Host-side victim selection inside
guest RAM is therefore blind, and every page it picks costs a major fault in a
vCPU thread - the freeze, rather than the slowness, that guest memory pressure
shows up as. The guest has a better answer already: its own zram.

Where the host hands cang a delegated cgroup v2 subtree, the helper places the VM
worker in a child of it and writes two limits:

- `memory.swap.max` keeps the host's swap away from the worker. It is `0` when
  the host's swap is disk-backed (`/proc/swaps` names a partition or a swapfile),
  because a swapped guest page becomes a disk read in the faulting vCPU thread.
  When every swap device is `zram`-backed it is half of guest RAM: the page stays
  in host RAM, compressed, and faults back with a decompress.
- `memory.high` sits one VMM headroom (256 MiB) above guest RAM, so a worker that
  outgrows what it was given is throttled and made to reclaim against a boundary
  instead of expanding until the host swaps everything. `memory.max` is never
  written: a cgroup must not be able to kill the VM, only slow it down. A launch
  with a virtio-gpu shared-memory window gets no `memory.high` at all, because
  that window is up to 4 GiB of guest-mapped device memory charged to the same
  cgroup.

Placement needs a directory the user owns, whose own children can be given the
memory controller, because cgroup v2 refuses to migrate a process out of a
cgroup the writer cannot write. Two arrangements provide one: `systemd-run
--user --scope -p Delegate=yes` plus `DelegateSubgroup=` on the scope, or a
container whose cgroup namespace is rooted at a delegated subtree. Point
`CANG_WORKER_CGROUP` at that directory - cang creates `cang-worker-<pid>` inside
it, sets the limits and moves the worker - and it also becomes the pressure
signal the watcher reads. A plain login session on a stock systemd host has no
such directory (its scope is root-owned), so placement is refused, logged at
debug level, and the launch is exactly what it was without it. The whole feature
is an optimisation for the host's memory, never part of the boot contract.

Disk swap is enabled by default in `auto` mode. The host derives
`min(guest RAM / 2, 16 GiB)` (for example 1 GiB at `--mem 2`, 6 GiB at 12 GiB guest
RAM) and clamps it to one quarter of the task state filesystem's available bytes,
rounded down to 4 KiB. If the result is below 1 MiB, the state directory is on
tmpfs/ramfs, or preallocation fails, `auto` prints a warning to stderr and
launches with zram-only swap. `--swap-disk SIZE` forces an exact size and fails
the launch closed on any of those errors. `--swap-disk off` attaches no swap
disk, and `--swap-disk auto` explicitly selects the default policy.

An active swap disk reserves its size in a private `swap.raw` file in the task
directory. Before `fallocate`, the host sets `FS_NOCOW_FL` and clears `FS_COMPR_FL` and refuses
allocation if the filesystem will not apply them (avoids CoW fragmentation
and compression on btrfs). The host refuses sparse allocation. The VM uses
direct I/O. Normal teardown removes the file, but does not erase
its contents securely. Use encrypted storage for sensitive workloads.

Use a matching `cang-guest-init`. Older images can leave the disk unused.
After startup, check `/run/cang/swap.status` for `swap_disk_state=ready`
and `/proc/swaps` for both devices. When the disk activates, the guest sets
its virtio-blk queue `max_sectors_kb` to 64 and `nr_requests` to 16, and sets
zram capacity to one quarter of RAM. Linux prefers zram (priority 100)
over the disk (priority 10). If disk activation fails, the guest keeps the
default zram capacity. The host does not wait for activation.

Whenever a swap disk is attached (by default `auto` or an explicit `SIZE`,
not with `--swap-disk off`), `cang -- COMMAND` and subsequent
`cang exec` commands share a workload cgroup. At `--mem 2` (for example
`cang --mem 2 -- make`), `memory.high`
is 1,152 MiB (nine sixteenths, 56.25%, of configured guest RAM). This threshold applies
to the group as a whole. Linux can throttle its processes and reclaim pages
above the threshold. It is not a hard cap or a reservation. The default
interactive shell, its children and guest services stay outside the group.
An explicit `-- bash` counts as a workload, even if you use it interactively.

Keep the working set within RAM. Repeated disk reads can stall the guest
and compete with host I/O. Disk swap does not reserve host RAM or change
`earlyoom`. The guest can still terminate a workload with free swap left.

Guest RAM is fixed for the life of the microVM, so the guest also gets zram
swap: `cang-guest-init` sets the device capacity in `/sys/block/zram0/disksize`,
bounds what the device may spend in `/sys/block/zram0/mem_limit`, signs it with
`mkswap`, and activates it with `swapon -p 100`. By default, the capacity equals guest RAM
and the memory budget is a quarter of it. Capacity counts uncompressed bytes
and zram holds a page compressed, so compressible content costs a fraction of
the space it occupies, while the budget stops pages that do not compress from
being parked at roughly 1:1. The pinned `libkrunfw` kernel is built with
`CONFIG_SWAP` and `CONFIG_ZRAM` (zstd default, lzo available). Swap makes cold
anonymous pages reclaimable, which turns memory pressure into slower progress
instead of a guest OOM kill; it does not add memory, and a kernel without zram
records `state=unavailable` in `/run/cang/swap.status` rather than failing the
session.

Activation is the guest's slowest boot step (measured 0.6-1.3 s of the 1.8 s
`cang enter` path), and writing the capacity is nearly all of it: zram
allocates metadata for the whole device, so the cost is CPU-bound and scales
with guest RAM (1.41 s of `disksize`, 0.18 s of `mem_limit`, 0.10 s of `mkswap`,
0.20 s of `swapon` in a 12.7 GiB guest). `cang enter` therefore does not do it:
it starts a detached worker (`cang-guest-init internal swap ensure
--after-exec`) as its last step and hands it a pipe whose write end closes when
`enter` execs (or, on the managed-session path, when it hands the terminal to
the shell). The worker blocks until that happens, so no part of the enter path
waits for the swap device or competes with it - measured beside the enter path,
the sizing slowed that path by its own cost one-for-one. The device is active
within about a second of the shell starting; a workload that allocates
everything it can in that first second runs without swap, which is the same
resilience it had before the first `swapon`.

What the two limits mean for a guest under pressure, measured on a 4 GiB guest
([the responsiveness notes](wayfinder/guest-responsiveness/notes/01-memory-failure-ladder.md)):

- The effective ceiling is `MemTotal * (1 + 0.25 * c)` for the compression ratio
  `c` the guest actually achieves. A real build's pages compress 9-10x, so the
  budget never binds there (9 MB of a 253 MB cap on a 1 GiB guest) and the device
  capacity is the limit; incompressible pages get `c` about 1.2, so the budget
  pins at exactly `mem_limit` after storing about 1.2 GB.
- When the budget pins, the device refuses further stores (`failed_writes` in
  `/sys/block/zram0/io_stat`) while its own address space still reports free swap
  - 3738 MB of a 3932 MB device in use for 983 MB of stored pages - and the
  kernel retries. That gap is why the guest runs an early responder: `earlyoom`
  kills the largest consumer at 10% free memory, ignoring the swap condition
  because this device's `SwapFree` falls as pages park in it. It skips any process
  at `oom_score_adj` -1000, which is the same set the guest protects.
- A build storm alone does not reach this: a full 26-job `cargo build` finished at
  `--mem` 4, 2 and 1 GiB with the swap device untouched at 2 GiB.

## Launch config

Cang config lives at:

```text
$XDG_CONFIG_HOME/cang/cang.toml
```

or, when `XDG_CONFIG_HOME` is unset:

```text
$HOME/.config/cang/cang.toml
```

Supported launch-planning keys are:

```toml
[state]
location = "/home/dev/cang-state"

[task-rootfs]
backend = "btrfs-snapshot" # or "fuse-overlay"
```

`[state].location` changes the base cang state location; cang appends
`/cang/<workspace-slug>`. `--rootfs-backend` overrides
`[task-rootfs].backend` for a single run.
