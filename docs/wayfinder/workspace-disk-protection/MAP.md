---
label: wayfinder:map
title: Protecting cang's workspace disk image from accidental deletion
---

## Destination

The workspace disk image **protected by default**: it lives in a directory cang
creates and owns from its keep-id user namespace (inner 0 -> the caller's subuid,
`165536` on the charting host), so a `rm -rf` in the user's shell fails at that
directory while every cang operation keeps working. Reaching the end means all of:

- **the path contract** - `--workspace-disk foo/bar` names a *directory* cang
  creates and fills; a path to a regular file is **refused** with a migration
  line; a block device stays accepted, because cang accepts one today;
- **the namespace boundary** - create, `mkfs.btrfs`, the fs probe, the size stat,
  grow and `cang disk resize` all run inside the namespace that
  owns the directory, and the code says which of them still runs in the plain CLI;
- **diagnostics** - every message that stats or opens the image from the user's
  side is re-stated so it works, or says why it cannot (`truncate -s` advice is
  dead once the user cannot open the image);
- **the limits, written down** in an ADR (`docs/adr/0011-*`): re-entry with
  `podman unshare`, host-to-host id drift, the empty-directory hole;
- **one live arm** - a boot whose image survives `rm -rf` of the launch's parent
  directory from a second shell, plus `podman unshare rm -rf` documented as the
  deliberate escape hatch, with `README.md` and `docs/usage.md` updated.

This effort carries **execution**: bob's destination answer was "spec plus ADR
and shipped default", not the wayfinder default of decisions only. The
implementation tickets below are the execution, and the map closes when the live
arm is green and the ADR is written - not when the decisions are merely recorded.

## Notes

**Domain.** The workspace image is a btrfs filesystem in a sparse host file that
the guest mounts from virtio-blk. It is created by the *plain CLI process*, as
the invoking user: `persistent_disks/raw_btrfs.rs:211` `prepare_path_with_runner`
(`:226` `File::create_new`, `:169` `mkfs_btrfs`), grown with `set_len` at `:148`
`extend_file`, deleted by `:164` `recreate_with_runner` (`:171` `fs::remove_file`),
inspected by `:182` `inspect_existing_regular_file` (`symlink_metadata`) and
`:257` `validate_existing` (`blkid -s TYPE`). The workspace's own wrapper is
`persistent_disks/workspace.rs:238` `prepare_with_runner`, called from
`runtime/session/mod.rs:458`, with auto-grow at `session/mod.rs:299` ->
`maintenance/workspace_grow.rs:71` `auto_grow`/`:83` grow, and
`maintenance/disk_resize.rs:154` `resize_workspace_image` for `cang disk resize`.
Nothing in that list is namespace-aware: the only wrapped steps are the VM
launches (`maintenance/namespace.rs:20` `wrap`, `--user --mount --fork` +
`KeepIdLauncher::namespace_args`), which is why the worker - and only the worker -
already opens the image as outer `165536`.

**The protection is the directory, not the file** (probe:
`notes/01-ownership-vs-directory-probe-2026-12-01.md`). A subuid-owned *file* in a
user-owned directory is still `rm`-able (rc=0); a subuid-owned *directory* with a
child inside survives `rm -rf` (rc=1) at mode 0700 **and** at 0755; an *empty*
subuid-owned directory is removable (rc=0); `mv` of the directory fails
(rename of a directory needs write on it), and `podman unshare rm -rf` deletes
all of it (rc=0). So the unit cang must own is a directory, it must never be
left empty, and the result is an accident barrier only.

**Destination decisions (bob, 2026-12-01):**

- *What does reaching the end look like?* - "Spec plus ADR and shipped default"
  (chosen over "spec plus ADR" and "spec, ADR and a patch").
- *Which images must the mechanism cover?* - "Workspace disk only".
- *What should `--workspace-disk foo/bar` mean?* - "Directory only, refuse
  files".
- *How far should the map go on the boundary itself?* - "Accident only".

**Reading of those decisions.**

