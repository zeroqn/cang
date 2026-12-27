# Host Buildah parity inventory

**Date:** 2026-12-27
**Ticket:** Which host Buildah behaviours must a replacement preserve?
**Scope:** host `cang` runtime and host image cache. Guest rootless Podman and
guest Buildah are out of scope (see `MAP.md`).

This note separates user-observable behaviour from Buildah implementation
artifacts. It does not choose a replacement. Ticket 06 owns the implementation
choice; ticket 07 owns the `cang images` and host-smoke surface.

## 1. Image selection and pull policy

Source: `crates/cang/src/runtime/session/rootfs/image_source/mod.rs:31-46,352-683`;
`crates/cang/src/lib.rs:32-33`.

| Behaviour | Current Buildah mechanism | Must preserve? |
|---|---|---|
| Default selection prefers local `localhost/cang:latest` (`DEFAULT_IMAGE`), otherwise `ghcr.io/zeroqn/cang:latest` (`DEFAULT_FALLBACK_IMAGE`). | `probe_reference` runs `buildah inspect --type image --format {{.FromImageDigest}}` on the local name; fallback is `BuildahPullPolicy::Missing`. | Yes. |
| `--pull-latest` (`CanonicalWithRefresh`) refreshes the canonical image before cache lookup. | Pulls first with `buildah pull`; policy `Always`. | Yes. |
| `--image REF` uses exactly `REF`; a reference containing `@digest` skips digest inspection. | Explicit attempt with policy `Missing`; `digest_from_reference` short-circuits. | Yes. |
| Pull policy maps to `never` for local default, `missing` for explicit/fallback, `always` for refresh. | `BuildahPullPolicy::as_buildah_value`. | Yes, semantics; names are Buildah-specific. |
| Digest resolution for an attempt: digest from reference, or inspect `{{.Digest}}` then `{{.FromImageDigest}}`; if policy is `Always`, pull first. | `resolve_attempt_digest` / `inspect_image_digest`. | Yes. |
| Materialized fields: selected reference, `image_digest` (from image), `image_local_digest` (local `{{.Digest}}`), `image_id` (`{{.FromImageID}}`), rootfs path, and OCI config (`env`, `cmd`, `entrypoint`, `working_dir`). | `run_btrfs_rootfs_child_with_commands` (`image_source/mod.rs:821-909`) and `parse_materializer_output` (`:685-744`). | Yes for reference/digest/config/rootfs; decide `image_id` and local-digest semantics in ticket 07. |
| Probe failures degrade to the presence-then-digest sequence. `buildah` missing/failed is a clear host error. | `ImageProbe::Unanswered`, `run_buildah` (`:1049-1070`). | Replacement must fail clearly when its own source is unavailable; no silent fallback. |

**Buildah artifacts here:** `FromImageDigest` vs `Digest` differences between
Buildah builder info and image records; `buildah inspect` presence probes;
`buildah pull`; Buildah inventory rows for local images.

**Test on a host without Buildah:** registry/local OCI fixtures plus a fake
image store; cover the three selection variants, explicit digest, pull
policy, cache-hit digest probe, and no-`buildah` failure text. The existing
`FakeBuildahCommands` tests in `image_source/tests.rs` and `task/tests.rs`
show the intended test seams.

## 2. Materialization, cache, and ownership

Source: `crates/cang/src/runtime/session/rootfs/image_source/mod.rs:209-349,402-538,811-998`;
`crates/cang/src/runtime/session/rootfs/task/mod.rs:188-409`.

Flow that must survive:

1. Verify the image tool is usable before doing work.
   `materialize_btrfs_source_rootfs_profiled` calls `buildah --version` and
   records `task_rootfs_materialization:buildah_version` (`:235-239`). The new
   source must still fail early and clearly when unavailable.
