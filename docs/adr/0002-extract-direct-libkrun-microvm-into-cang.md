# Extract direct-libkrun microvm into cang and cang-guest-init

Status: accepted

Agentbox already contains an experimental direct-libkrun `microvm` path, but the long-term owner will be separate workspace crates named `cang` and `cang-guest-init` so the microvm runtime can have a clean identity, state root, image contract, and host dependency boundary without inheriting agentbox's Podman-backed runtime selection.

`cang` will be a single-runtime CLI that launches microvm tasks directly, owns cang-namespaced runtime state with an agentbox-like config override, defaults to cang-compatible images, uses `CANG_*` runtime contracts, and is packaged as a normal dynamically linked binary. It must not depend on host Podman or Buildah; image ingestion, explicit image refresh (`--pull-latest`), and rootfs extraction are owned by cang's shared image store and layer extractor.

`cang-guest-init` will preserve the guest bootstrap role and rootless Podman preparation inside the VM, but it will use canonical cang naming and will not accept legacy `AGENTBOX_*` aliases. Existing `agentbox microvm` code stays in place until `cang` and `cang-guest-init` are complete; the first extraction slice creates compiling structure-preserving skeleton crates rather than bulk-copying a renamed runtime.

## Considered options

- Keep direct microvm as `agentbox microvm`: rejected because cang needs a clean host dependency boundary, image identity, state root, and single-runtime CLI.
- Remove `agentbox microvm` immediately: rejected because the existing path remains useful until cang is complete.
- Ban all host container tooling: this is the current contract - cang owns image ingestion, refresh, extraction, and rootfs storage without host Buildah or Podman; the guest keeps its rootless Podman tooling.
- Accept `AGENTBOX_*` aliases in cang-guest-init: rejected because the new guest contract should be canonical from the start.
- Use the shorter `cang-init` name: rejected because `cang-guest-init` mirrors `agentbox-guest-init` and makes the guest boundary explicit.