- The map is **not plan-only**: the destination is shipped default behaviour, so
  `02`-`07` below are implementation and acceptance, and the map stays open until
  the live arm passes. No ticket may stop at a written decision.
- **Workspace disk only** is a scope boundary, not a judgement that the
  state-root raw disks (`container-store raw-disk`, `nix-lower.raw`,
  `cang-nix.raw`) are safe: they use the same `raw_btrfs` path and stay
  user-owned under this map. A mechanism that happens to be reusable is fine;
  extending it to those disks, or changing their behaviour, needs a new decision
  from bob and is fog below, not work inside a ticket.
- **Directory only, refuse files** makes a *breaking* CLI change in scope: the
  refusal message and the migration line are part of the destination, not an
  afterthought, and they must name the exact new form (`cang foo/bar` for the
  directory, `cang disk resize --workspace-disk foo/bar SIZE`). A block device is
  not a directory and is accepted today (`docs/usage.md:353`), so it must keep
  working - the contract is "no regular-file image paths", not "directories only".
- **Accident only** means the ADR must state the limit plainly and no ticket may
  try to close it: any user can re-enter the mapping, and a real boundary would
  need a separate uid for cang.

**Starting facts (verified 2026-12-01, this checkout).**

- cang's keep-id namespace maps inner 0 to the caller's **subuid**
  (`session/supervisor/identity.rs`: `namespace_args` ends `--setuid 0`, and
  `keep_id_ranges` puts the caller's own uid in an identity slot above the subuid
  range), so a file created by the worker lands on the host owned by `165536` on
  this host. `165536:65536` is `/etc/subuid` for `dev`.
- The namespace is entered per command via `unshare(1)` with `--map-users` /
  `--map-groups` (`maintenance/namespace.rs:20`), and re-entry costs one process
  exec - cheap enough to wrap individual operations, but each wrap is a visible
  seam.
- The image path is opened *by path* inside the worker (`launcher.rs` ->
  `block_device_new(&disk.path, ...)`), so a file the CLI cannot read is still
  usable by the guest; `CAP_DAC_OVERRIDE` inside the namespace covers mapped ids.
- `cang workspace serve`'s single-writer lease is a `flock` on
  `/tmp/cang-<uid>/workspace-server/<key>`, **not** on the image
  (`session/workspace_server.rs`), so it is unaffected by the ownership change.
- Block devices already have a separate branch:
  `workspace.rs` `block_device_size_for_cli` (`disk_resize.rs:165`), used by
  `cang disk resize`.

