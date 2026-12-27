---
label: wayfinder:grilling
title: Which flake and dev-tool surfaces keep a Buildah or Podman name?
status: resolved
blocked_by: []
claimed_by: "pi (2026-12-27)"
---

## Question

Decide the host packaging and development surface before implementation. Facts to
weigh:

- `.#cang` and `.#cang-rust` symlink `${pkgs.buildah}/bin/buildah` into
  `libexec/cang-helpers` (`nix/pkgs/cang-prebuilt.nix:89,148`,
  `nix/pkgs/cang-rust.nix:170`); those symlinks must go with the host runtime
  removal.
- `flake.nix:396` re-exports `podman = pkgs.podman` for downstream flakes
  (`docs/build.md:251`), while `nix/shell/devshell.nix:49,58` includes
  `pkgs.buildah` and `pkgs.podman`. The guest image separately includes Podman
  (`nix/image/layers.nix:134-169`) and is out of scope.
- Smoke scripts use host Podman/Buildah (`tools/nix-lower-cang-smoke/nix-lower-smoke.sh:131-143`;
  `tools/workspace-relay-cang-smoke/workspace-relay-smoke.sh:114-154`).

Decide each surface explicitly: keep or remove `.#podman`; keep or remove
`pkgs.buildah`/`pkgs.podman` from the devShell; which build/test workflows still
need a container tool on the developer machine (for example building the guest
image, or running host smoke tests); what replaces Podman in host smoke loads
(a cang-native import command, a raw `skopeo`/`nix` path, or a separate dev-only
tool); and whether `cang --help`/docs/`README.md` prerequisite lists change.
Ticket 07 will settle the `cang images` and smoke-script mechanics after the
image-source choice; this ticket settles which surfaces are in or out and the
compatibility promise for `.#podman`. Record the decision here; do not edit the
flake.

## Answer

Settled with bob on 2026-12-27:

- **Flake output:** remove `.#podman` from `flake.nix` and update
  `docs/build.md` so downstream flakes use nixpkgs directly. The guest image
  keeps its own `pkgs.podman`/`pkgs.buildah` inputs in `nix/image/layers.nix`.
- **DevShell:** remove `pkgs.buildah` and `pkgs.podman` from
  `nix/shell/devshell.nix`. A developer who wants Podman for manual guest
  inspection gets it ad hoc, not from the cang devShell.
- **Host smoke/test scripts:** convert every host smoke script to cang-native
  mechanisms: new image import/inspect surface for guest image loading (ticket
  07), and `cang unshare` for reclaim/re-entry. No host smoke script requires
  Podman or Buildah. Update prerequisites and remediation text.
- **Acceptance:** prove `nix path-info -R .#cang` and `.#cang-rust` contain no
  buildah or podman; `nix develop --command command -v buildah podman` fails;
  host smoke scripts run without them on PATH; `docs/build.md` no longer
  advertises `.#podman` or host Buildah prerequisites. The guest `.#container`
  still builds and contains its Podman tooling.

Ticket 07 owns the exact image-import command and smoke-script mechanics.
