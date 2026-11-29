---
label: wayfinder:prototype
title: How is the shared read-only root image built, keyed and published?
status: closed
blocked_by: []
claimed_by: "proto-image-build + pi (closed on bob's go)"
---

## Question

The root image is now **one read-only artifact per image digest**, shared by
every concurrent guest and written by none (`05-write-regression-levers`: bob's
"rootfs images is readonly in root blk"). That removes the per-task image copy
the first draft of this ticket assumed, and leaves a build problem:

1. **Which tree goes in.** The image's rootfs is a 4 792-symlink farm into
   `/nix/store` (17 MB) plus an 8.2 GB store. Does the root image carry the store
   (one artifact, no `/nix` overlay at all) or only the farm, leaving the store
   to the existing block lower (`persistent_disks/nix_lower.rs`)? This decides
   whether "fewer blk" is satisfied by *collapsing* the two block disks into one
   or by keeping them separate - the map's standing rule says a new block disk
   must displace work, so state which displacement this is.
2. **The build recipe.** `mkfs.btrfs --rootdir --reflink --shrink` inside
   `buildah unshare` (as `nix_lower.rs` does for the lower, and
   `tools/root-on-blk/prepare-images.sh` does for the arm). Where does the image
   live (state root, which must be btrfs), how big is it for each choice in (1),
   and how long does the build take cold and warm?
3. **Crash-safe publish.** A build writes a temporary image and renames it into
   place, under a lock that keeps a live VM's image from being replaced (the
   lower already has `ImageLock` because a rebuild under a live VM corrupted
   reads). Say what the root image inherits from that, including what happens
   when two launches race on the same digest.
4. **Keying and reuse.** Keyed by image digest (the task rootfs cache) or by the
   *content* of the store/tree (the `/nix` lower keys on sorted store names)?
   Which one survives an image rebuild that changes nothing relevant, and what
   does `cang` do when the image is present but stale?
5. **Where the image is allowed to live.** `06-confinement` found the image's
   `ReadOnly` Landlock rule is only real if no ancestor grants read-write: inside
   the per-task state dir (`landlock.rs:275-282`) it would be writable in fact
   while reporting `MountEnforced`. The image is shared by every guest, so it
   cannot live in a task dir at all - decide the directory, its permissions, and
   what proves the rule (a Landlock audit, not a config read).
