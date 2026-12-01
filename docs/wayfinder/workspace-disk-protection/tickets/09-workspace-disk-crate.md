---
label: wayfinder:task
title: Extract the workspace disk into a `cang-workspace-disk` crate
status: open
blocked_by: ["01-where-the-namespace-boundary-goes", "03-what-the-path-contract-becomes"]
claimed_by: ""
---

## Question

Bob's addition (2026-12-01): the workspace disk concern stops living inside
`crates/cang` and becomes its own workspace crate, `crates/cang-workspace-disk`,
**before** `04` implements the namespace seam in it. The repo has done this once
already for a comparable concern - `cang-rootfs`, whose extraction report is in
the main checkout's `.scratch/crate-refactor-report.md` - and this map is about to
grow the same few modules: the path contract (`03`), the seam (`04`), the modes
(`02`), id adoption (`06`) and the diagnostics (`05`).

Move, and state the boundary:

- `persistent_disks/raw_btrfs.rs` - `RawDiskSpec`, `RawBtrfsDisk(Status)`,
  `RawImageCommandRunner` + `HostRawImageCommandRunner`, `prepare_with_runner`,
  `prepare_path_with_runner`, `validate_existing`, `extend_file`,
  `recreate_with_runner`, `inspect_existing_regular_file`, `raw_disk_path`, and
  the `test_support::FakeRunner` the tests drive;
- `persistent_disks/workspace.rs` - the whole workspace half: the constants
  (`ID`, `LABEL`, `ID_ENV`, `LABEL_ENV`, `DEFAULT_SIZE_BYTES`,
  `AUTO_GROW_*`), `SPEC`, `canonical_disk_path`, `WorkspaceDisk(Status)`,
  `Backing`, the auto-grow policy (`plan_auto_grow`, `AutoGrowDecision`),
  `attachment`/`env_pairs`, `block_device_size_for_cli`,
  `grow_existing_at_least_with_runner`;
- the workspace-only tests with them (the `FakeRunner` users,
  `persistent_disks/mod.rs:112`).

Decide, because the move forces the question:

1. **How the namespace seam reaches the crate** (`04`'s seam). The crate owns the
   operations, but `namespace::wrap` and `KeepIdLauncher` live in
   `cang::runtime::session::supervisor` (`maintenance/namespace.rs:20`,
   `supervisor/identity.rs`), so: does the crate take a `Command`-shaping trait the
   host implements, or do `namespace`+`identity` move as well? State the
   dependency direction; the crate must not depend on `cang`.
2. **`host_tools`**: `runtime_tool_program(RuntimeTool::MkfsBtrfs | Blkid)` is
   `cang::runtime::host_tools`, and both runners need it.
3. **What stays in `cang`**: the launch and CLI contracts - `WORKSPACE_DISK_ID`'s
   use by the launcher, the env pair names, the `cang disk resize` /
   `cang workspace serve` argument parsing, and any refusal wording that names a
   flag. This is the split `cang-rootfs` made when `ROOT_IMAGE_DISK_ID` stayed
   behind.

### Wiring, all five sites (from the `cang-rootfs` extraction)

- `Cargo.toml`: `members` and `default-members` (`:3-25`) plus
  `cang-workspace-disk = { path = "crates/cang-workspace-disk" }` in
  `[workspace.dependencies]` (`:57`);
- `crates/cang/Cargo.toml`: `cang-workspace-disk.workspace = true`;
- `.github/workflows/test.yml:28-36`: `--package cang-workspace-disk` in the
  `cargo test` list, or the crate's tests never run in CI;
- `nix/pkgs/cang-rust.nix`: the `cargoDeps` hash moves even though **no registry
  crate is added** - `fetchCargoVendor` byte-compares `Cargo.lock`, which gains a
  member;
- `Cargo.lock`, by building rather than by hand.

### Traps, both from that extraction

- `git add -N crates/cang-workspace-disk` before any `nix build`: the flake's
  source is the git tree, so an untracked crate is invisible to Nix.
- `crates/cang-repository-tests` pins literal substrings of Nix files, workflows
  and docs; sweep it for anything naming the moved modules before assuming green.
  No test may be deleted - report per-package counts before and after.

Gate: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D
warnings`, `cargo test` for the touched packages and the repository tests, and
`nix build .#cang` (which needs
`--override-input libkrun-src 'path:.../deps/libkrun'` in this checkout). The
deliverable is the move plus a green gate; `04` then implements the seam inside
the crate.
