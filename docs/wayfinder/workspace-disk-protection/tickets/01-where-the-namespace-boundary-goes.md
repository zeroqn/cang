---
label: wayfinder:grilling
title: Where does the namespace boundary go - the whole CLI, or one image-operation helper?
status: open
blocked_by: []
claimed_by: ""
---

## Question

The image must be created, probed, grown and deleted by a process running inside
the keep-id namespace, because only there is the caller inner 0 = the subuid that
owns the directory. Today the only wrapped entry points are VM launches
(`runtime/maintenance/namespace.rs:20` `wrap`), and every image operation runs in
the plain CLI:

- create + `mkfs.btrfs`: `persistent_disks/raw_btrfs.rs:211`
  `prepare_path_with_runner` (`:226` `File::create_new`, `:169` `mkfs_btrfs`);
- probe: `:257` `validate_existing` -> `HostRawImageCommandRunner::probe_fs_type`;
- size/existence: `:182` `inspect_existing_regular_file`;
- grow: `:148` `extend_file` (`set_len`), driven by `cang disk resize`
  (`maintenance/disk_resize.rs:154`) and auto-grow (`session/mod.rs:299` ->
  `maintenance/workspace_grow.rs:71`);
- delete: `:164` `recreate_with_runner` (`:171` `fs::remove_file`, `reset
  --force`), plus the `mkfs` failure cleanup at `:244`.

Decide the seam, with the cost of each stated:

1. **Re-exec the whole CLI into the namespace** (what `namespace::wrap` does for
   the VM step) when `--workspace-disk` names an image. One place to change, but
   every file that CLI process creates - the state root's per-task directory,
   logs, the buildah staging tree, `--preserve-debug` copies - becomes subuid-owned
   and invisible to the caller. Say whether that is acceptable, and which of those
   paths would break.
2. **A narrow helper**: one seam per operation, each an `unshare` exec (or one
   long-lived namespace child with a pipe). The CLI stays the user, everything
   else keeps its ownership. Say how the seam is expressed (a trait beside
   `RawImageCommandRunner`, a wrapper that runs `unshare --map-users ... --
   <self> internal ...`) and where the child is spawned.
3. **Something in between**: wrap only the mutating calls (create, grow, delete)
   and let reads (`stat`, `blkid`) run where the modes allow. This depends on the
   mode decision in `02` and must not be assumed here.

Also settle: how a failure inside the namespace surfaces (exit code + stderr
still name the image path for the user), and whether the same seam must serve a
block device target (`--workspace-disk /dev/sdX`, which is accepted today and has
its own branch at `disk_resize.rs:165`).
