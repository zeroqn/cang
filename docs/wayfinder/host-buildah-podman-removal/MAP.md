---
label: wayfinder:map
title: Remove Buildah and Podman from cang's host distribution
---

## Destination

The host distribution and host runtime paths are free of Buildah and Podman, and
no user instruction says `podman unshare`. Reaching the end means all of:

- **host closure and packaging** - `nix build .#cang`, `.#cang-rust`, and
  `.#cang-prebuilt` contain no Buildah or Podman binary, helper symlink, or
  transitive package; no host runtime path resolves or executes either; the
  guest image and its rootless Podman tooling stay unchanged;
- **image source parity** - on a host with no Buildah and no Podman on `PATH`,
  cang pulls or imports an image, resolves the digest, materializes a task root
  fs, builds the root image, snapshots and cleans up the btrfs root, composes
  the host `/nix` overlay, resizes the workspace disk, and serves
  `cang images list/sync/remove` with the behaviour the map's parity inventory
  says must survive;
- **one re-entry command** - a cang-owned `cang unshare` (final name settled by
  ticket 04) re-enters the keep-id mapping and makes the workspace-disk
  reclaim/chown recipes executable; `podman unshare` is gone from usage,
  security, maintenance, ADRs, design notes, errors, and smoke-script
  remediation text;
- **one live no-Buildah arm** - a launch, image sync, `/nix` overlay mount, and
  workspace-disk reclaim/chown run on a host where Buildah and Podman are absent
  or removed from `PATH`, with raw logs captured under `notes/`;
- **gate** - `cargo fmt --check`, `cargo clippy --all-targets --all-features --
  -D warnings`, `cargo deny check`, `cargo test`, `nix build .#cang`, and
  `nix build .#container` are green, and the closure check names no Buildah or
  Podman path.

Reached means live arms and a green gate, never a design document alone.

## Notes

**Domain.** Buildah is currently the host OCI image source and storage-namespace
provider. The host binary calls Buildah, not Podman. Guest rootless Podman is
separate tooling and stays.

**Skills every session should consult.** `cang-wayfinder-corpus-work` for map
and ticket conventions; `cang-live-run-disk-state-and-reclaim` for workspace
disk ownership and reclaim probes; `cang-live-guest-evidence-harness` for live
arms and raw evidence.

**Destination decisions (bob, 2026-12-27):**

- Reached: **Clean host + docs**. The host cang package closure and host runtime
  paths contain no Buildah or Podman. A real launch, image sync, task snapshot,
  host `/nix` overlay, and workspace-disk path work without Buildah on `PATH`.
  Guest rootless Podman stays. No user docs or errors say `podman unshare`; a
  cang-owned re-entry answer replaces it.
- Surfaces in scope: **Host package + closure; Host runtime paths; User
  instructions; Dev/test tooling**. All four were selected.
- Re-entry answer: **New cang unshare**. Add a small `cang` command that
  re-enters the same keep-id mapping and runs a user command, for example
  `cang unshare -- rm -rf PATH` or `cang unshare -- cang disk resize ...`. Docs
  and errors name that command only.
- Image-source investigation: **Evaluate kiri first**. Compare `kiri-image` plus
  a ported layer unpacker against a small in-tree OCI client before committing.
  Check license, pinning, auth/config parity, layer semantics, and extraction
  tests.

**Reading of those decisions.** The guest image, guest rootless Podman
preparation, and guest Podman wrappers are out of scope; host container tooling
is the target. All host flake surfaces, devShell packages, and smoke scripts
that name Buildah or Podman are in scope for a decision, even if some stay as a
compatibility package. `podman unshare` removal covers current user-facing
docs, ADRs, design notes, errors, and smoke remediation text; historical
wayfinder tickets and notes are evidence, not user instructions. The exact
`cang unshare` grammar, the image-source choice, and the `cang images` and
smoke-script contracts remain open tickets.

**Starting facts (verified 2026-12-27, this checkout):**

- Host helper enum and resolution: `crates/cang/src/runtime/host_tools.rs:30-36`
  names `RuntimeTool::Buildah`; `:146-149` resolves it to
  `libexec/cang-helpers/buildah`, falling back to bare `buildah`.
- Host packages link Buildah into helpers: `nix/pkgs/cang-prebuilt.nix:89,148`
  and `nix/pkgs/cang-rust.nix:170`.