2. Select and resolve the image; use a digest-keyed cache entry at
   `<image_cache_root>/btrfs-snapshots/<algorithm>-<value>/{rootfs,metadata}`.
   `BtrfsImageCacheEntry` (`:183-207`) and `safe_digest_key` (`:540-563`).
3. On a cache hit: validate metadata digest equals the directory digest, check
   `find_cang_guest_init` on the cached rootfs, then snapshot cached
   `rootfs/` to the task rootfs (`:252-281`). Return `ImageSourceRootfs` with
   the cached process config and cache profile `hit`.
4. On a cache miss: materialize to the task rootfs, then populate the cache by
   snapshotting the task rootfs into the cache entry and writing metadata
   (`:295-323`, `:436-469`). On failure, reset the incomplete entry and remove
   the task rootfs unless `--preserve-debug` is set (`task/mod.rs:306-324`).
5. Cache hit/miss/direct-uncached statuses are user-visible through profile
   metadata: `hit`, `miss-populated`, `miss-rebuilt`, `direct-uncached`, plus
   digest key, cache path, and uncached reason (`image_source/mod.rs:65-122`;
   `docs/diagnostics.md:129-145`).
6. The materializer's Buildah child runs `buildah from --pull=<policy>`, reads
   digests and image id, extracts OCI process config, mounts the rootfs, checks
   for executable `cang-guest-init` under `/nix/store/*/bin`, snapshots the
   mounted rootfs to the destination, then rewrites ownership
   (`image_source/mod.rs:828-908`). A guard unmounts and removes the Buildah
   working container on drop (`:1103-1134`).
7. Ownership rewrite is a required image-output behaviour:
   - `fix_ownership_recursive` changes uid 0 to 1 and gid 0 to 1 on the
     snapshot, recursively, without following symlinks (`:960-993`).
   - `fix_nix_store_ownership` sets `/nix/store` gid to 30000 and mode 1775
     (`:918-958`); `EPERM`/`EINVAL` are skipped only for test harnesses.
   - `find_cang_guest_init` requires exactly one executable
     `/nix/store/*/bin/cang-guest-init` (`:1136-1165`).

**Buildah artifacts here:** `buildah from/mount/umount/rm`; Buildah working
container identity; `buildah unshare` child; Buildah's storage uid ownership;
`buildah inspect` templates; Buildah `rmi` guard; the reason ownership is
rewritten from the storage namespace's ids.

**Required output contract:** a cang-compatible rootfs with the same OCI
process config, ownership rewrite, `/nix/store` gid/mode, btrfs snapshot shape,
cache key/metadata, and cleanup/preserve-debug behaviour.

**Test without Buildah:** build a rootfs fixture or OCI layer tar in a
temporary btrfs subvolume; verify extraction, uid/gid rewrite, `/nix/store`
gid/mode, guest-init discovery (zero, one, and ambiguous matches), cache
metadata validation, cache hit snapshot, failed-materialization cleanup,
`preserve-debug`, and profile keys. Assert no child process resolves
`buildah`.

## 3. Root image, `/nix` lower, `/nix` overlay, and disk maintenance

Sources: `root_image.rs:68-175`; `nix_lower.rs:388-446`;
`nix_overlay.rs:1-8,142-249,943-990`; `disk_resize.rs:254-300`.

- **Root image on virtio-blk** (`root_image.rs`): when block root is wanted,
  cang copies selected entries from the digest-keyed cache rootfs into a
  staging tree, runs `mkfs.btrfs --rootdir=<staging> --reflink --shrink` on a
  temporary image, then renames it into place; cleanup runs `rm -rf` on the
  staging tree. Today `cp`, `mkfs.btrfs`, and `rm` run inside
  `buildah unshare` because the source rootfs belongs to Buildah's storage
  uids (`root_image.rs:11-14,119-175`). Required: the same cache-derived root
  image, staging/reuse/refusal, `mkfs.btrfs` arguments, and cleanup. The
  namespace owner is decided by ticket 02/06.
