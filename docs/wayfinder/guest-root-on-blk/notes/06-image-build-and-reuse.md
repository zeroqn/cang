# Building, keying and publishing the read-only root image, 2026-11-29

Evidence for `tickets/03-image-build-and-reuse`. Question: given that the guest
root becomes **one read-only btrfs image per image digest, shared by every
concurrent guest**, is the farm alone in the image or the farm plus the store,
what does the build cost, and what make it reusable and safe to publish?

Everything below was **built; no VM was booted**. The image bytes were verified
without mounting anything (`btrfs restore` into a directory, `btrfs check
--readonly`, `btrfs inspect-internal dump-super`), because loopback needs
privileges this session does not have.

Campaign directory: `/home/dev/disp/rootblk-20261128T041752Z/ticket03/` (18 GB
including both store images). The scripts are copied there verbatim
(`phaseA.sh`, `phaseB.sh`, `phaseC1.sh`, `phaseC2.sh`, `phaseD.sh`, `phaseE.sh`,
`evict.py`, `treestats.py`, `keys.py`) and their logs are
`ticket03-phaseA.log`, `ticket03-phaseB.log`, `ticket03-phaseC.log` in the same
directory. Tooling: `nix develop /home/dev/cang/cang-rootblk --command …` —
`mkfs.btrfs` 6.19.1 (btrfs-progs), `buildah` 1.43.1, `python3` 3.13.18.

## 1. The source tree

The already-materialised rootfs of the 0.26.1 campaign image:

```
/home/dev/disp/cang-rel-0.26.1-nixlower/d4b01bc9/state/cang/microvm/images/
  btrfs-snapshots/sha256-712b7846e71a50b747c12ed6fcba5e85340d0fe7d85a8b45a0cbf6cbcb08627a/rootfs
```

on btrfs mounted `compress=zstd:1,ssd,discard=async,space_cache=v2`, owned by
uid 165536 (container root), `nix/store` at mode `1775` and not listable outside
the Buildah storage user namespace — which is why every build runs under
`buildah unshare`, exactly as `nix_lower.rs:307` `run_in_storage_namespace`
does.

| tree | paths | regular files | dirs | symlinks | file data | `du` blocks |
|---|---|---|---|---|---|---|
| whole rootfs (farm + store) | 77 575 | 48 140 | 14 863 | 14 573 | 8 640 022 247 B (8.05 GiB) | 8 815 718 400 B (8.21 GiB) |
| `nix/` (694 top-level store paths, `.links` included) | — | — | — | — | — | 8 798 334 976 B (8.19 GiB) |
| **farm** = root entries minus `nix/`, `workspace/` | **4 579** | **9** | **336** | **4 235** | **9 525 B** | 17 383 424 B (16.6 MiB) |

Two facts about the farm that explain every number below:

- its "17 MB" (`du`) is **symlink inode accounting**, not content: 4 235 symlinks
  × 4096 B. Its apparent size is 361 062 B, its file data 9 525 B, and its
  largest file is 3 724 B — under btrfs's inline-extent limit, so the farm has
  **no file data extents at all** (§5 makes that load-bearing).
- the store's identity under cang's existing key is
  `identity_of(sorted <rootfs>/nix/store names)` (`nix_lower.rs:565`):
  `005337298f5e3662c0f7d210141dd02c95cdc8a2c7124c124969f7078ad1127f` for this
  image. The farm's proposed key (§7) is
  `d6d24c30a115a6e80b8ab839dc6b97b7db531bc4b9b116d70b77a780793e6063`.

## 2. The recipe actually run

Verbatim, inside `buildah unshare` (the argv is `nix_lower.rs:287` `mkfs_args`):

```
mkfs.btrfs -q -L <label> --rootdir=<source tree> --reflink --shrink <image>
```