- Flake/devShell surfaces: `flake.nix:396` exposes `podman = pkgs.podman`;
  `nix/shell/devshell.nix:49,58` includes `pkgs.buildah` and `pkgs.podman`;
  `docs/build.md:251-257,277-281` documents the `.#podman` re-export and guest
  image tooling.
- Guest image tooling stays: `nix/image/layers.nix:134-169,517,663-710,867`
  builds Podman wrappers and includes `pkgs.podman`; `nix/image/checks.nix:530-533`
  asserts the wrappers.
- Host image materialization uses Buildah from/inspect/mount/rm:
  `crates/cang/src/runtime/session/rootfs/image_source/mod.rs:821-908` and
  `:164-179` (`buildah unshare` internal materializer); image-cache inventory
  and remove use Buildah at `crates/cang/src/runtime/session/rootfs/image_source/commands.rs:214-256,1043-1145`.
- Host btrfs snapshot/delete and cleanup use `buildah unshare btrfs subvolume`:
  `crates/cang/src/runtime/session/rootfs/task/mod.rs:257-263,362-382`.
- Root-image preparation runs `cp`/`mkfs` inside `buildah unshare`:
  `crates/cang/src/runtime/session/rootfs/root_image.rs:133-160`; disk resize
  calls `materialize_btrfs_from_buildah` at
  `crates/cang/src/runtime/maintenance/disk_resize.rs:273`.
- `/nix` lower and host overlay use the Buildah storage namespace:
  `crates/cang/src/runtime/launch/components/persistent_disks/nix_lower.rs:395,433`
  and `crates/cang/src/runtime/session/nix_overlay.rs:226-249`.
- Cang already has a keep-id namespace launcher using util-linux unshare:
  `crates/cang/src/runtime/session/supervisor/identity.rs:114-137`;
  `crates/cang/src/runtime/maintenance/namespace.rs`; workspace operation
  wrapper at
  `crates/cang/src/runtime/launch/components/persistent_disks/workspace.rs:128-137`.
- `podman unshare` in user guidance and errors: `docs/usage.md:204,212,218,820`;
  `docs/security.md:69`; `docs/maintenance.md:550`;
  `docs/design/2026-12-01-cang-workspace-disk-directory-design.md:78-90`;
  `crates/cang-workspace-disk/src/workspace.rs:394,417,641`;
  `crates/cang/src/runtime/launch/components/persistent_disks/workspace.rs:154,270`;
  smoke remediation at `tools/workspace-trim-smoke/workspace-trim-smoke.sh:508`
  and `tools/workspace-relay-cang-smoke/workspace-relay-smoke.sh:58`.
- Buildah/tooling smoke dependency: `tools/nix-lower-cang-smoke/nix-lower-smoke.sh:131-143`
  loads `.#container` with `podman`; other smoke scripts name `podman unshare`.
- `GLOSSARY.md` defines **host Podman exclusion** and **guest container
  tooling**; the latter places rootless guest Podman outside the host ban.

**External candidate facts (inspected upstream `libracoder/kiri` clone
2026-12-27; not in this checkout):**

- `crates/kiri-image` is a library crate with registry pull/push, reference and
  platform selection, content-addressed blob store (`redb`), digest verification,
  Docker archive and OCI layout import/export, and gzip/zstd layer handling.
  Entry points seen: `crates/kiri-image/src/registry.rs:1279` (`Client::pull`),
  `crates/kiri-image/src/archive.rs` (`load`/save), `crates/kiri-image/src/layout.rs:48`
  (`import`), `crates/kiri-image/src/store.rs:819` (`Store::layer_tar`).
- `kiri-image` does not extract a rootfs. Layer extraction is private in the
  binary crate `crates/kiri-init/src/linux/layers.rs:897-1012`; it handles OCI
  whiteouts and userns behavior.
- Kiri on Linux needs a root daemon (`crates/kiri/src/daemon/mod.rs:1756`), so
  the whole Kiri engine is not a rootless host replacement.
- `kiri-image` has `publish = false` and version `0.0.0`; pin a commit or vendor
  it, and check Apache-2.0 notice obligations.

**Gate cost.** If ticket 02's keep-id probe fails, the image-source design
cannot assume cang's own keep-id namespace can own extraction, btrfs snapshots,
and the `/nix` overlay. Tickets 06 and 07, and any downstream design that cites
the namespace shape, must be rewritten around the namespace strategy the probe
finds rather than resolved against today's `buildah unshare` shape.

## Decisions so far

<!-- one line per closed ticket, gist plus link -->

