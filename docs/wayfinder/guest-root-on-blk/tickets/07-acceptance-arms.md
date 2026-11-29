---
label: wayfinder:prototype
title: Which live arms decide whether a block root ships?
status: in_progress
blocked_by: [01-pivot-vs-pid1, 02-composition-contract, 03-image-build-and-reuse, 06-confinement, 09-copy-up-and-ram-arm]
claimed_by: "proto-acceptance-arms"
---

## Question

The measured arm proves a transport difference inside one guest. Shipping needs
arms that prove the *boot*: a real pivot (or PID-1) boot, confined, with the
store and the workspace in their real places. Design that arm set as a
`tools/` script in the style of `tools/nix-lower-cang-smoke` and
`tools/root-on-blk/run-boot.sh`, and say what each arm proves:

1. **Boot identity.** The guest boots on the *overlay* whose lower is the
   read-only block image and whose upper is a tmpfs - prove it from inside, not
   from cang's log: mountinfo showing `/` as overlayfs with those two sources,
   the image's device (`/proc/cmdline` is unchanged, so the device has to come
   from `/lower`'s mount), `stat -f` on `/` reporting the overlay's fstype, and
   that a write to `/` lands in `Shmem` rather than on any disk.
2. **The composition.** Everything ticket `02-composition-contract` decided is
   present and owned correctly: `/workspace`, `/nix`, `~/.cargo`, `/etc`,
   `/run/cang/*.status`, and `cang exec` / attach working.
3. **Confinement.** With `--seccomp` and `--landlock` at their defaults (the
   measured arm turned both off), plus the disk in the worker's rules.
4. **The comparison that decides it.** Cold metadata reads of the root's own
   tree (the 12.2x the arm measured) against today, the copy-up and cap costs
   from `09-copy-up-and-ram-arm`, and the task-start cost: the image is built
   once per digest, so the per-launch cost is a lock check and a read-only
   attach, not a copy.
5. **The refusal arms.** Missing/corrupt image, image on a non-btrfs state
   root, half-migrated root - each must print a named refusal rather than boot
   something wrong.

The answer is the arm script plus its scored checks, prepared and offline-tested
if a live run is not authorized yet - and an explicit list of what remains
unproven until it is.

## Proposal (needs bob's reaction)