- **`/nix` lower block image** (`nix_lower.rs`): `HostNixLowerImageBuilder`
  runs `mkfs.btrfs` over the cache rootfs's `/nix` inside the Buildah storage
  namespace (`run_in_storage_namespace`, `:391-396,418-446`). Required: the
  same lower image build and error behavior; `buildah` must leave the error
  text and the namespace must be cang-owned.
- **Host `/nix` overlay** (`nix_overlay.rs`): options are
  `lowerdir=...,upperdir=...,workdir=...,userxattr` (`:960-967`); the VM worker
  mounts it with `mount -t overlay overlay -o <options> <merged>` and unmounts
  with `libc::umount` (`:218-249,969-990`). The module header says this runs
  in cang's keep-id user namespace (`unshare --map-users --setuid 0
  --keep-caps`), not Buildah's storage namespace (`:1-8`). The error strings
  still say `buildah unshare` and `buildah unshare umount`; those are stale
  compatibility text. Required: lowerdir/upperdir/workdir/mergeddir shape,
  `userxattr`, mount/unmount and cleanup order, and the worker namespace's
  overlay capability. The lowerdir's ownership and namespace source are the
  central gate in ticket 02.
- **Disk resize / workspace auto-grow** (`disk_resize.rs:271-280`): maintenance
  VM materializes a task rootfs through the same `TaskRootfsManager` path.
  Required: disk resize and workspace auto-grow keep working with the new
  image source and no Buildah.
- **Task btrfs snapshot/delete** (`task/mod.rs:248-409`): production
  `HostBtrfsRootfsCommands` runs `buildah unshare btrfs subvolume snapshot`
  and `delete`; `UnsharedBtrfsRootfsCommands` runs bare `btrfs` for callers
  already inside the namespace. Cleanup failure text and `preserve_debug_hint`
  tell users to run `buildah unshare btrfs subvolume delete ...`
  (`:151-158,411-418`). Required: snapshot/delete on the btrfs state root,
  stale task reset, cleanup error hint (new wording), and rootless
  `user_subvol_rm_allowed` guidance.

**Test without Buildah:** temporary btrfs state root; verify task snapshot,
delete, failed cleanup hint, root-image `mkfs.btrfs` argument vector and reuse,
`/nix` lower `mkfs_args`, overlay option string and mount/unmount in a keep-id
namespace, and the disk-resize maintenance path.

## 4. `cang images` surface

Source: `crates/cang/src/runtime/session/rootfs/image_source/commands.rs:237-599,673-728,1025-1234`;
`docs/images-and-storage.md:40-115`.

- **List:** reads cache entries and a Buildah inventory from
  `buildah images --all --digests --noheading --format
  "{{.Name}}|{{.Tag}}|{{.ID}}|{{.Digest}}"` (`:673-693`), enriches cache rows
  with Buildah rows by image id prefix then reference, reconciles names, and
  prints `REPOSITORY TAG IMAGE ID DIGEST CACHE BUILDAH PATH` (`:1161-1234`).
  Cache statuses are `complete`, `incomplete`, `invalid`; Buildah statuses are
  `match`, `missing-or-digestless`, `digest-mismatch`, `no-reference`,
  `no-cache-digest`, `invalid-cache` (`:89-127`). Uncached Buildah local rows
  appear as `CACHE=uncached` and `BUILDAH=local-only`
  (`docs/images-and-storage.md:53-60`).
- **Sync:** `cang images sync <ref-or-selector>` resolves a unique local
  selector (repository/tag prefix, digest prefix, image-id prefix) through
  cache rows plus Buildah inventory, then materializes through Buildah into a
  staging entry (`:263-306,584-599,847-941`). Ambiguous selectors fail before
  staging.
- **Remove:** dry-run and real remove inspect the cache entry and guard local
  removal: `buildah rmi` runs only when the local image digest equals the cache
  digest; missing, digestless, ambiguous, or mismatched local images are
  skipped with a reason (`:434-555,1025-1149`). Cache cleanup removes the
  btrfs subvolume and entry directory.
- **Error/usage text:** user-facing messages in `docs/images-and-storage.md`
  name `buildah rmi`, `buildah unshare`, and `buildah` inventory; these must
  change under the removal decision.

**Required:** cache list/status/selector behavior, sync materialization and
staging cleanup, dry-run and guarded removal, and a clear local image model
after Buildah inventory disappears. **Decide in ticket 07:** whether image IDs
and local-only rows remain, whether selectors resolve against a new store or
only cache entries, and whether removal needs a local-image guard for a new
store. **Buildah artifacts:** inventory rows, `buildah rmi`, Buildah columns
and statuses, `BUILDAH` column name.

**Test without Buildah:** seed cache entries and a new image store/archive;
verify list columns/statuses, selector resolution and ambiguity, sync staging
cleanup, remove dry-run/real, digest-match guard, missing/mismatched guard, and
no `buildah` invocation.

## 5. Diagnostics, profiles, and host smoke tooling

- `task_rootfs_materialization:buildah_version` and
  `task_rootfs_materialization:buildah_materializer` are measured at
  `image_source/mod.rs:235-239,295-298`, enumerated at
  `crates/cang/src/runtime/session/profile.rs:462-466,519-523`, and documented
  at `docs/diagnostics.md:137-145`. Decide rename/removal in ticket 06/07.
- Host error strings that name Buildah: `image_source/mod.rs` (`buildah
  inspect/pull/from/mount/rm` failures, missing tool),
  `task/mod.rs:362-418` (`buildah unshare btrfs subvolume`, hints),
  `nix_lower.rs:433` (`'<program>' and buildah are required`),
  `nix_overlay.rs:226-246` (`buildah-unshare VM worker namespace`,
  `buildah unshare umount`), `root_image.rs` (`cp`/`rm` inside `buildah
  unshare`).
- Host smoke scripts and docs use host Podman/Buildah: `tools/nix-lower-cang-smoke/nix-lower-smoke.sh:131-143`
  loads `.#container` with `podman`; `tools/workspace-relay-cang-smoke/workspace-relay-smoke.sh:114-154`
  and `tools/workspace-trim-smoke/workspace-trim-smoke.sh` use Podman
  unshare/storage; `docs/build.md:251-257,277-281` documents the `.#podman`
  re-export and guest image tooling. Ticket 05 settles which surfaces stay;
  ticket 07 settles replacement mechanics.

