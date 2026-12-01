---
label: wayfinder:grilling
title: What is the `--workspace-disk` path contract once a directory is the unit?
status: closed
blocked_by: ["01-where-the-namespace-boundary-goes"]
claimed_by: "pi (2026-12-01)"
---

## Question

Bob's answer: a directory argument names the protected unit, and a path to a
regular file is **refused**. Today the flag always names the image file
(`docs/usage.md:144-147`, `cang ./work.raw`), so this is a breaking change and
the refusal is part of the contract. Settle, concretely:

1. **What a directory means**: `cang foo/bar` where `bar` does not exist -> cang
   creates it inside the namespace (owner = subuid, mode from `02`) and puts the
   image inside under a fixed name. Decide that name and whether it is visible
   anywhere (diagnostics, `cang disk resize` output, the auto-grow line).
2. **A directory that already exists** and is owned by the caller: refuse (and
   with what hint - `podman unshare chown`?), adopt it by chowning it into the
   namespace (which makes the caller's own directory invisible - the option bob
   did *not* pick for `--workspace-disk`), or accept it unprotected with a
   warning. Bob's "refuse files" answer does not settle this case.
3. **Block devices**: `--workspace-disk /dev/sdX` is accepted today
   (`docs/usage.md:353`, and the code branches on it at
   `disk_resize.rs:165` `block_device_size_for_cli`). State how a device is told
   apart from a directory before any stat that will fail, and confirm the device
   path is unchanged by this contract.
4. **The refusal text** for a regular file, and what it tells the user to do -
   including the positional spelling `cang work.raw` (`docs/usage.md:228-233`),
   and whether `cang disk resize --workspace-disk work.raw` refuses with the same
   words.
5. **Identity**: `canonical_disk_path` (`persistent_disks/workspace.rs:52`) keys
   the relay's "a disk inside the launch directory would hide itself" guard and
   `session/workspace_server.rs`'s lease key. With a directory in place of a
   file, say what the identity is keyed on (the directory, the image inside it,
   or both) and how `cang workspace serve|status|stop` accept it.
6. **`reset --force`**: what it means once the unit is a directory (delete and
   recreate the image in place? remove the directory?).

## Resolution (2026-12-01)

**The directory is the unit, and the image inside it is `<dir>/workspace.raw`.**
Bob's four answers: `workspace.raw`; refuse a caller-owned directory with the
exact remedy; key identity on the directory; refuse a regular-file image with the
manual move spelled out.

### The contract

Every surface that names a workspace disk names the **directory**:

- `cang foo/bar` (the bare positional), `--workspace-disk foo/bar`,
- `cang workspace serve|init|stop|status foo/bar`,
- `cang disk resize --workspace-disk foo/bar SIZE`,
- `cang nix gc --workspace-disk foo/bar`.

`bar` is created by `04`'s helper when it is absent (owner = the caller's subuid,
mode from `02`) and holds exactly one image, `bar/workspace.raw`. An **existing
empty directory whose owner is already the mapping** is accepted - that is the
failed-`mkfs` hole from `02`, and the next launch creates the image inside it.

A **regular file** is refused, with a message that can be executed as written:

```
'work.raw' is a workspace image file, and cang now keeps the image inside a
directory it owns, so deleting the tree around it cannot delete the image.
Move it with:
  mkdir bar
  mv work.raw bar/workspace.raw
  podman unshare chown -R 1:1 bar
then launch with 'cang bar'.
```

The order is load-bearing and was verified on this host: the `mv` needs write on
`bar`, which only the caller has, so it comes **before** the chown; afterwards
`bar` and the image are `165536:165536` and the caller cannot unlink inside it
(`notes/02-path-contract-recipe-2026-12-01.md`).

A **block device** is unchanged: `block_device_size` (`workspace.rs:251`) runs
before any directory logic, `--workspace-size` stays refused with a device
(`prepare_device`, `:376`) and `--workspace-format` stays device-only
(`:254`). A **symlink** to a directory is refused for the same reason the image's
own symlink is refused today (`inspect_existing_regular_file`,
`raw_btrfs.rs:182`).

### Identity is the directory

`canonical_disk_path` (`workspace.rs:52`) keeps canonicalizing **one** path - the
unit the user typed - and the image path is derived from it afterwards, never
canonicalized independently. Two consequences, both favouring this choice:

- the relay's "the image would hide itself" guard asks the same question it asks
  today, because `<dir>/workspace.raw` is inside the launch directory exactly when
  `<dir>` is inside-or-equal-to it (`plan.rs:311` `resolve_workspace_relay`);
- the workspace server's lease (`workspace_server.rs`,
  `/tmp/cang-<uid>/workspace-server/<key>`) keeps one key per disk, so
  `cang workspace stop foo/bar` and a task launch naming `foo/bar` agree without a
  second spelling.

### What this forces on the implementation

- **`WorkspaceDisk` must carry both paths** - the unit (canonical directory) and
  the image file - so no caller re-derives one from the other.
  `workspace_rerun_command` (`disk_resize.rs:197`) prints
  `cang disk resize --workspace-disk <image>` today and must print the directory
  the user typed.
- **`size_for`** (`workspace.rs:309`) keeps its three answers, keyed on the derived
  image: a device's size, the image's length, or the size a missing image would be
  created at.
- **`cang nix gc` and `cang disk resize` validate, never create**
  (`nix_gc.rs:104`, `disk_resize.rs:150`), so both must report a missing
  `<dir>/workspace.raw` as "no image here" rather than creating the directory.
- **There is no delete path to move**: cang never removes a workspace image.
  `recreate_with_runner` (`raw_btrfs.rs:164`) has exactly one caller, the
  container store (`persistent_disks/mod.rs:34`, `cang disk reset --containers
  --force`); the only removal of a workspace image is the failed-`mkfs` cleanup at
  `workspace.rs:282-290`. `04`'s work list and `02`'s question 3 were corrected
  accordingly.
- **No adopt command.** The refusal's recipe is the migration.