**Delivered: the arm script and its scored checks, offline-tested; nothing is
implemented and no VM was run.** Tool `tools/guest-root-arms/` in the
`proto/root-blk` worktree (`/home/dev/cang/cang-rootblk`, commit `4ce71b1e`): `run-arms.sh` (preflight, launches, scoring), `score.py` (scoring
from the campaign's files only), `guest/rootprobe.py` (the in-guest probe),
`refusals.tsv` (the refusal lexicon), `fixtures/make_campaign.py` +
`selftest.sh` (the offline proof). Arm table, refusal list, what stays unproven
and how to run it: `notes/08-acceptance-arms.md`.

### 1. Boot identity - proved from inside, never from cang's log

Arm `boot` (one launch, `blk-boot`) scores eight rows off the guest's own
`RESULT` lines: `/` is `overlayfs` with a `lowerdir`/`upperdir`/`workdir`; the
lower's mount is a btrfs device whose `st_dev` matches its own `/sys/block/*/dev`
entry and whose btrfs **label** is the caller's; the image is read-only by three
independent read-outs (`/sys/block/vdX/ro`, `blockdev --getro`, a refused
`remount,rw`, a refused `dd`); the upper is one tmpfs carrying **both** upperdir
and workdir at 25% of `--mem`; a 1 MiB write to `/` lands on a `st_dev` that
belongs to **no** block device while `Shmem` grows; `df /` reports the cap, not
the image; and the pivot happened - `/proc/cmdline` still says `init=/init.krun`
while `/.krun_config.json`, `/init.krun` and `/.cang_config.json` are all
unreachable. That last pair is the only shape-independent proof of a *pivot*: a
mount in front of the same tree would leave them visible.

`/proc/cmdline` cannot name the device (it is unchanged by design - the kernel
booted from the virtio-fs root), so the device comes from resolving the overlay's
`lowerdir` back to its own mount and then to `/sys/block`, which is why the probe
implements longest-prefix mount resolution rather than string matching
(`guest/rootprobe.py`, exercised on a synthetic `/proc/mounts` by `--selfcheck`).

### 2. The composition - the contract of `02`, row by row

Arm `compose` (`blk-compose`): `/workspace` present and really writable
(write/read/unlink); `/nix` present with a populated store; `~/.cargo` present
and its own mount; `/etc` a **real directory** the guest wrote (a probe file
appears in the merged view and **not** under the lower); `/run` its own tmpfs
with parsable `/run/cang/*.status` and zero failures; the rendezvous share
re-exposed at the caller's fixed in-guest path; zero bind failures; and the root
tree walking with the image's own entry count.

`cang exec`/attach are arm `session`, deliberately **not** a launch: it drives
`cang exec`/`cang attach --force` against a task the operator names (`--task`,
a refusal when absent), and its sharpest row is `session-root-is-overlay` - the
process `cang exec` starts must itself report `stat -f -c %T /` = `overlayfs`,
because reaching the guest is not the same as reaching the new root.

### 3. Confinement - defaults, and the disk in the worker's rules

Arm `confined` (`blk-confined`) launches with **no** `--seccomp` and no
`--landlock` (the measured arm turned both off), records the argv it used, and
scores: no off-flags, the root-image flag really present (non-vacuity), the boot
succeeding, and the image still read-only at the guest. `notes/04` §1.2 gives
that last row its teeth: the image file is opened at device attach, *after* the
worker's Landlock is applied, so a missing `disk_rule` dies `EACCES` inside
libkrun - a successful confined boot is evidence the rule granted the open.

### 4. The comparison that decides it

Two launches, one workload: `blk-compare` (overlay on the block image) and
`vf-compare` (today's root, no image at all - the control). Rows: both ran; the
shapes really differ (`overlayfs` vs `fuse`); **the same** `walk_dirs` string and
`walk_entries` within 0.5% in both, so the ratio is a transport ratio; the ratio
itself against a caller-supplied `--min-walk-ratio`; no per-task image copy (the
image's `ino|size|mtime` identical before and after the campaign, and no `*.raw`
under any arm's state root); and launch cost as a RECORD unless
`--max-launch-overhead-pct` is given.

The threshold is an argument, not a constant, on purpose: `notes/01`'s **12.2x**
is farm-on-virtio-fs vs btrfs-mounted-inside-one-guest, not this comparison, so
this arm is not expected to reproduce it and the tool refuses to pretend it has a
number to gate on.

Copy-up and the cap ride the *real* image in arm `copyup` rather than
`09`'s synthetic fixture: the largest farm file is 3 724 B (`notes/06` §1), and
the row that matters is `copyup_bytes == lower_big_bytes` **exactly** plus
`lower_df_unchanged=1` - whole-file copy, image untouched. The cap row repeats
`09`'s finding on the real root: `ENOSPC(28)`, `oom_kill` delta 0, recoverable,
`df /` at the cap.

### 5. The refusal arms

Four cases, `refusals.tsv`, each a launch that must exit non-zero, match its
named regexp, and never reach the probe: missing image, superblock-corrupt image
(copied and patched so the **tool's own** preflight still passes it - otherwise
the arm would test the tool), a non-btrfs state root, and a degenerate image (a
valid btrfs image with no tree, the `CANG_PROTO_FLOOR` shape of `notes/06` §3).

Three read-outs keep these honest: `local_preflight=passed` in the case's own
`stats`; no `RESULT probe_start` in the console; and `refusal-control-booted` -
a positive `blk-boot` in the same campaign. A refusal arm that passes on any
non-zero exit would pass on a typo in the image path.

**One deviation, deliberate:** the ticket's "half-migrated root" reads as a
*stale image for the current digest*, which needs a content-key channel that
`--root-image <path>` does not have. Rather than invent a channel a script
cannot test, the fourth case is the half-migrated **tree** (an image the farm was
never materialised into), and the stale-key refusal is recorded as unproven
(`notes/08` §6.3).

### Offline proof, and the bugs it found

`nix develop /home/dev/cang/cang-rootblk --command bash
tools/guest-root-arms/selftest.sh` → **SELFTEST PASS (pass=116 fail=0 skip=0)**
in six phases: syntax + the probe's parser selfcheck; the plan (112 lines, 44
scored rows, all seven arms, four refusal cases, asserted with `grep -F`); 14
refusal paths with fake inputs; `--dry-run` writing `plan.txt` and creating no
launch dir; 18 one-field campaign mutations that each must `FAIL` the *named*
row; and a real end-to-end harness run against a fake `cang` that exits 0 and
prints nothing, which must `FAIL` (a campaign cannot pass by producing no
evidence).

Two findings from building it, both recorded because they are the failure mode of
this class of tool: a `record` counter attribute shadowed the `record()` method
and crashed the scorer (`TypeError: 'int' object is not callable` - a crash, not
a FAIL row), and the probe's first mount-resolution assertion was wrong in the
obvious way (`/` contains every path, so the enclosing mount of an unmounted path
is `/`, not `None`).

### What stays unproven until a live run

The pivot composing at all; the guest's exit status once `/` is not virtio-fs
(libkrun's carrier is gated on `statfs("/")`, `notes/03` §1.3a - cang's own
carrier is what `session-exec-exit-code` tests); the stale-image refusal; every
measurement under shipped seccomp/Landlock; concurrent guests on one image;
three block devices at boot; `/run`/status ownership (`04`); and the comparison's
own numbers. Full list with citations: `notes/08` §6.

### Open for bob

1. Is `--root-image PATH` the shipped spelling (the tool's `--surface flag`
   default and its `no-root-image-surface` refusal assume it), or does the
   implementation arrive behind an env seam like `CANG_PROTO_EXTRA_DISK`, in
   which case `--surface env` is the default?
2. The refusal **names** are a contract this ticket now holds the implementation
   to (`refusals.tsv`). Is that the right place for them - or should they be a
   spec line in `docs/diagnostics` that the lexicon cites?
3. `--min-walk-ratio` is a caller argument because no defensible constant exists
   yet (§4). Do you want a number pinned now (and if so, on which comparison), or
   stay argument-driven until the first live campaign?
4. The comparison arm's launch cost is whole-launch wall time; wiring
   `cang --profile` stage windows would split snapshot/boot/attach. Worth doing
   before the first campaign, or after?
5. `session` needs `--task` because a script cannot guess a task id. A `cang ps
   --json`-ish surface would let the arm find its own task - want that on the
   list, or is naming it by hand fine for an acceptance gate?

## Review (pi, 2026-11-29)

Re-ran the offline proof on this host rather than taking the child's word:
`nix develop /home/dev/cang/cang-rootblk --command bash tools/guest-root-arms/selftest.sh`
-> **`SELFTEST PASS (pass=116 fail=0 skip=0)`**, exit 0, including the phase whose
whole point is that the scorer *can* fail - 18 one-field campaign mutations each
fail exactly the row they broke, and a campaign with no guest evidence fails.
Spot-checked two of the claims by hand: `--print-plan` names every arm, launch,
recorded artifact and RESULT key family, and dropping a required input gives
`rc=3` with `REFUSE missing-input: --mem (arm boot needs it)` - a named refusal,
not a fallback.

**Nothing live has been run, and the ticket stays open on that point.** The
sharpest unproven thing is the pivot itself: whether libkrun's init composes the
overlay at all, and whether the guest's exit status survives a non-virtiofs `/`
(libkrun's carrier is gated on `statfs("/")` - `notes/03` §1.3a - and only cang's
own carrier is exercised by the `session` arm). Those are the first two rows a
authorized live run should be read for.

## First live calibration run (2026-11-29, bob's go)

Arms `refusals,boot` on this host, five launches, campaign
`/home/dev/disp/rootblk-20261128T041752Z/arms/run1`: **`VERDICT: FAIL (12 failed, 3
passed)`** - and that is the correct result, because nothing is implemented. The
harness itself passed its own test: five real guests booted, consoles were captured
and scored, the positive control passed, and the attached image reached the guest
(`/dev/vdb: LABEL="CANG_PROTO_TREE"`).

The rows that failed are the list of what implementation must deliver:
`boot-root-is-overlay` reads `fuse` with lower/upper/work absent;
`boot-pivot-happened` still sees `/init.krun` and `/.cang_config.json`;
`boot-write-lands-in-shmem` reports `stdev=25, shmem_delta_kb=0`; `boot-df-reports-the-cap`
reports the host's 150 GiB; and `refusal-no-boot-leak` is `leaked=3 of 4` because
attaching a corrupt, non-btrfs or degenerate image is harmless today - nothing
mounts it. Those refusals go green only when the launch starts to consume the
image, so a harness that passed them now would be measuring a no-op.

The run also found one real defect in the tool, now fixed: the plan-time image
check ran `podman image exists` without the caller's `CONTAINERS_STORAGE_CONF` and
refused a loaded image as `image-not-loaded`.

**The ticket stays open** on the implementation, not on the harness: the arms are
ready and calibrated, and `notes/08` records the exact command, the campaign, and
what remains unproven (the overlay/pivot, confined flanks, and the exit-status
carrier across a non-virtiofs `/`).