## 6. Buildah-free test matrix (summary)

| Area | Required proof |
|---|---|
| Selection/pull | default local-first fallback, refresh, explicit, digest ref, policy, failure without tool |
| Materialization | OCI config, guest-init discovery, ownership 0->1, `/nix/store` 30000/1775, cache hit/miss/populate/cleanup, preserve-debug |
| Btrfs | snapshot, delete, stale reset, rootless cleanup hint |
| Root image | staging copy, `mkfs.btrfs` args, reuse/refusal, cleanup |
| `/nix` | lower image build, overlay options, mount/unmount in keep-id namespace |
| Disk resize | maintenance VM path uses new materializer |
| `cang images` | list columns/statuses, selector resolution, sync, remove dry-run/guarded |
| Host smoke | `.#container` load without host Podman/Buildah |

## 7. Hand-off to later tickets

- **Ticket 02 gate:** whether cang's keep-id namespace can own extraction,
  whiteouts/xattrs, btrfs snapshots, and the `/nix` overlay without Buildah's
  storage namespace. Do not design the implementation before that probe.
- **Ticket 06:** choose the image source and the namespace/ownership/cache
  contract, including whether `image_id` and local-digest fields survive.
- **Ticket 07:** settle `cang images` columns/selectors/removal and host smoke
  image loading after Buildah inventory is gone.
- **Ticket 05:** settle `.#podman` re-export, devShell packages, and which
  smoke/test tools remain dev-only.
