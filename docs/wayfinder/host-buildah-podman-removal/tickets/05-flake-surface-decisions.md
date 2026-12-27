---
label: wayfinder:grilling
title: Which flake and dev-tool surfaces keep a Buildah or Podman name?
status: open
blocked_by: []
claimed_by:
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
