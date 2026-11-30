# The `--workspace-disk` path, and the silent bug it was hiding, 2026-11-30

This was the one default path that had never been booted. It booted - and it was
wrong in the worst way: it *looked* like it worked.

## What happened

`cang --workspace-disk ws.raw` attaches the disk (vdc, 8 GiB, attached and
visible) and the guest reported:

```
/              overlayfs
/nix           virtiofs        /dev/root
/workspace     virtiofs        /dev/root     ← not the disk
~/.cargo       virtiofs
```

`cang-guest-init`'s `ensure_ready` mounts the workspace disk only
`if !is_mounted("/workspace")`. The init had just bound the share's empty
`workspace/` directory there, so the path *was* mounted, the disk mount was
skipped, and the task ran in the host-composed prepared root - a directory that is
deleted at exit. A workspace-disk launch would have lost its writes.

## The two fixes

1. **The init's bind list follows the launch.** `root_bind_targets(&mounts)` is now
   a pure function: the five paths cang's guest init validates, filtered to the
   ones this launch actually grafts, plus any other graft. `/workspace` drops out
   exactly when the launch serves it from a disk. The unit test asserts both
   shapes, which a temporary filter inside the launcher could not have had.
2. **The validation stops requiring it.** `prepared_root_targets` excluded the
   cargo home for a disk launch but still required `/workspace`; on a block root
   no host-grafted empty directory exists, so the launch was refused with
   `'/workspace' is missing; host prepared-root bind grafting failed`. The mount
   point belongs to `mount-workspace-disk`, which creates it.

The old test asserted the opposite (`prepared_root_targets(&disk).contains("/workspace")`),
and it was right for the old composition: the host grafted an empty `/workspace`
that the guest mounted over. That world no longer exists, so the test now asserts
the new intent for both paths.

## Verified

```
/              overlayfs              st_dev 34
/workspace     btrfs, /dev/vdc        st_dev 51     ← the disk, mounted
~/.cargo       btrfs                  inside that tree
/nix           overlayfs              guest-composed
/etc           20 files
write to /workspace                   OK
```

`arms/run30` on the same binary: **PASS, 38 checks, 3 records** - the fix did not
disturb the ordinary shared-workspace launch, where `/workspace` is still bound.

## The lesson worth keeping

The failure mode of a wrong bind is not an error: it is a *plausible* mount. The
guest's `is_mounted` check - a guard that made sense when the only way `/workspace`
could be mounted was the disk - silently reinterpreted a host bind as success. Any
future graft that lands on a path the guest also mounts belongs in this check's
company: the guard has to ask "is this the filesystem I expected", not "is
something mounted here".