- **cang never deletes a workspace image.** `recreate_with_runner`
  (`raw_btrfs.rs:164`) has one caller - the container store's `cang disk reset
  --containers --force` (`persistent_disks/mod.rs:34`) - and the workspace's only
  removal is the failed-`mkfs` cleanup at `workspace.rs:282-290`. So the protected
  path needs create/validate/grow in the namespace, not remove.

- `getuid()` inside the keep-id namespace is **0**, not the invoking uid, so every
  path the CLI derives from it changes meaning there
  (`managed_attach_socket.rs:38-49` -> `/tmp/cang-<uid>`). That is why the seam is
  per-operation (`01`) rather than a re-exec of the launch.

**Added 2026-12-01 (bob, after charting):** the workspace disk concern leaves
`crates/cang` for its own crate, `cang-workspace-disk` (`09`), and the extraction
lands **before** the seam implementation (`04`), so the path contract and the
namespace seam are written in the crate instead of being moved twice. Scope is
unchanged: the workspace disk only.

- **The seam, as built (`04`)**: `<cang> internal workspace-disk-op
  <prepare|grow> <path> [bytes] [--format]`, run through `namespace::wrap`, one
  stdout line back (`workspace-disk <created|reused> <bytes>`). The child runs the
  crate as the id the wrapper chose; block devices never cross it.

**Standing preferences for this effort.** Consult the `wayfinder` and
`domain-modeling` skills when resolving. Every "protected" claim needs the probe
form in `notes/01-...` repeated (`rm -rf` return code **and** an existence check
made from inside the namespace, because a `test -e` from the user's shell
answers false for a file it cannot reach). No `--seccomp=off`/`--landlock=off`
shortcut for the live arm. Keep the refusal messages at the point of use
(`workspace.rs` / `cli/mod.rs`), not in a doc.

## Decisions so far

<!-- one line per closed ticket: the gist, then the link -->

- [Where does the namespace boundary go](tickets/01-where-the-namespace-boundary-goes.md)
  (2026-12-01): a per-operation helper - a new `internal` arm wrapped by
  `namespace::wrap`, one exec per mutating image operation - not a whole-CLI
  re-exec, because `getuid()` is 0 inside the namespace and every uid-keyed path,
  every directory the CLI creates and the relay mount would move to the subuid.
- [What is the `--workspace-disk` path contract once a directory is the unit?](tickets/03-what-the-path-contract-becomes.md)
  (2026-12-01): every entry point names the directory, the image is
  `<dir>/workspace.raw`, identity is the directory (the relay guard and the lease
  key), a regular file is refused with an executable move recipe, a caller-owned
  directory is refused with the `podman unshare chown -R 1:1` hint, and block
  devices are unchanged.

- [Extract the workspace disk into a `cang-workspace-disk` crate](tickets/09-workspace-disk-crate.md)
  (2026-12-01): the image mechanics and the workspace disk now live in
  `crates/cang-workspace-disk`; cang keeps a 93-line adapter (its
  `HostRawImageCommandRunner` over `host_tools`) and a 53-line one (the
  `DiskAttachment` mapping, plus a pin of the crate's `ID` against
  `config::WORKSPACE_DISK_ID`). The namespace seam is a crate trait implemented in
  cang, so `04` adds a second implementation and nothing else moves. Gate green:
  fmt, clippy, 1399 tests, `cargo deny`, `nix build .#cang`.
- [Run every host-side workspace image operation inside the owning namespace](tickets/04-image-ops-inside-the-namespace.md)
  (2026-12-01): built and armed. The crate now implements the directory contract
  (`<dir>/workspace.raw`, both paths on `WorkspaceDisk`, three refusals: a symlink,
  a regular file with the move recipe, a directory owned by another id) and cang
  runs the mutating operations as one `internal workspace-disk-op` exec through
  `namespace::wrap`. A real `cang --workspace-disk work --workspace-size 256M --
  true` launch created `work` and its image owned by `165536:165536`, and `rm -rf`
  of the root exited **1**; the control (a `mkfs` that fails) leaves an empty,
  removable directory - `02`'s hole, measured (`notes/03`).
- [Which modes do the image directory and file take, and does the empty-directory hole need code?](tickets/02-directory-and-file-modes.md)
  (2026-12-01): directory `0755`, image `0644` set explicitly. Measured (`notes/04`):
  the protection is the directory's write bit, so the mode only decides what the
  caller can read - and at `0755`/`0600` `blkid` answers "empty" for a healthy
  image, which is why the image is readable. `0750` is `0700` for any caller whose
  gid is not the mapping's. The empty-directory hole gets **no code**: it loses
  nothing and a keeper file would redefine "an empty directory is cang's to fill".
- [Which diagnostics and refusals survive the image becoming owner-only?](tickets/05-diagnostics-and-refusals.md)
  (2026-12-01): the dead advice is replaced by a cang-native action
  (`cang disk resize --workspace-disk <dir>`) or the documented reclaim
  (`podman unshare rm -rf <dir>`); a size read-out now keys on `ENOENT`/`ENOTDIR`
  and surfaces anything else, so an unreachable image is never called missing; and
  `workspace_grow`'s report was fixed to read the *image's* length instead of the
  directory's 4096. `cang workspace reclaim` is ruled out.
- [What happens when the owning id drifts](tickets/06-id-drift-and-adoption.md)
  (2026-12-01): the child classifies the directory's owner against `/proc/self/uid_map`
  and refuses per case - a subordinate id gets `podman unshare chown -R 1:1 <dir>`
  (armed live), an id this machine cannot see (it reads as the overflow `65534`) gets
  `sudo chown -R <subuid-start>:<subgid-start> <dir>`, and the caller's own uid is
  left to the crate's rule. No subordinate range at all fails with a disk-shaped
  message naming `/etc/subuid`. The image is host-local: the move recipe is
  `podman unshare cp -a`, and `cang disk export` stays fog.
