---
label: wayfinder:prototype
title: Run every host-side workspace image operation inside the owning namespace
status: open
blocked_by: ["09-workspace-disk-crate"]
claimed_by: ""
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
