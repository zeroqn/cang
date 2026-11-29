# Refusals, and the ratio that was hiding behind a leaked variable, 2026-11-29

Two things came out of the last round of `arms/run17`-`run19`, and one of them
overturns a conclusion in `notes/11`.

## The 0.96x was an artefact: the control booted the wrong shape

`run-arms.sh` exported `CANG_PROTO_ROOT_IMAGE` for a block launch and never
unset it, so the virtio-fs **control** launch inherited the seam and booted a block
root too. `compare-shapes-differ` had been reading `blk=? vf=?` (no field), and
once the probe reported the shape it said `blk=overlayfs vf=overlayfs` - both
arms the same shape, which is why the ratio was 0.96x.

With `unset CANG_PROTO_ROOT_IMAGE` on the non-block path, `arms/run19` measures:

| arm | walk of the farm's 5 133 entries |
|---|---|
| virtio-fs root | **2 213.74 ms** |
| block root (overlay) | **1 125.30 ms** |
| ratio | **1.97x** |

So the farm *does* pay for the round trip - about 2x, not "nothing", which is what
`notes/11` concluded from the broken control. `notes/11`'s claim that only the
store benefits is withdrawn; the store is simply where the volume is.

The row is still a `RECORD` rather than a gate, and for the right reason: the
farm's absolute cost is ~1-2 s, while the store's walk (`notes/01`) is 5-9 s on
the same shape difference, so the ratio is a transport fact, not an acceptance
threshold.

## Refusals: two of four implemented, by name

- **missing** - `refusal-missing` passes: `cang` refuses before any VM exists with
  `root image '<path>' does not exist or cannot be read`.
- **degenerate** - passes from the fork's init: `the root image has no /bin and no
  /nix, so it cannot be a guest root`.
- **corrupt** - `rc=1` and nothing boots, but the message does not match: the
  fixture still carries a valid superblock magic, so the plan-time check passes and
  the failure comes later, from the guest's mount. A second check (a superblock
  whose `total_bytes` is smaller than the file, or a `btrfs check`-free tree probe)
  is what this row actually wants, and it is not written.
- **nonbtrfs** - still **boots**: `cang` has no check that the *state* root is
  btrfs, so a state directory on ext4 is accepted and would fail later inside
  `buildah unshare`. I tried the check at plan construction; it fires for every
  test plan (temp dirs are not btrfs), so it was reverted rather than bent. The
  right home is where the task rootfs is materialised, and it is not written yet.

`leaked=1 of 4` follows: the one leak is `nonbtrfs`.

## Where the effort stands

Committed: fork `8bb3eb61` (degenerate refusal), worktree `7abed6e8` (plan-time
root-image validation, the control-launch fix, the recorded ratio). The gitlink to
the fork head is still deliberately uncommitted.

Remaining before this can be called done: the state-root refusal in the
materialisation path, a stronger corrupt-image check, `session` arm (exec/attach
through a block root), and a decision on whether `--root-image`-shaped surface is
what ships.