`tools/root-on-blk/prepare-images.sh` differs in two ways that matter and are
priced separately below: it `truncate`s the image to a fixed size first
(`TREE_BYTES=256M`) and passes neither `--reflink` nor `--shrink`. The verdict
on a build is the exit status only (`nix_lower.rs:307`, whose comment says the
`ERROR: zoned: unable to stat` line is always printed and must be ignored).

## 3. The numbers

All four builds of the cang recipe, same host, same source filesystem:

| image | label | source | wall, cold | wall, warm | apparent size | `du` blocks | `btrfs … du` exclusive | fs `bytes_used` |
|---|---|---|---|---|---|---|---|---|
| floor (empty dir) | `CANG_PROTO_FLOOR` | empty dir | 237 ms | — | 105 906 176 B (101 MiB) | 2 772 992 B | 2.64 MiB | 163 840 B |
| **farm only** | `CANG_PROTO_ROOT` | farm | **477 ms** | **513 ms** | 105 906 176 B (101 MiB) | 8 114 176 B | 7.74 MiB | 2 834 432 B |
| farm, `prepare-images.sh` shape | `CANG_PROTO_ROOT_256M` | farm | 471 ms | — | 268 435 456 B (256 MiB) | 10 211 328 B | 9.74 MiB | 2 834 432 B |
| **farm + store** | `CANG_PROTO_ROOT_STORE` | whole rootfs | **41 082 ms** | **36 494 ms** | **12 932 087 808 B (12.05 GiB)** | 8 852 410 368 B | **278.60 MiB** | 8 748 728 320 B |

Read it this way:

