# guest-root arms

Acceptance arms for serving cang's guest root from a **read-only btrfs image on
virtio-blk**, composed by libkrun's init as overlayfs over a `--mem`-capped
tmpfs, with the bootstrap root re-exposed as a rendezvous share. The design is
`docs/wayfinder/guest-root-on-blk/`; the arm table, the scored keys, the refusal
list and what stays unproven are
`docs/wayfinder/guest-root-on-blk/notes/08-acceptance-arms.md`.

The block root is implemented on `proto/root-blk` (fork + worktree) and the arms
pass against it: 38 checks and 3 records in `notes/13`, 5 more in the `session`
arm.

**Launch surface (step A): the block root is the default.** A launch builds the
farm image itself, keyed by the image digest, and attaches it; there is no flag
that names an image and no environment seam. `--no-block-root` is the only
spelling of the decision, and it is what produces this tool's virtio-fs
*control*: the block shape passes no flag, the control passes the opt-out. The
archived `--surface env` path (`CANG_PROTO_ROOT_IMAGE`) is gone with the seam -
`--surface` no longer exists. The preflight requires the binary under test to
advertise `--no-block-root`, because a control that silently booted the block
root would be no control at all.

`--root-image` is therefore no longer what a launch attaches; it is the
campaign's *reference* copy of the farm (the label, the entry count and the
before/after stat), which is what `--root-image-label`, `--root-image-id` and
`--expect-root-entries` score against. Take one from a previous campaign's state
root (`<arm>/state/cang/microvm/images/btrfs-snapshots/root-images/<digest>.raw`).

```
run-arms.sh      one script: preflight, launches, scoring (in that order)
score.py         scoring only, from the campaign's files (offline-testable)
guest/rootprobe.py  the in-guest probe; prints RESULT key=value, nothing else
refusals.tsv     the refusal lexicon: one case per arm, one regexp each
fixtures/make_campaign.py  synthetic campaigns for the scorer's self-test
selftest.sh      syntax, plan, every refusal path, and the scorer's mutations
```

## Run it

Every artifact is a required, absolute argument; a missing one is a named
`REFUSE` line with exit 3, never a fallback.

```sh
camp=/home/dev/disp/rootblk-$(date -u +%Y%m%dT%H%M%SZ)/arms
nix develop /home/dev/cang/cang-rootblk --command \
  tools/guest-root-arms/run-arms.sh \
    --cang /path/to/cang \
    --image localhost/cang:latest \
    --storage-conf /path/to/storage.conf \
    --out-dir "$camp/run1" \
    --root-image /path/to/root-farm.raw \
    --root-image-label CANG_ROOT \
    --root-image-id <image digest key, sha256-...> \
    --expect-root-entries 4580 \
    --rendezvous-path /cang-share \
    --min-walk-ratio 2.0 \
    --mem 4 \
    --arms boot,compose,confined,copyup,compare,refusals
```

The `session` arm scores a task that is **already running** (it never launches):
start a block-root task with the campaign's own `config`/`state` directories, find
its handle with `cang ls`, and pass it. The handle (`cang-<pid>`) is what both
`cang exec` and `cang attach` resolve - the state directory's name is not.

```sh
--arms session --task cang-1234567 --with-attach
```

`--print-plan` prints every arm, launch, argv shape, RESULT key, scored row and
refusal case without touching anything; `--dry-run` runs the whole preflight and
writes `plan.txt` into the campaign directory, then stops.

Three refusal cases have no caller-supplied input left to be wrong about, so the
`refusals` arm damages cang's **own** cached image under its arm state root, and
one launch (`ref-prep`) exists only to populate that cache: `missing` makes the
cache directory unwritable so the image cannot be built, `corrupt` blanks the
cached superblock while keeping its magic, `degenerate` replaces the cached image
with `--empty-root-image`, and `nonbtrfs` is unchanged.

## Campaign discipline

- `--out-dir` must be on **btrfs** (cang's only task-rootfs backend is
  `btrfs-snapshot`), and each arm gets its own state root, config dir and launch
  dir under it, so the per-workspace "one task" gate never blocks an arm.
- One campaign directory per attempt: a half-written state root is not reusable,
  and reclaiming one is `podman unshare rm -rf <out-dir>/arms/<arm>` (a rootless
  btrfs graphroot's layer subvolumes are read-only, so plain `rm -rf` leaves the
  directory and the next run dies "file exists").
- Consoles, argv, host records and the image's own identity live under
  `<out-dir>/launches/<label>/`; scoring reads only those files, so a campaign
  can be re-scored and its evidence audited without the VM.
