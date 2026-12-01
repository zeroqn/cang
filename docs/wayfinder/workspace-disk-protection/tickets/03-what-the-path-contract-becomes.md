---
label: wayfinder:grilling
title: What is the `--workspace-disk` path contract once a directory is the unit?
status: open
blocked_by: ["01-where-the-namespace-boundary-goes"]
claimed_by: ""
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