- [Which host Buildah behaviours must a replacement preserve?](tickets/01-host-buildah-parity.md): the parity inventory is in notes/01-host-buildah-parity.md. Required: selection/pull/digest fields, digest-keyed btrfs cache and ownership rewrite (uid/gid 0 -> 1, /nix/store 30000/1775), root image and /nix lower/overlay behaviour, cang images list/selectors/guarded removal, and diagnostics/smoke cleanup. Buildah working containers, storage-namespace ownership, inventory rows, and rmi are implementation artifacts.

## Not yet specified

- The cache migration and refusal shape for existing Buildah-backed cache
  entries and old Buildah local image state: askable once ticket 06 fixes the
  image store and ticket 07 fixes `cang images`.
- Whether `cang images remove` needs a new digest guard or one-time cleanup
  path once Buildah inventory is gone: askable after ticket 06 and ticket 07.
- Whether `cang unshare` should also replace `podman unshare` in smoke scripts
  or only in user diagnostics: askable once ticket 04 fixes the helper and
  ticket 05 fixes the dev/test surface.
- Which release/CI checks must assert the prebuilt closure before a release, and
  whether the prebuilt's existing rpath tests change: askable once ticket 05
  settles the package surfaces.

## Out of scope

- Removing or changing guest rootless Podman, guest Buildah, the guest image's
  Podman/Docker wrappers, or guest container storage (`nix/image/layers.nix`,
  `crates/cang-guest-init/src/guest_init/components/podman/`): bob's
  2026-12-27 decision keeps guest container tooling, and `GLOSSARY.md`'s
  **guest container tooling** places it outside the host ban.
- Keeping Buildah as an optional host runtime backend or hidden fallback: the
  decision is to remove Buildah from the host distribution and host runtime.
- Replacing guest rootless Podman with Kiri or another engine.
- Rewriting historical wayfinder tickets and notes that mention
  `podman unshare` as evidence: they are decision records, not user
  instructions; only current user docs, errors, ADRs, and design notes are
  rewritten.
- [What does `kiri-image` cover, and what would adopting it cost?](tickets/03-kiri-image-evaluation.md): upstream commit 3d37e029 is an Apache-2.0, unpublished library with registry pull/push, auth/mirrors, verified redb blob store, zstd/gzip, Docker/OCI archive import/export, and OCI config; it has no rootfs extractor (private in kiri-init), no btrfs/ownership/overlay code, and Buildah image IDs do not map. Recommendation: hybrid use for registry/import plus cang-owned extraction and cache, pinned/vendored.
- [Can cang extract an OCI rootfs and compose the host path in its keep-id namespace without Buildah?](tickets/02-keep-id-rootfs-probe.md): gate passed on the host btrfs mount. Exact keep-id flags give full namespace capabilities; btrfs create/snapshot/delete, whiteout char 0:0, user.overlay.opaque, security.capability, ownership rewrite (0:0, 1:1, /nix/store 0:30000), and overlay mount with userxattr work; trusted.* and arbitrary device mknod fail with EPERM as expected. Extraction must use user.overlay.opaque, filter trusted.*, and skip non-FIFO devices.
- [What exact `cang unshare` contract replaces `podman unshare`?](tickets/04-cang-unshare-contract.md): top-level public `cang unshare -- <command> [args...]`, no shell; reuse exact KeepIdLauncher flags; direct exec inheriting cwd/env/stdio/tty, forward SIGINT/SIGTERM, child exit status; document in help/README/usage/security and replace all `podman unshare` instructions and errors.
- [Which flake and dev-tool surfaces keep a Buildah or Podman name?](tickets/05-flake-surface-decisions.md): remove `.#podman` and both Buildah/Podman from the devShell; convert all host smoke scripts to cang-native image import and `cang unshare`; prove `.#cang`/`.#cang-rust` closures clean, `nix develop` lacks both commands, smoke runs without them, docs drop `.#podman`, guest `.#container` unchanged.
- [Which host image-source implementation and cache contract replaces Buildah?](tickets/06-host-image-source-choice.md): pin `kiri-image` at commit 3d37e029 with Apache-2.0 notice; adapt Kiri `untar_in` rules into cang-owned extraction (whiteout char 0:0, user.overlay.opaque, filter trusted.*, keep user.*/security.capability, skip non-FIFO devices on EPERM, ownership and /nix/store rewrite); keep existing btrfs-snapshots digest cache and add a shared kiri-image Store; run extraction/ownership/btrfs/overlay in keep-id namespace; drop image_id/image_local_digest and rename Buildah profile keys; remove RuntimeTool::Buildah.
