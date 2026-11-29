# guest-root arms

Acceptance arms for serving cang's guest root from a **read-only btrfs image on
virtio-blk**, composed by libkrun's init as overlayfs over a `--mem`-capped
tmpfs, with the bootstrap root re-exposed as a rendezvous share. The design is
`docs/wayfinder/guest-root-on-blk/`; the arm table, the scored keys, the refusal
list and what stays unproven are
`docs/wayfinder/guest-root-on-blk/notes/08-acceptance-arms.md`.

The block root is implemented on `proto/root-blk` (fork + worktree) and the arms
pass against it: 38 checks and 3 records in `notes/13`, 5 more in the `session`
arm. What is still prototype-shaped is the launch surface - the block root is
reached through `CANG_PROTO_ROOT_IMAGE`, not a `--root-image` flag.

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
    --root-image-label CANG_PROTO_ROOT \
    --root-image-id <content key> \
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
