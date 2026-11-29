# The first implementation attempt, 2026-11-29

Bob authorized implementation after the design was decided. This is what was
written, what was proven, and the one blocker that stopped the live proof.

## What exists now (worktree `proto/root-blk`)

- **The fork composes the overlay** (`deps/libkrun`, uncommitted): when
  `KRUN_BLOCK_ROOT_UPPER_MIB` is set, `mount_block_root_device()` mounts the device
  read-only at `/lower`, one tmpfs at `/upper` (`mode=0755,size=<mib>M`), creates
  `upper/` and `work/` inside it, composes the overlay at `/newroot` with
  `redirect_dir=on`, bind-mounts the bootstrap root at `/newroot/.cang-host`, then
  `MS_MOVE`s, chroots, re-runs `mount_filesystems()` and binds every target named by
  `KRUN_BLOCK_ROOT_BIND` from `/.cang-host<target>` - failing the boot by name when a
  target has no directory in the share. `set_root_overlay(upper_mib, bind_targets)`
  is the builder method that emits both variables.
- **cang drives it** (`8b308849`): `LibkrunApi::init_builder_root_disk` and
  `init_builder_root_overlay`, the fake API recording both, and a launcher branch
  that finds the root image by disk id, derives the guest device from the disk's
  attachment position (virtio-blk letters are positional), sets the tmpfs to
  `ram_mib / 4`, and passes `cang-guest-init`'s five validated paths plus every
  mount the launch still serves from the host.
- **A block-root launch's workdir is `/`**: the farm carries no `/workspace`, and
  `chdir` into a missing directory killed the guest before the payload ran (an
  earlier iteration died exactly there).

## What is proven, and what is not

`cargo check`/`clippy -D warnings` pass in the worktree; `cargo check` passes for
the fork's `krun-init` and `krun-init-blob`; the cang-side build succeeds with
`--override-input libkrun-src path:…/deps/libkrun`.

**The live boot still runs the unpatched pivot.** Five runs (`arms/run2`–`run7`)
each booted and each failed *inside the guest*: first `chdir to /workspace failed`
(a missing workdir), then `cang prepared-root path '/workspace' is missing`, then
`'/home/dev/.pi' is missing`. Those are the unpatched behaviours - the image
mounted directly, no overlay, no rendezvous binds - and the conclusive check is
that **no `krun-init` blob in the store contains the new code's messages**
(`strings … | grep 'the launch asked for'` → 0 for every
`krun-init-static-*` output and for the embedded copy in the cang binary), while
the *grafted source* the cang build compiles does contain them
(`/nix/store/rjp9inmjkbhwagvf8p9vnim71vd6w7a6-cang-workspace-source/deps/libkrun/init/init-binary/src/fs.rs`).

So the remaining problem is **packaging, not code**: the guest init embedded in
`.#cang` comes from a source copy that predates these edits (the init-blob
derivation's `src` is `/nix/store/zhhqbnwhnmh1kmph3g7h4nk11a4n1sck-source`, whose
`init/init-binary/src/fs.rs` has none of the new code), even though the same flake
input supplies the patched crate to `cang-libkrun` - which is why the Rust side
compiles against `set_root_overlay` while the embedded init does not contain it.
Next step is to find what pins that copy (the `fetchCargoVendor` source, a filtered
copy in `nix/pkgs/libkrun-source.nix`, or the `path:` input being resolved to a
committed tree) and make the init rebuild from the patched checkout.

## What the runs cost, and what they still prove

Seven boots, each ~15-60 s, no failures of the harness itself: it captured every
console, scored every row, and its own refusals fired. Nothing in these runs
contradicts `notes/03`-`05`; they simply never reached the composed design.
