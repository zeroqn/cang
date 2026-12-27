---
label: wayfinder:grilling
title: What is the `cang images` CLI and host-smoke contract once Buildah inventory is gone?
status: open
blocked_by: ["05-flake-surface-decisions", "06-host-image-source-choice"]
claimed_by:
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