- **The farm-only image is free in size.** `--shrink` lands on btrfs's own
  minimum (101 MiB, the same `total_bytes` as an empty source) and the farm adds
  0 bytes to it; what the 4 579 entries cost is 2.67 MiB of filesystem bytes
  (`bytes_used` 2 834 432 vs the floor's 163 840) and 5.1 MiB of allocated
  blocks over the floor. `prepare-images.sh`'s fixed 256 MiB buys nothing and
  costs 2 MiB of blocks — `--reflink --shrink` is strictly better for this tree.
- **A farm build is 0.48-0.51 s**, i.e. ~2x the 237 ms empty-image floor. It is
  dominated by `mkfs`'s own fixed cost, not by the tree. The farm pipeline needs
  one more step that the numbers above do not include: `--rootdir` takes a
  directory whose *contents* are the image root, so the pruned tree has to be
  materialised first — `cp -a --reflink=auto` of the 24 top-level entries inside
  `buildah unshare` measured **311 ms** (4 579 entries, 361 KB apparent), making
  the end-to-end farm build **~0.79 s**.
- **A farm+store build is 36-41 s** and produces a 12.05 GiB apparent image. It
  is 93x the farm's apparent size but only **278.60 MiB exclusive** on disk: the
  other 7.97 GiB is `--reflink`-shared with the source store. `df` agrees on the
  marginal cost, not the `du` number: free space fell 99.3 MiB when the first
  store image was built and 200.6 MiB for both.
- **12.05 GiB apparent for 8.15 GiB of content** — 48% of the image is
  filesystem slack (`bytes_used` 8 748 728 320 B against `du` 8 852 410 368 B of
  extent blocks against `total_bytes` 12 932 087 808 B). That slack is what the
  guest sees as the device's capacity.
- **Cold vs warm is 11%** (41.1 s vs 36.5 s) even though cold evicted the whole
  source: 48 140 files, 8 640 022 247 B. `mkfs --rootdir` is write-bound, so a
  warm source barely helps.

## 4. The restore check, without loopback

`btrfs restore` reads an image file directly and writes the tree into a
directory; it needs no mount and no privileges (`buildah unshare` was used only
to restore as uid 0 and keep `-m`'s chown from failing).

| check | command | result |
|---|---|---|
| farm image, whole tree | `btrfs restore -v -S -m -x farm-cold.raw <dir>` then `diff -r --no-dereference <farm> <dir>` | 4 580 entries restored (4 235 symlinks, 9 regular files, 9 525 B), `diff -r` **rc 0, 0 lines** |
| store image, data-heavy subtree | `--path-regex '^/(|nix(|/store(|/11czk50…-clang-21.1.8-lib(|/.*))))$'` | 402 entries / 852 391 827 B, sha256 manifest over 381 files diffed against the source: **0 lines**, `diff -r` rc 0, 959 ms |
| store image, file-count-heavy subtree | same for `9qkpw96…-python3-3.13.18` | 3 570 entries / 133 491 263 B, 3 427 files, **0 diff lines**, `diff -r` rc 0, 924 ms |
| both images, metadata | `btrfs check --readonly` | no errors; farm: "file data blocks allocated: 0 / referenced 0" (no data extents, as §1 says); store: 8 648 376 320 allocated = referenced |

A name-level cross-check (`btrfs inspect-internal dump-tree -t fs \| grep -c
DIR_ITEM`) gave 78 021 records for the store image against 77 575 source paths,
which does not reconcile (btrfs also stores one `..` record per subdirectory) —
it is reported as a smoke number only; the restore diffs are the verification.

## 5. `--reflink` is a hard requirement, and it is silent when it cannot apply

A 64 MiB source file, one `mkfs --rootdir --reflink --shrink` per target:

| target | source | result |
|---|---|---|
| btrfs, **same filesystem** as the source | same btrfs | the real builds: `--reflink` clones, 7.97 GiB shared, 278.60 MiB exclusive |
| ext4 | ext4 | **rc 1**, `ERROR: cannot clone range: Operation not supported` |
| btrfs | a *different* filesystem (the source was on ext4) | **rc 1**, `ERROR: cannot clone range: Invalid cross-device link` |

and the farm image builds **rc 0 with `--reflink` on ext4**, because the farm has
no data extents to clone (its 9 files are inline). So:

- a store-carrying image is only buildable when the state root is btrfs **and**
  on the same filesystem as the cached image rootfs it is built from; otherwise
  `mkfs` fails hard (which is a loud failure, not silent);
- a farm-only image builds anywhere, including a non-btrfs state root;
- the *silent* case is `mkfs`'s exit-status-only verdict (`nix_lower.rs:307`):
  `--reflink` on a btrfs target fed by a foreign source fails loudly, but a
  reader who only looks at exit status on a path where cloning is impossible
  would not know a full copy was made.

## 6. The image bytes are not reproducible, so the image cannot be its own key

Two builds of the *same* source tree, back to back:

| build | fsid | generation | `bytes_used` |
|---|---|---|---|
| farm-cold | `6f2b91ac-f631-4672-a7df-6c6471b530c1` | 10 | 2 834 432 |
| farm-warm | `0ca91f15-2272-46b3-86ac-aa30b2f0a715` | 10 | 2 834 432 |
| rootfs-store-cold | `064a8852-6bb1-4113-9ae7-4b563dfbf8be` | 10 | 8 748 728 320 |
| rootfs-store-warm | `475a3f6f-760a-474b-ad27-6bd3d4c1367c` | 10 | 8 748 728 320 |

Same size, same `bytes_used`, **different filesystem UUID every time**. A
sha256 of the image file therefore differs between two builds of identical
content, which is why the existing lower is keyed by content
(`nix_lower.rs:565`) and not by anything about the file.

## 7. The keys, computed

- store key (existing, `nix_lower.rs:537-575`): sha256 over the sorted
  `<rootfs>/nix/store` names, one per line, `.links` included —
  `005337298f5e3662c0f7d210141dd02c95cdc8a2c7124c124969f7078ad1127f`, 694 names,
  ~1 ms.
- farm key (proposed, same shape): sha256 over the sorted
  `path\0kind\0payload` lines for every path under the farm — symlink: its
  target; regular file: its sha256; directory: its mode; plus mode on all three
  — `d6d24c30a115a6e80b8ab839dc6b97b7db531bc4b9b116d70b77a780793e6063`,
  4 579 lines. Reading 9 525 B of file data; the walk over 4 579 dentries on the
  cached rootfs took well under a second inside the userns.
- the task-rootfs cache keys on the **image digest**
  (`image_source/mod.rs:192-210`: `btrfs-snapshots/sha256-<hex>/{rootfs,metadata}`,
  complete iff `rootfs/` is a dir and `metadata` a file) — that is a per-digest
  btrfs snapshot of the whole materialised rootfs, a different object from the
  block image.

## 8. What the numbers say about the two candidates

| | farm only (`03` question 1a) | farm + store (`1b`) |
|---|---|---|
| image apparent / allocated | 101 MiB / 7.74 MiB | 12.05 GiB / 278.60 MiB exclusive |
| build, cold / warm | 0.48 / 0.51 s mkfs (+ 0.31 s farm copy) | 41.1 / 36.5 s |
| buildable on a non-btrfs state root | yes | no (`EXDEV`/`EOPNOTSUPP`) |
| shares extents with the source store | n/a (no data) | 7.97 GiB of 8.24 GiB |
| rebuilds per new image digest | one 0.5 s build per farm content | one 41 s / ~100-280 MiB build per *pair* content |
| exclusions it needs | `nix/` and `workspace/` pruned from the `--rootdir` source | none |

The farm+store variant is **not** absurd on size or time: 41 s cold and ~100-280
MiB of marginal disk (because reflink shares the store) is affordable, and it
buys a launch that does not need the existing `/nix` lower disk. What it costs
is that the build is only available on a same-filesystem btrfs state root and
that its content identity is the *pair* (store ∪ farm), so a change to either
one rebuilds 12 GiB of image.

## Limits

- **No VM was booted.** Nothing here shows that the image mounts, that the
  pivot works, or that the guest sees a read-only device; the read-only chain
  (`VIRTIO_BLK_F_RO` → `set_disk_ro` → `/sys/block/vdX/ro` → `EACCES` on a rw
  mount) is source-level in `notes/04-confinement-deltas.md` §1.4-1.5. No
  `btrfs` listing from inside a guest was obtained, which is the restore check
  the ticket preferred; `btrfs restore` + `diff -r` stands in for it and is
  strictly stronger on content, weaker on "the guest's own driver reads it".
- **Cold is only partly cold.** The eviction used unprivileged
  `posix_fadvise(DONTNEED)` over regular files, so the store arm really was
  evicted (48 140 files, 8.64 GB) while the farm arm only had 9 evictable files:
  the farm's dentries and symlink inodes stayed in cache, so its 477/513 ms pair
  is a warm-vs-warm measurement and its cold time is **unknown** (it cannot be
  made cold without root).
- **Two builds each, on a warm page cache, on one host.** The 11% cold/warm gap
  on the store arm is one pair of numbers, not a distribution; the fadvise
  eviction is not a `drop_caches` and files mapped by another process would have
  stayed resident.
- **The source tree was on the same btrfs as the destinations**, which is the
  only arrangement where `--reflink` works at all. A campaign where the image
  rootfs cache and the state root are on different filesystems is only priced
  by the §5 probe, not by a real store-sized build.
- **The in-image ownership is whatever the Buildah userns presented** (uid/gid 1,
  seen from outside as 165536). `mkfs --rootdir` records what it sees, so the
  farm and store entries in these images are owned by uid 1. That is the same
  mapping cang's `/nix` lower already ships, and it is fine for a read-only
  tree, but a real implementation has to name the mapping rather than inherit it
  from a campaign's userns.
- **`/workspace` in the farm+store image is the image's own empty mount-point
  directory**, not a mount; it is included only because the ticket said "everything".
- **Nothing about contention was measured live**: the build's exclusivity window
  (0.5 s vs 41 s) matters for concurrent launches and is arithmetic here, not an
  observation (see the ticket's §3 answer).