- [Live arm proving `rm -rf` fails, and the docs it proves](tickets/07-live-arm-and-docs.md)
  (2026-12-01): armed row by row from a real boot (`/workspace` on `/dev/vdc` btrfs,
  exit 0). The image and its directory are `165536:165536` with no `mkdir` or `chown`
  in cang, `rm -rf` of the launch root exits **1** and the image is intact from
  inside the namespace, `cang disk resize <dir> 12G` grows it through the seam, the
  serve lease refuses a second server by name, and the relay mount is the caller's
  (`user_id=1000`). Docs rewritten to the directory form in `README.md`,
  `docs/usage.md`, `docs/images-and-storage.md` and `docs/security.md` (which now
  states the limit). Auto-grow was the one row left unarmed; arming it found a real
  regression (its entry gate still tested `is_file()` on the directory, so it had
  been silently dead since `04`), which is fixed and guarded, and the decision now
  fires from a real marker - the grow half needs 36 GiB of host headroom this machine
  does not have.
- [Write the spec and ADR 0011](tickets/08-spec-and-adr.md)
  (2026-12-01): `docs/adr/0011-workspace-disk-in-a-directory-cang-owns.md` (decision,
  the three rejected alternatives, the limits, the consequences for scripted
  `work.raw` invocations, and its evidence), plus
  `docs/design/2026-12-01-cang-workspace-disk-directory-design.md` (the path
  contract, the errno rules, which operations run inside the namespace, the modes, the
  drift verdicts). `docs/usage.md` points at both; `docs/security.md` carries the
  limit.

## Not yet specified

Nothing: every question this effort raised is either a ticket that closed or a
scope boundary below. The mechanically reusable half (the namespace seam) is written
out in the design note, so the two items that once sat here - extending it to the
state-root raw disks, and an `export`/`import` pair - are scope boundaries for
bob's next decision, not fog inside this map.

## Status (2026-12-01)

Closed: 01, 02, 03, 04, 05, 06, 07, 08. **The map is complete.** The shipped
result: `--workspace-disk PATH` names a directory cang creates and owns from its
keep-id user namespace, holding one btrfs image at `PATH/workspace.raw`; a
`rm -rf` of the tree above it exits 1 and the image survives; the reclaim is
`podman unshare rm -rf PATH`; and one row (auto-grow under a real low-free-bytes
marker) is measured only by its unit test.

## Out of scope

Ruled out for this effort on 2026-12-01, by bob or by the destination's shape:

- **A real `cang:cang` owner / a service user for cang.** A genuine boundary needs
  root once (the id is not in the caller's subuid range, so `newuidmap` cannot
  grant it) and cang running as that uid, which crosses the launch directory,
  `~/.pi`, `~/.cargo` and every forwarded socket. Bob chose "accident only"; the
  ADR records the alternative and why it was not taken.
- **`chattr +i` / immutable images.** Needs `CAP_LINUX_IMMUTABLE`, i.e. root, and
  cang could not write the image while the flag is set.
- **Any claim of protection against the owner.** `podman unshare rm -rf` removes
  the protected directory; that is the documented escape hatch, not a defect.
- **A `cang workspace reclaim` verb.** Deleting a workspace disk is the accident this
  effort exists to prevent; `podman unshare rm -rf <dir>` stays the documented
  escape hatch, printed by the not-btrfs refusal (ticket `05`).
- **Extending the mechanism to the state-root raw disks and task rootfs snapshots**
  (`container-store raw-disk`, `nix-lower.raw`, `cang-nix.raw`). Bob scoped this effort
  to the workspace disk; the seam is reusable, but changing those disks is a fresh
  effort with its own decision. Bob scoped the effort to the
  workspace disk; they are fog above, not tickets here.
