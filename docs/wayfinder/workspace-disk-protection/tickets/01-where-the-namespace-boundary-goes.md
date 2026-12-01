---
label: wayfinder:grilling
title: Where does the namespace boundary go - the whole CLI, or one image-operation helper?
status: closed
blocked_by: []
claimed_by: "pi (2026-12-01)"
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

## Resolution (2026-12-01)

**A per-operation helper, not a whole-CLI re-exec** (bob's call, after the
evidence below).

The seam is the pattern this tree already uses for privileged steps: a new
`internal` subcommand dispatched at `session/mod.rs:1150` (a branch beside the
`rootfs/image_source::run_internal` fallback, whose `match` is at
`rootfs/image_source/mod.rs:774`), wrapped by `maintenance/namespace.rs:20`
`wrap` - exactly `HostMaintenanceVmRunner::command`
(`maintenance/disk_resize.rs:427-439`), which builds `<self> internal <arg>
<config-path>` and lets `wrap` add `--user --mount --fork ... --map-users`
`--map-groups --setuid 0 --keep-caps`. The CLI stays the caller; only the child
runs as the owner id.

### Why the whole CLI is rejected

1. **`getuid()` inside the namespace is 0**, not the caller's uid:
   `managed_attach_socket.rs:38-49` derives `/tmp/cang-<uid>` from it and
   `ensure_owner_only_runtime_dir` (`:60`) enforces ownership to that id, so a
   re-exec'd launch would serve its exec socket from `/tmp/cang-0` while a plain
   `cang attach` looks in `/tmp/cang-1000` - attach, `cang ps` and
   `cang workspace status` would address different directories.
2. **Everything the CLI creates becomes subuid-owned**: the state root
   (`state/mod.rs:43-49`, `$XDG_STATE_HOME/cang/<workspace>/*`), per-task
   directories and logs. The paths are stable; the owners are not, so a plain
   invocation cannot read what a wrapped one wrote - and the asymmetry is one-way,
   because the namespace side holds `CAP_DAC_OVERRIDE` over mapped ids and the
   caller never does.
3. **The relay mount would change owner**: the pump is a plain child of the CLI
   and mounts through the setuid `fusermount3` (`workspace_relay.rs:3-6`); mounted
   from inside the namespace, the host mountpoint belongs to 165536, which is the
   end of what `--workspace-relay` exists to do (the host sees the guest's tree at
   the launch directory).
4. **There is no re-entry path**: `namespace.rs:22` returns early when
   `current_uid() == 0 || in_user_namespace()`, so a re-exec'd CLI silently stops
   wrapping anything else - a design whose next privileged step has nowhere to go.

### What the helper covers, and what it does not

- **Always wrapped**: the mutating operations - create the directory and the
  image and `mkfs.btrfs` it (`raw_btrfs.rs:211`/`:226`/`:169`), grow (`:148`
  `set_len`), remove (`:164`/`:171`), and the `mkfs` failure cleanup at `:244`.
- **Wrapped only if `02` chooses an unreadable layout**:
  `inspect_existing_regular_file` (`:182`, plain `symlink_metadata`) needs
  traverse permission only, so it stays in the CLI at 0755; `probe_fs_type`
  (`:257` -> `blkid`) opens the file, so it needs the namespace whenever the file
  mode denies the caller read. `02` owns that call; this ticket does not pre-empt
  it.
- **Never wrapped**: a block device target (`--workspace-disk /dev/sdX`,
  `disk_resize.rs:165` `block_device_size_for_cli`) - there is no directory to own
  and `/dev` is not writable, so device operations keep running in the CLI.
- **One exec per operation**, not a long-lived child: operations are rare (one
  create per new image, one grow when auto-grow fires, one remove on
  `reset --force`) and an `unshare` + `<self> internal` exec is the cost the
  maintenance VM already pays per boot. `04` prices it in its arm instead of
  assuming it is free.
- **Result surfacing**: the helper prints the resulting size and
  `Created`/`Reused` on stdout, and fails with a non-zero exit and its own message
  on stderr, which the caller re-emits with the path it was given - so every
  refusal still names the path the user typed, and no message depends on the
  caller being able to `stat` the image.

### What this settles for the other tickets

- `09` moves this code into `crates/cang-workspace-disk` first, so the seam and
  the path contract are written there rather than moved twice.
- `04` implements this seam: one new `internal` arm plus a runner that wraps it,
  with `HostRawImageCommandRunner` left untouched for the state-root disks, which
  stay in the caller's uid.
- `02`'s mode decision now also decides whether the read operations join the
  helper.
- `06` inherits a requirement: the helper reports the owner it saw, so an image
  owned by an unmapped id becomes a named refusal instead of a raw `EPERM`.
