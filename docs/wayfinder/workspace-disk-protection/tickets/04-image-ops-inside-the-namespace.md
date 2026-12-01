---
label: wayfinder:prototype
title: Run every host-side workspace image operation inside the owning namespace
status: closed
blocked_by: ["09-workspace-disk-crate"]
claimed_by: "pi (2026-12-01)"
---

## Question

Implement `01`'s seam and `03`'s contract for the workspace disk alone (bob's
scope: state-root raw disks keep their current behaviour). The work list, from
the code as it stands:

- `persistent_disks/workspace.rs:238` `prepare_with_runner` - create the
  directory (namespace-owned, mode from `02`) and the image, run `mkfs.btrfs`,
  inside the namespace;
- `raw_btrfs.rs:182` `inspect_existing_regular_file` and `:257`
  `validate_existing` - the `symlink_metadata` and `blkid` steps, wherever `02`'s
  mode decision puts them;
- `raw_btrfs.rs:148` `extend_file` - grow, driven by `cang disk resize` and by
  auto-grow. This is the only mutation after creation: cang has **no delete path**
  for a workspace image (`03`'s resolution), so no removal joins the helper.
- `maintenance/disk_resize.rs:154` `resize_workspace_image` and
  `maintenance/workspace_grow.rs:71` `auto_grow` - both must work for a directory
  the caller cannot open;
- the cleanup path at `workspace.rs:282-290` (a failed `mkfs` removes the file it
  just made) must not leave the directory in a state `02` decided is wrong.

The seam `01` chose lands in `crates/cang-workspace-disk` (`09`), so the operations
live in the crate and `cang` keeps only the CLI and launch wiring.

`03` also fixed the unit and the identity: every entry point names the
**directory** (`cang foo/bar`), the image is `<dir>/workspace.raw`, and
`WorkspaceDisk` must carry both paths so `workspace_rerun_command` and every
message can print the directory the user typed. `cang nix gc` and
`cang disk resize` validate only, so they must not create the directory.

Tests: VM-free coverage with the fake runner
(`persistent_disks/raw_btrfs.rs::test_support::FakeRunner`, used by
`persistent_disks/mod.rs:112`), plus one real host arm that asserts the created
directory's owner is the *subuid* and that `rm -rf` of its parent fails while the
image is intact - both read from inside the namespace, because a caller-side
`test -e` answers false either way. State which operations still run in the plain
CLI and why that is safe.

## Resolution (2026-12-01) - the prototype is built, armed, and green

Ticket `01`'s seam and ticket `03`'s contract are both in, for the workspace disk
alone. Everything below is in this worktree's tree; `notes/03` and
`notes/arm-namespace-seam.sh` are the arm.

### The crate now implements the directory contract

- `IMAGE_FILE_NAME = "workspace.raw"` and `image_path(unit)`;
- `WorkspaceDisk` carries **both** paths - `unit` (the directory the caller named)
  and `path` (the image) - so no caller re-derives one from the other;
- `prepare_with_runner(unit, ...)` settles the **directory first**
  (`prepare_unit_dir`), then creates or validates the image inside it. Three
  refusals, each actionable: a symlink; a regular file (the move recipe, with the
  new directory name derived from the file's stem); an existing directory owned by
  a different id than the process writes as (the `podman unshare chown -R 1:1`
  hint). The owner check is `metadata.uid() == getuid()`, which is right on both
  sides of the seam: inside the namespace the owner reads as 0, outside it the
  caller's own uid.
- `validate_existing_with_runner` and `grow_existing_at_least_with_runner` settle
  the directory **without creating it** (`unit_dir(unit, false)`), so `cang nix gc`
  and `cang disk resize` still refuse a missing disk instead of making one.
- The directory is created `0755` (`UNIT_DIR_MODE`), documented as ticket `02`'s
  decision to keep or change.
- Crate tests: 24 (was 21). The old `refuses_a_directory_and_a_symlink` split into
  `an_empty_existing_directory_is_accepted_and_filled`,
  `refuses_a_regular_file_with_the_move_recipe` (asserts the recipe text **and**
  that the image it was pointed at is untouched) and
  `refuses_a_symlink_to_a_directory`, plus a pin of `image_path`.

### The seam

`persistent_disks/workspace.rs` (333 lines) adds:

- `prepare(path, request)` / `grow(path, target)` build
  `<cang> internal workspace-disk-op <prepare|grow> <path> [args]`, run it through
  `namespace::wrap` - one exec per operation, `--user --mount --fork --kill-child
  --propagation private --map-users/--map-groups ... --setuid 0 --keep-caps` - and
  read back one line, `workspace-disk <created|reused> <bytes>`;
- block devices never cross the seam, decided by
  `symlink_metadata().file_type().is_block_device()` (no open, so it cannot fail on
  an unreadable image): a device's owner is not in the mapping, and cang only
  attaches one;
- the child (`run_internal`) runs the crate directly, as whatever id the parent
  wrapped it into, and fails closed with its own message, which the parent re-emits
  under the path the user typed;
- `session::run_internal` dispatches the new `internal` argument beside the
  supervisor's and the rootfs's; `namespace::wrap` widened from `pub(super)` to
  `pub(crate)`, and its module doc now says *two* things are wrapped.

Call sites moved: the launch's prepare (`session/mod.rs`), auto-grow
(`workspace_grow.rs`), `cang disk resize` (`disk_resize.rs`, whose rerun hint now
prints the directory), `workspace_seed::image_bytes` (a directory with no image in
it is the ordinary pre-launch state now, so the "neither a file nor a block device"
refusal went), and the CLI help for `--workspace-disk`, its positional, and
`workspace serve|init`.

Still in the plain CLI, and why: `symlink_metadata`, `blkid` and the size stats -
all reads, all valid at `0755`; `nix gc` / `disk resize` validation; block devices.
If `02` picks an unreadable directory, those reads join the helper, which is a
small change because the child already exists.

### The arm (`notes/03`)

Two arms and a control, all on this host:

| arm | result |
|---|---|
| child, `internal ... prepare` in the keep-id namespace | directory and image both `165536:165536`, image btrfs, caller cannot create inside |
| child, `rm -rf` of the tree above | exit **1**, `Permission denied` on the image, image intact when checked from inside the namespace |
| child, second run | `workspace-disk reused 268435456` |
| **real CLI**, `cang --workspace-disk work --workspace-size 256M -- true` | `work` and `work/workspace.raw` both `165536:165536`; `rm -rf` of the root exits **1** |
| control: `mkfs` fails (32 MiB < btrfs's 109 MiB minimum) | image removed, directory left **empty**, and an empty directory is removable (`rm -rf` exits 0) - ticket `02`'s hole, measured |
| reclaim | `podman unshare rm -rf` |

The real-CLI arm's launch failed *after* the disk was prepared (the guest's
magic-context seed overflows a 256 MiB image); a launch that completes belongs to
`07`. The owner refusal was exercised too: `cang --workspace-disk /tmp/x` names
both ids and the chown remedy.

### Gate

| # | command | result |
|---|---|---|
| 1 | `cargo fmt --all -- --check` | PASS |
| 2 | `cargo clippy --all-targets --all-features -- -D warnings` | PASS (only the pre-existing `rutabaga_gfx` warning) |
| 3 | `cargo test` for the seven CI packages | PASS, **1406 passed, 0 failed** |
| 4 | `cargo deny check` | advisories, bans, licenses, sources ok |
| 5 | `nix build .#cang` | PASS; `cang 0.27.0` |

Counts: crate 24 (was 21), `cang` lib 803 (was 799). No test deleted.

### What is left for the other tickets

- `02` owns the mode (and whether the empty-directory hole needs code at all - the
  control above is its evidence).
- `05` owns the diagnostics: the `truncate -s` advice in the grow refusal is dead
  once the image is not the caller's, and the CLI's `--workspace-disk` help now
  says "directory" but the docs (`README.md`, `docs/usage.md`) still spell
  `work.raw`.
- `06` owns adoption: the refusal already names both ids and the remedy.
- `07` boots a launch that completes, with the relay mount, against a directory it
  then fails to delete.