6. **Read-only enforcement.** The image is attached read-only in the fork
   (`fs_device_new`'s sibling `block_device_new(&disk.id, &disk.path, read_only)`)
   and mounted `-o ro`; say what proves at the guest that it is *not* writable,
   and what the launch does when the host path is a symlink or a device.

Answer as a recipe with numbers (bytes, seconds) and the two keys, feeding
`02-composition-contract` for the store question.

## Proposal (needs bob's reaction)

Measured on the 0.26.1 campaign image's materialised rootfs, four images built
with `mkfs.btrfs -q -L … --rootdir=… --reflink --shrink` inside `buildah
unshare`, verified by `btrfs restore` + `diff -r` and `btrfs check --readonly`
(no VM). Numbers, tables and limits: `notes/06-image-build-and-reuse.md`;
scripts and logs under `/home/dev/disp/rootblk-20261128T041752Z/ticket03/`.

### 1. Which tree goes in, and which block disk it displaces

**Recommendation: the farm only** (question 1a). The image carries the root
entries minus `nix/` and `workspace/` — 4 579 paths, 9 regular files (9 525 B of
data), 4 235 symlinks — and the store stays the existing `/nix` block lower.

| | farm only | farm + store |
|---|---|---|
| image apparent / allocated / exclusive | 101 MiB / 7.74 MiB / 7.74 MiB | 12.05 GiB / 8.24 GiB / 278.60 MiB |
| build wall (mkfs), cold / warm | 0.48 / 0.51 s (+ 0.31 s farm copy) | 41.1 / 36.5 s |
| marginal disk over the source store | 0 (no data extents) | ~100-280 MiB, 7.97 GiB reflink-shared |
| builds on a non-btrfs state root | yes | no (`EOPNOTSUPP` on ext4, `EXDEV` across filesystems) |

So 1b is **not absurd** on size or time — that is the useful negative result: it
is 41 s and ~0.3% of the store in new bytes, and one less disk per launch.

It loses on composition, not on cost:

- 1b makes the content identity the *pair* (store ∪ farm), so every image digest
  whose `/etc` changes rebuilds 12 GiB of image although its store did not move;
  1a rebuilds a 0.5 s, 101 MiB farm image and keeps the store image shared
  across every digest that ships the same store (already the lower's property).
- 1b puts `/nix`'s content inside the root overlay's lower layer. The guest's
  `/nix` overlay is composed at `nix/root.rs:521` with
  `lowerdir=/run/cang/nix-lower` (the read-only block mount) and an upper on the
  workspace disk; with no store disk there is no such lower, so either the init
  keeps the image mounted at a path for the guest to reuse (`/lower/nix`, a
  nested overlay) or `/nix/var` writes fall into the root's tmpfs upper — in RAM,
  lost at guest exit. 1a leaves `nix-prep` untouched.
- 1b does buy one thing 1a must add: the workload exec path
  (`/nix/store/<hash>-cang-…/bin/cang-guest-init`) resolves in the new root with
  no new step. Under 1a the init must mount the store disk **before** the exec
  (`notes/03` §1.3b) — a second fork delta beside the overlay step.

On the "fewer blk" rule, honestly stated: today a launch has 0 block disks, or 2
with `--workspace-disk` (workspace + `/nix` lower). 1a makes that 1 (root farm;
`/nix` keeps today's shape) and 3 in the workspace-disk shape. 1b makes it 1 / 2.
So 1a satisfies the rule only in the sense that the image *displaces the root
virtio-fs share* — the 12.2x cold metadata gap of `notes/01` — and it adds a
third disk to the one shape that already has two. If bob judges that
unacceptable, 1b is the affordable answer and its numbers are above; my
recommendation is 1a because the store's writable layer belongs on the workspace
disk, not in the root's RAM upper.

### 2. The build recipe, and where the image lives

Recipe (the lower's, unchanged):

1. inside `buildah unshare` (the source is subuid-owned; `nix/store` is `1775`
   and unlistable otherwise): `cp -a --reflink=auto` the 24 top-level root
   entries minus `nix`/`workspace` into a scratch tree — **311 ms**;
2. `mkfs.btrfs -q -L CANG_ROOT --rootdir=<scratch> --reflink --shrink <tmp>` —
   **477 ms** (`nix_lower.rs:287` `mkfs_args`);
3. `fs::rename` the tmp onto the final name (`nix_lower.rs:639`).

`tools/root-on-blk/prepare-images.sh`'s shape (pre-`truncate` to 256 MiB, no
`--reflink`/`--shrink`) produces the same filesystem in 471 ms but a 256 MiB
apparent image and 2 MiB more allocated; `--reflink --shrink` is strictly
better for this tree and should be the recipe.

Location: `<state-location>/cang/microvm/images/btrfs-snapshots/root/<key>.raw`,
i.e. `StateLayout::image_cache_dir()` (`state/mod.rs:23`) — a sibling of the
digest-keyed entries and of `nix-lower/`, whose layout test already asserts the
image cache is *not* under the per-workspace dir. It must be **btrfs only for a
store-carrying image**: `--reflink` needs the target and the source on one
filesystem (`cannot clone range: Operation not supported` on ext4,
`Invalid cross-device link` across filesystems), and the farm has no data extents
to clone, so the farm build succeeds anywhere. That is a second, measured reason
to prefer 1a: it is the variant that still works on a state root the lower would
have to skip.

Permissions: directory `0700`, image `0600`, owned by the launching user; only
the VM worker (same uid) opens it.

### 3. Crash-safe publish

Inherit the lower's mechanism verbatim (`nix_lower.rs:576-660`):

- `flock` on `<key>.raw.lock` — **shared** for the whole life of a VM that has
  the image attached, **exclusive** (with `LOCK_NB`) around a build — which is
  what stops a rebuild replacing a file a live guest is paging in (the
  2-of-2-measured corruption the module header documents);
- build into `<key>.raw.tmp`, `fs::rename` over the final name (atomic on one
  filesystem, so a half-written image never appears under a reusable name);
- write `<key>.state` **after** the rename (`identity=`, `label=`, `paths=`,
  `built_at=`); completeness = non-empty regular-file image **and** a state file
  naming the same identity (`nix_lower.rs:816`). A crash between rename and state
  write therefore leaves a not-quite-complete entry that is rebuilt, never
  trusted.

Two launches racing on the same key with no image: both find it incomplete; one
takes the exclusive lock and builds, the other gets `EWOULDBLOCK` and today falls
back to the host-composed path (`prepare_block` → `keep_host_overlay`). For a
*root* image the fallback is a boot on the bootstrap virtio-fs prepared root —
i.e. the race degrades to today's behaviour and the loser boots the old shape.

**Recommendation, and the one place this differs from the lower:** make the
root image's *cold miss* block on the exclusive lock (bounded by the launch's own
deadline) instead of falling back. It is 0.5 s, and two concurrent launches with
identical inputs must not boot two different root shapes — that would be
indistinguishable from a benchmark result. Keep the *rebuild* path
non-blocking: the corruption case is a rebuild, not a cold cache.

### 4. Keying and reuse

**Content key for both artifacts; never the image digest, and never a digest of
the image file.** Two builds of the same tree have different filesystem UUIDs
(`6f2b91ac…` vs `0ca91f15…`; `064a8852…` vs `475a3f6f…`) with identical size and
`bytes_used`, so the image bytes are not reproducible and cannot be their own
key. The lower's existing key is the model: sha256 over sorted `<rootfs>/nix/store`
names (`nix_lower.rs:565`) = `005337298f…` for this image, 694 names in ~1 ms;
the farm's is sha256 over sorted `path\0kind\0payload` lines (symlink target,
file sha256, dir mode) = `d6d24c30a1…`, 4 579 lines, 9.5 KB of data.

What survives an image rebuild that changes nothing relevant: **the content
key**. A rebuilt image digest whose farm and store are byte-identical reuses both
block images at zero cost; the digest-keyed task-rootfs snapshot
(`image_source/mod.rs:192-210`) is rebuilt every digest, but that is a btrfs
snapshot of the materialised rootfs, not this artifact.

Present-but-stale is defined, not guessed: state identity ≠ computed identity →
rebuild under the exclusive lock. There is no in-place migration and no partial
trust.

### 5. Where the image is allowed to live

Directory: `image_cache_dir()` (`state/mod.rs:23`) — sibling of the per-workspace
task dir and of `nix-lower/`. Never a task dir: `landlock.rs:277` grants
`task_state_dir` ReadWrite and `compute_read_only_guarantees`
(`landlock.rs:544`) labels a ReadOnly rule `MountEnforced` whenever any RW rule
path is an ancestor, so inside a task dir the rule would be theatre while
reporting a mount guarantee.

Two placement traps that follow from the same function: do not put it **inside**
a digest entry (`<digest>/nix-overlay/upper` is an RW rule) and do not put it
under `<state>/cang/<slug>/cargo` (an RW bind, `mounts/cargo.rs:17`). Sibling
directories of both are fine.

Proof, as an audit rather than a config read: (i) a unit test in the shape of
`landlock.rs:1064`/`:1097` that builds `EffectivePolicy` for a launch whose
`disks` carry the root image and asserts `ReadOnlyGuarantee::LandlockEnforced`
for that `Disk { … }` rule — the guarantee is a pure function of the rule list,
so this is the real check; (ii) the live launch's Landlock report line
(`report()` prints category and guarantee per rule) to confirm it on a real boot.
(i) is not written here (no crate changes in a prototype ticket) and (ii) needs a
live arm — both are work for the implementation ticket.

### 6. Read-only enforcement

What proves it, end to end: host-side, the image is a `DiskAttachment {
read_only: true }` (`notes/04` §1.4) → `BlockDevice::new` → the file is opened
`O_RDONLY` (`block/device.rs:286-289`), `Raw::open_image(file, false)`
(`:313-317`), `VIRTIO_BLK_F_RO` advertised (`:342-344`); under Landlock the
`ReadOnly` `disk_rule` is what permits that open at all, because the open happens
at attach inside `build_microvm`, after the pre-enter hook. Guest-side, the
driver obeys the feature bit (`virtio_blk.c:1526-1528` → `set_disk_ro`), so
`/sys/block/vdX/ro` reads 1, `blockdev --getro` reads 1, a rw mount fails
`EACCES` (`fs/super.c:1754-1757`) and `remount,rw` fails (`:1054-1057`), and
`dd if=/dev/zero of=/dev/vdX` fails before a request is queued. Live arm not run
(`notes/04` §1.5 names it).

Host path shape: `complete()` already requires
`symlink_metadata(image).file_type().is_file()` (`nix_lower.rs:816`), so a
symlink or a device node under the image's name is not a usable image. For a
*root* image I would turn that into a hard refusal rather than a rebuild: a
symlink in the state dir is a way to boot attacker-chosen bytes, and `fs::rename`
would silently replace the node. Also keep the backing a regular file — if it
ever became a block device node, `imago`'s `BLKGETSIZE64` probe needs `IoctlDev`,
which a ReadOnly file rule drops (`landlock.rs:776-796`), and the launch would
die `EACCES` in libkrun.

Finally, the launch must treat "no image and no way to build one" as a fallback,
not a failure (`/nix`'s behaviour today), which is what keeps a non-btrfs state
root bootable — and, with 1a, also keeps it on the fast path.

### What this ticket does not settle

Whether the two-disk count of 1a is acceptable (a `02-composition-contract` /
map question), whether the init grows the store-mount step 1a needs, and any live
behaviour: no VM was booted, so nothing here proves the image mounts, the pivot
works, or the guest sees `ro`.

## Resolution (2026-11-29, on bob's `go`; overturn freely)

The prototype's numbers are in `notes/06-image-build-and-reuse.md`, and the one
question it left was bob's: farm-only leaves up to **three** block devices (root
image + workspace/container-store disk + `/nix` lower), while carrying the store
inside the root image leaves two. Decided: **farm-only**, because the device count
is the wrong thing to optimise here.

**1. What goes in the image: the farm, not the store.** Two independent reasons,
each of them measurable:

- **Where `/nix` writes go.** With the store in the root image, every store write
  (a `nix build`, a garbage collection's bookkeeping, a daemon checkpoint) copies
  up into the *root's tmpfs upper* - into RAM, gone at exit - instead of `/nix`'s
  own upper, which is where they go today. The copy-up arm priced exactly that
  shape: 100 MiB of copy-up = 38.7 ms and its bytes in `Shmem` (`notes/07`). A
  store write path is not a thing to put in a volatile upper.
- **Keying survives image churn.** The `/nix` lower is keyed by the *content* of
  the store (`persistent_disks/nix_lower.rs`), so N image digests that share a
  store share one store image. A root image that carried the store would key on
  the pair, and every new digest would rebuild 8.24 GiB of logical content
  (279 MiB exclusive, 41 s) although the store had not moved.

**2. The recipe, and where it lives.** `mkfs.btrfs -q -L <label> --rootdir=<farm>
--reflink --shrink <image>` inside `buildah unshare`, the same recipe the `/nix`
lower uses. Numbers: **7.74 MiB exclusive, 0.48 s**, against 2.64 MiB for an empty
filesystem - so the farm image is essentially free. `--rootdir` materialises first
(`cp -a --reflink=auto` of the 24 top-level entries) because `mkfs` wants a
directory; `--reflink` needs a **same-filesystem btrfs source** (`EOPNOTSUPP` on
ext4, `EXDEV` across filesystems) and is silent when it cannot apply. The image
lives under `image_cache_dir()`, a **sibling of the task dirs**, `0700`/`0600` -
inside a per-task state dir its `ReadOnly` Landlock rule would be writable in fact
(`notes/04`).

**3. Crash-safe publish.** Inherit what the `/nix` lower already does: an
`ImageLock` (shared while a VM reads it, exclusive to rebuild), a temp file plus
`rename` into place, and state written *after* the rename. One difference: a cold
miss **blocks** for the 0.48 s build rather than falling back to a virtio-fs root,
because a launch that silently takes the other path is a benchmark result dressed
as a config choice; the *rebuild* path stays non-blocking (the corruption case is
a rebuild, not a cold cache).

**4. Keys are content, never the digest.** Two builds of one tree differ in
`fsid`, so the digest is not a content key at all: the farm keys on 4 579
`sorted path|kind|payload` lines (one build, ~1 ms), the store on its 694 store
names (the `/nix` lower's existing key). "Stale" means the state identity written
after the rename disagrees with the recomputed key - never the file's mtime.

**5. Read-only enforcement.** Attach read-only (the chain audited in `notes/04`),
mount `-o ro` (the option string is what reaches `SB_RDONLY`, `fs_context.c:31`),
and refuse rather than rebuild when the path is a symlink or a device. The live
proof is `/sys/block/vdX/ro` plus a `remount,rw` that fails - the arm ticket `07`
schedules.

**Why the "fewer blk" rule does not veto this.** That rule came from a launch that
made an operator grow a disk by hand ("manually grow disk is painful, fewer blk is
better", `docs/wayfinder/workspace-virtiofs-performance/MAP.md`). A read-only,
content-keyed, auto-built 7.7 MiB image needs no hand management, so the pain the
rule protects against does not arise; what it costs is one device slot and one
more mount in the guest's sequence, both of which the composition contract already
pays for `/nix`'s lower today. The two-disk variant is recorded above with its
numbers, and the trigger for revisiting is concrete: if device slots or the guest's
`/dev/vdX` litter ever bite, farm+store is the fallback, at 279 MiB and 41 s per
image generation and with `/nix`'s writes moved into the root's upper.
