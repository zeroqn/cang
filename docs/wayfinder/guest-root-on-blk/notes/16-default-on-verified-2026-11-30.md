# Default-on, verified live, 2026-11-30

`b191915b` (worktree `proto/root-blk`) makes the composed block root the launch
default. This note records what was verified, not what was built.

## Two live launches, shipped confinement (no `=off` flags)

| | default | `--no-block-root` |
|---|---|---|
| `/` | **overlayfs** | fuse |
| `df /` | **1 073 741 824 B** (= `--mem 4` / 4) | 161 061 273 600 B (the host fs) |
| `/etc` | complete - `passwd` **0:0 644**, plus the guest-written `hostname`/`hosts`/`resolv.conf` | complete |
| `/nix` | `store var` (bound from the share) | present |
| write to `/` | `st_dev 35`, no block device | ordinary file on the share |

So the `--mem/4` cap, the read-only lower, the rendezvous binds and the guest-side
`/etc` all work under the packaged seccomp and Landlock policies - the second of
which was the effort's open question (notes/06 predicted no policy change was
needed; that held).

## The acceptance set, with no flag at all

`arms/run28`: **PASS, 38 checks, 3 records** - `boot`, `compose`, `confined`,
`copyup`, `compare` and `refusals`, where the block arm now takes the *default*
and the virtio-fs control passes `--no-block-root`. `refusals` measures cang's own
cached image now rather than a caller-supplied file: `missing` is the build
refusal, `corrupt` a blanked superblock in the cache, `degenerate` an image with no
`/bin` and no `/nix`, `nonbtrfs` a state root on ext4 - `leaked=0 of 4`.

## What the delegation got wrong, and what that cost

The child implemented the module, the plan/CLI/config wiring and 12 unit tests,
and its own report was unusually honest about what it had not verified. Three
things it did not catch, each found by building or booting:

1. **E0583**: the new `root_image.rs` was untracked, so the flake's git-filtered
   source did not contain it. `git add -N` - the same trap as notes/03.
2. **A stale re-export**: dropping `validate_root_image` from
   `launch/config/mod.rs` broke another importer; the "unused import" warning was
   pointing at a different name in that list.
3. **`ref-prep` hung for 900 s**: a launch with `mode=none` got no command, so cang
   started an interactive shell. Fixed in the tool (`-- true`).

None of these were design problems, and all of them were invisible to `cargo
test`; the build-and-boot discipline is what caught them.

## What is still not true

- **Statuses.** With `/run` a tmpfs, `/run/cang/*.status` die with the guest until
  step B writes them through the share. The ADR now says so in its consequences.
- **`--workspace-disk` + block root was never booted** (the arms run without a
  workspace disk). The launcher still lists `/workspace` in the init's bind
  targets while the farm carries none, so this is the likeliest new-shape failure
  and it is a *default* path now, not an experiment.
- **Ownership of the farm**: measured uid `0:0` for `/etc/passwd` in the guest, so
  the storage-userns copy maps container-root to guest-root. `security.capability`
  xattrs were not checked.
- aarch64 and the `-kvm` variants were not booted; maintenance VMs still build
  their own config and boot the old shape.
