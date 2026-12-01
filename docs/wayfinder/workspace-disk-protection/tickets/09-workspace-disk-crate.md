---
label: wayfinder:task
title: Extract the workspace disk into a `cang-workspace-disk` crate
status: closed
blocked_by: ["01-where-the-namespace-boundary-goes", "03-what-the-path-contract-becomes"]
claimed_by: "pi (2026-12-01)"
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

## Resolution (2026-12-01)

`crates/cang-workspace-disk` exists, and the workspace disk's behaviour moved into
it. cang keeps two thin adapters, so no call site in the tree changed shape.

### What moved

- `raw_btrfs`: `RawDiskSpec`, `RawBtrfsDisk`/`RawBtrfsDiskStatus`, the
  `RawImageCommandRunner` trait, `prepare_with_runner`,
  `prepare_path_with_runner`, `validate_existing`, `extend_file`,
  `grow_existing_with_runner`, `recreate_with_runner`,
  `inspect_existing_regular_file`, `raw_disk_path`, and `test_support::FakeRunner`;
- `workspace`: `ID`, `LABEL`, `ID_ENV`, `LABEL_ENV`, `DEFAULT_SIZE_BYTES`,
  `DEFAULT_SIZE_HINT`, `SPEC`, `canonical_disk_path`, `WorkspaceDisk`,
  `WorkspaceDiskStatus`, `Backing`, `WorkspaceRequest`, `AutoGrowDecision`,
  `plan_auto_grow`, `grow_existing_at_least_with_runner`, `prepare_with_runner`,
  `size_for`, `block_device_size_for_cli`, `DeviceAction`, `plan_device`,
  `validate_existing_with_runner`, `env_pairs`, and the sizing helpers.
- Dependencies: `anyhow` and `libc` (the `BLKGETSIZE64` ioctl); dev-only
  `tempfile`.

### The boundary, and the ticket's three questions

1. **The namespace seam is a trait in the crate, implemented in cang** - which is
   what `RawImageCommandRunner` already was. It moved unchanged and
   `HostRawImageCommandRunner` stayed, so `04` adds a *second* implementation (the
   one that wraps an operation in `namespace::wrap`) beside it. `namespace.rs` and
   `KeepIdLauncher` do not move, and the dependency direction is cang -> crate.
   The same split `cang-rootfs` made with `RootImageBuilder` /
   `HostRootImageBuilder`.
2. **`host_tools` stays in cang.** The crate never names a program: it takes the
   trait, and the tool paths (with their `CANG_*` overrides) are the host half's
   business.
3. **What stayed**: the launch contract (`DiskAttachment`, and the launcher's own
   `config::WORKSPACE_DISK_ID`), the host command runner, and the refusals that
   name flags - CLI vocabulary, not disk facts.

### Judgement calls

- **`test_support::FakeRunner` lost its `#[cfg(test)]`.** A `cfg(test)` module is
  not compiled for a dependent crate's test build, so cang's tests could not see
  it at all (`error[E0432]: unresolved import ... test_support`). It is a plain
  `pub mod` now, documented in the crate.
- **`ID` became a literal in the crate** (`"cang-workspace"`) because `SPEC.id`
  needs it and the crate cannot name `config::WORKSPACE_DISK_ID`. cang keeps that
  constant for the launcher, and a new test -
  `the_disk_id_matches_the_launch_contract` - pins the two together, because they
  are now in different crates.
- **`env_pairs` moved, `attachment` did not.** `env_pairs` is the guest contract
  (two constants); `attachment` produces `DiskAttachment`, a launch-config shape
  every device shares.
- **`ID_ENV`/`LABEL_ENV` are not re-exported** from cang's adapter: the four call
  sites that name them are tests, and they import them from the crate, which keeps
  the re-export lists warning-free under `-D warnings`.
- **A fresh worktree has no submodule checkouts.** `nix develop` failed building
  `krun-init` until `git submodule update --init deps/libkrun deps/rutabaga_gfx`
  ran in `cang-wd-protect`; the devshell compiles libkrun's own tree.

### The five wiring sites

`Cargo.toml` `members` and `default-members` and
`[workspace.dependencies]`; `crates/cang/Cargo.toml` `cang-workspace-disk.workspace
= true`; `.github/workflows/test.yml` `--package cang-workspace-disk` (or the
crate's tests never run in CI); `Cargo.lock` by building; and
`nix/pkgs/cang-rust.nix`'s `cargoDeps`
`sha256-AGP95CAZFEU2xXQz7+zLUQrVgRvf4IHdKmO9tzpedIU=` ->
`sha256-wn7JQyQoMjjlSIWtPxvkblHa/UZ7KvydMsW6zEFKrQQ=`, harvested from the
`hash mismatch` nix reports with an empty `hash` - `fetchCargoVendor`
byte-compares `Cargo.lock`, so a new member invalidates it with no registry crate
added.

### Gate (this worktree; `--override-input libkrun-src path:./deps/libkrun` where
nix needed it, because the lock pins the local fork)

| # | command | result |
|---|---|---|
| 1 | `cargo fmt --all -- --check` | PASS, no diff |
| 2 | `cargo clippy --all-targets --all-features -- -D warnings` | PASS; the only warning left is the pre-existing `unused import: crate::checked_arithmetic` in `deps/rutabaga_gfx`, outside the workspace members |
| 3 | `cargo test` for the seven CI packages | PASS, **1399 passed, 0 failed** |
| 4 | `cargo deny check` | advisories ok, bans ok, licenses ok, sources ok |
| 5 | `nix build .#cang` | PASS; `result/bin/cang --version` = `cang 0.27.0` |

### Counts: no test was deleted

22 test functions moved out of cang (`raw_btrfs` 4 + `workspace` 18). The crate
holds 21: the eighteenth, `env_and_attachment_name_the_disk`, asserts on
`attachment()` and stayed in cang beside its adapter. cang's lib went 819 -> 799
(-22 moved, +1 moved back, +1 new ID pin). Unchanged: `cang-guest-init` 444,
`cang-attach-protocol` 39, `cang-exec-protocol` 7, `cang-rootfs` 22,
`cang-repository-tests` 67.

### What this unblocks

`04` is now blocked only by nothing: the seam, the path contract's `WorkspaceDisk`
shape and the fake runner all live in the crate, so the namespace-wrapping runner
is added there and the crate's tests drive it through `FakeRunner`.
