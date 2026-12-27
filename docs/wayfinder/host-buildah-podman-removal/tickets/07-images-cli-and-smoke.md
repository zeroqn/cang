---
label: wayfinder:grilling
title: What is the `cang images` CLI and host-smoke contract once Buildah inventory is gone?
status: resolved
blocked_by: ["05-flake-surface-decisions", "06-host-image-source-choice"]
claimed_by: "pi (2026-12-27)"
---

## Question

With the image source chosen and the flake surfaces settled, define the
user-visible surface that depended on Buildah inventory. Decide:

- `cang images list`: columns, local/uncached rows, image IDs and digests,
  selectors, and whether any Buildah-compatibility vocabulary remains;
- `cang images sync/list/remove`: how sync resolves references and selectors,
  how remove previews, guards against a mismatched digest, and handles local
  `.#container` images without `buildah rmi` or Buildah inventory;
- `cang images remove` cleanup of old cache entries and any one-time migration
  or refusal for pre-existing Buildah state;
- host smoke/test scripts: how they load or import the guest image without host
  Podman/Buildah, which scripts become `cang`-native, and whether any dev-only
  script keeps a container tool by exception (per ticket 05);
- documentation and error text for image sources, prerequisites, and
  troubleshooting (`docs/images-and-storage.md`, `docs/diagnostics.md`,
  `docs/build.md`, `README.md`, `docs/usage.md`), plus whether old Buildah
  profile keys are renamed or removed.

Record the decisions; do not implement them here.

## Answer

Settled with bob on 2026-12-27:

- **`cang images list`:** columns `REPOSITORY TAG DIGEST CACHE PATH`. Show cached
  rootfs entries and store images that are not yet extracted as
  `CACHE=uncached`. Drop `IMAGE ID`, `BUILDAH`, and all Buildah local-only
  vocabulary.
- **Selectors:** `sync` and `remove` match unique repository/tag prefixes and
  digest prefixes against cache and store images; ambiguous matches fail before
  work. Drop image-ID-prefix selectors; add no synthetic image ID.
- **`cang images remove`:** guarded cache + store removal. Remove the btrfs
  cache entry and the matching store image record only when the recorded digest
  matches the target digest; skip with a reason when missing or mismatched.
  Keep shared blobs still referenced by another image. Dry-run and real output
  report every action.
- **Host smoke import:** add public `cang images import <archive> [--name REF]`
  using `kiri-image` archive/OCI-layout import into the shared store. It prints
  the reference and digest and rejects malformed or oversized archives. Host
  smoke scripts import the Nix `.#container` archive, launch with `--image REF`
  and no-pull behavior, and use `cang unshare` for reclaim/re-entry. No host
  smoke script requires Podman or Buildah.
- **Docs/errors:** update `docs/images-and-storage.md`, `docs/diagnostics.md`,
  `docs/build.md`, `README.md`, `docs/usage.md`, and smoke READMEs to remove
  Buildah inventory/rmi instructions and show the new list, selector, remove,
  import, and `cang unshare` recipes.

All map tickets are now resolved; implementation can proceed against the
acceptance arms in `MAP.md`.
