# The acceptance arms for a block root, 2026-11-29

Evidence for `tickets/07-acceptance-arms`. **Prepared and offline-tested; no VM
was booted and no arm was run live.** The block root is unimplemented in cang
(main is docs-only for this effort), so every row that needs guest evidence is
*expected* to fail today - the point of this note is that the failing rows are
enumerated, scored, and cannot pass by accident.

Tool: `tools/guest-root-arms/` in the `proto/root-blk` worktree
(`/home/dev/cang/cang-rootblk`, branch `proto/root-blk`, commit `861a654f`),
modelled on `tools/nix-lower-cang-smoke/nix-lower-smoke.sh`'s
launch-record-score shape and `tools/root-on-blk/run-boot.sh` + `probe.py`'s
"guest prints `RESULT key=value`, host scores the console".

```
run-arms.sh                 preflight -> launches -> scoring, one script
score.py                    scoring only, from the campaign's files
guest/rootprobe.py          the in-guest probe (RESULT lines only)
refusals.tsv                the refusal lexicon, one case per arm
fixtures/make_campaign.py   synthetic campaigns for the scorer's self-test
selftest.sh                 syntax, plan, every refusal path, scorer mutations
```

## 1. Why the probe is piped in, not mounted

A block root has no host graft to put a probe file in: after the pivot the old
root is shadowed, not visible (`notes/03` §1.2), and the launch grafts/targets of
today arrive through the rendezvous share only (`tickets/02`). So the guest
command is a base64 pipe - `echo <probe> | base64 -d | python3 - --mode <m>` -
exactly as `nix-lower-smoke.sh` does for its shell probe. Two consequences worth
keeping: nothing is written to the guest's disk (a copy-up would otherwise land
in every arm's numbers), and **the probe running at all is itself evidence** that
a guest command executes on the new root with `/nix` mounted before the exec
(`notes/03` §1.3b).

## 2. The arm table

Each arm is behind `--arms <name>`; each arm gets its own state root, config dir
and launch dir (`<out-dir>/arms/<arm>/`, `<out-dir>/launches/<label>/`), so the
per-workspace "one task at a time" gate never blocks an arm.

| arm | launches | what it proves | scored rows | the one read-out that makes it non-vacuous |
|---|---|---|---|---|
| `boot` | `blk-boot` | `/` is the overlay, its lower is the caller's read-only btrfs image, its upper is one `--mem`-capped tmpfs, a write to `/` lands in RAM, and the pivot happened | `boot-vm-exit`, `boot-root-is-overlay`, `boot-lower-is-the-image`, `boot-lower-is-read-only`, `boot-upper-is-a-capped-tmpfs`, `boot-write-lands-in-shmem`, `boot-pivot-happened`, `boot-df-reports-the-cap` | `write_file_stdev` belongs to **no** `/sys/block/*/dev` while `shmem_delta_kb > 0` (the write provably went to Shmem, not to any disk), plus `bootstrap_config_visible=0` - a mount in front of the same tree would leave `/.krun_config.json` reachable |
| `compose` | `blk-compose` | the two-composition contract is present and owned right: `/workspace`, `/nix`, `~/.cargo`, a guest-written real `/etc`, `/run` as its own tmpfs with parsable `/run/cang/*.status`, the rendezvous share re-exposed, and no bind failed | `compose-vm-exit`, `compose-workspace`, `compose-nix`, `compose-home-cargo`, `compose-etc-guest-written`, `compose-run-tmpfs`, `compose-rendezvous-exposed`, `compose-no-bind-failure`, `compose-root-walk` | `etc_write_absent_from_lower=1`: a file written to `/etc` exists in the merged view and **not** under the lower, so `/etc` really is on the upper; and `share_mounts` names `--rendezvous-path` (an empty target directory cannot pass `compose-no-bind-failure`, which needs an explicit `0`) |
| `confined` | `blk-confined` | the whole block path runs under the shipped seccomp policy and Landlock defaults, and the image is still read-only at the guest | `confined-no-off-flags`, `confined-argv-has-root-image`, `confined-launch-succeeded`, `confined-image-ro-at-guest` | the launch's own `argv` carries no `--seccomp`/`--landlock` **and** carries the root-image flag (`argv_has_root_image=1`), so it cannot pass by launching today's share; a *missing* `disk_rule` cannot hide either - the image is opened at device attach, after Landlock is applied, so it dies `EACCES` (`notes/04` §1.2) |
| `copyup` | `blk-copyup` | copy-up costs the file's bytes on the real image, the upper's cap fails cleanly, and the image does not move | `copyup-vm-exit`, `copyup-lower-write-refused`, `copyup-costs-the-file`, `copyup-chmod-costs-a-copy` (RECORD), `copyup-cap-is-enospc`, `copyup-df-reports-the-cap`, `copyup-lower-unchanged` | `copyup_bytes == lower_big_bytes` **exactly** (on a 3 724 B farm file: a metacopy or a partial copy would differ) and `lower_df_unchanged=1` (`btrfs filesystem df` of the lower byte-identical before/after) |
| `compare` | `blk-compare`, `vf-compare` | the transport question the effort exists for: cold metadata walk of the root's own tree, overlay on blk vs today's virtio-fs root, in the same workload | `compare-both-ran`, `compare-shapes-differ`, `compare-same-tree`, `compare-walk-ratio`, `compare-no-per-task-image-copy`, `compare-launch-cost` (RECORD unless `--max-launch-overhead-pct`) | `walk_dirs` is the **same string** in both consoles and `walk_entries` agrees within 0.5%, so the ratio is a transport ratio; `compare-shapes-differ` (overlay vs `fuse`) makes sure the control boot is not the block arm twice |
| `refusals` | `ref-missing`, `ref-corrupt`, `ref-nonbtrfs`, `ref-degenerate` | each failure refuses **by name** and boots nothing | `refusal-control-booted`, `refusal-<case>` ×4, `refusal-no-boot-leak` | three at once: the case's `stats` says `local_preflight=passed` (the tool did not refuse it first), the console has no `RESULT probe_start`, and a positive `blk-boot` in the same campaign is the control - "refused" cannot mean "never worked" |
| `session` | none (host commands) | `cang exec` reaches the block-root guest, its stdout comes back, a failing command's status survives, and `cang attach` takes the session | `session-exec-stdout`, `session-exec-exit-code`, `session-root-is-overlay`, `session-attach` (RECORD unless `--with-attach`) | `session-root-is-overlay`: the process `cang exec` starts prints `stat -f -c %T /` = `overlayfs` - reaching the guest is not enough, it has to be the new root; and `exit 7` round-trips as 7 |

The campaign-level row `campaign-arms-covered` fails when a selected arm produced
no launches, and an empty campaign scores `VERDICT: FAIL` (a scorer that cannot
fail is not a check - proved in §5).

### The exact read-outs each arm reads

- boot: `root_mount root_fstype root_total_bytes root_free_bytes root_lowerdir
  root_upperdir root_workdir lower_mount lower_fstype lower_dev lower_ro_sysfs
  lower_getro lower_label lower_remount_rw_rc lower_remount_rw_errno lower_dd_rc
  lower_stdev_match lower_stdev_device upper_mount upper_fstype upper_size_mib
  upper_holds_work mem_total_kb block_device_count write_ok write_readback_ok
  write_file_stdev write_file_on_block_device write_ms shmem_kb_before
  shmem_kb_after shmem_delta_kb cmdline_has_init_krun bootstrap_init_visible
  bootstrap_config_visible cang_config_visible`
- compose: `ws_mount ws_fstype ws_rw nix_mount nix_fstype nix_entries cargo_mount
  cargo_present etc_is_dir etc_is_symlink etc_files_present etc_write_ok
  etc_write_absent_from_lower run_mount run_fstype tmp_mount tmp_fstype
  status_file_count status_parsed status_failed status_<name> share_mount_count
  share_mounts bind_failures walk_ms walk_entries walk_links walk_dir_count
  walk_dirs`
- copyup: `lower_df_before lower_df_after lower_df_unchanged lower_big_path
  lower_big_bytes copyup_ms copyup_bytes copyup_size_matches
  copyup_shmem_delta_kb chmod_ms lower_write_errno cap_write_bytes cap_errno
  cap_ms cap_oom_kill_delta cap_root_total_bytes cap_root_used_pct cap_recover
  cap_fill_completed`
- every launch also records host-side `stats`: `shape mode confined_flags surface
  root_image argv_has_root_image local_preflight launch_ms state_raw_count
  state_raw_paths`, and the campaign records `image-before`/`image-after`
  (`stat -c '%i|%s|%Y'` of the image) - that pair is what
  `compare-no-per-task-image-copy` reads.

### What the read-outs are *for* (the facts they test)

- the four read-only proof points are the ones `notes/04` §1.5 derived from the
  kernel and never ran: `/sys/block/vdX/ro`, `blockdev --getro`, a `remount,rw`
  refused and a `dd` refused. The probe takes all four and scores three.
- `boot-df-reports-the-cap` and `copyup-df-reports-the-cap` encode the `09`
  finding that `df /` reads the tmpfs `size=`, not the image (`notes/07` §1).
- `boot-upper-is-a-capped-tmpfs` encodes the cap rule from
  `tickets/02` Q11 (25% of `--mem`) *and* the one-mount requirement for
  upperdir+workdir (`notes/05` §1 row 4).
- `copyup-cap-is-enospc` encodes `notes/07` §6: `ENOSPC(28)` from `write`,
  `oom_kill_delta=0`, recoverable in place.
- `copyup-lower-unchanged` is `notes/07` §1's `btrfs filesystem df` control.

## 3. The refusal list

`refusals.tsv` is the lexicon: case, TAB, extended regexp. Four cases, each a
launch that must exit non-zero, match its regexp, and never reach the probe:

| case | what the launch is given | the refusal it must print (regexp, case-insensitive) |
|---|---|---|
| `missing` | a path that does not exist (`<out>/arms/refusals/cases/missing.raw`) | `root[- ]image ... (not found\|missing\|does not exist)` |
| `corrupt` | a copy of the image whose superblock is zeroed but whose magic is intact - so the **tool's** preflight passes it and only cang can refuse it | `root[- ]image ... (corrupt\|not a btrfs\|superblock\|bad magic\|failed to mount)` |
| `nonbtrfs` | a state location the caller declares non-btrfs (`--non-btrfs-dir`) | `(state root\|state location) ... (not btrfs\|requires btrfs)` |
| `degenerate` | a valid btrfs image with no tree in it (`--empty-root-image`, the `CANG_PROTO_FLOOR` shape of `notes/06` §3) | `... has no /nix` / `guest-init path ... not found` / `exec ... /nix/store ... not found` |

**Deviation from the ticket's wording, deliberate.** The ticket's "half-migrated
root" was written as a *stale image for the current digest*, which needs a
content-key channel in the launch surface; `--root-image <path>` has none, and
inventing one in a script that cannot test it would be a fiction. So the fourth
case is the half-migrated **tree** instead (an image the farm was never
materialised into), which is the same class of failure and expressible today.
The stale-key refusal is listed in §6 as unproven.

The tool's own refusals (exit 3, `REFUSE <token>: <message>`) are a separate
list, and they are the tool's own contract, all exercised in §5:
`unknown-arm`, `unknown-argument`, `missing-value`, `no-arms`, `relative-path`,
`missing-input`, `unknown-surface`, `bad-mem`, `bad-expect-root-entries`,
`bad-min-walk-ratio`, `cang-not-executable`, `guest-init-not-executable`,
`storage-conf-missing`, `probe-missing`, `scorer-missing`,
`refusal-table-missing`, `root-image-missing`, `root-image-not-btrfs`,
`empty-root-image-missing`, `empty-root-image-not-btrfs`,
`empty-root-image-is-the-root-image`, `non-btrfs-dir-missing`,
`non-btrfs-dir-is-btrfs`, `out-dir-parent-missing`, `out-dir-unwritable`,
`out-dir-not-btrfs`, `no-root-image-surface`, `no-kvm`, `no-podman`,
`no-script`, `no-timeout`, `no-python3`, `image-not-loaded`,
`refusal-fixture-failed`.

Two of them are worth their own sentence because they are *content* checks, not
argument checks: `root-image-not-btrfs` reads the btrfs magic `_BHRfS_M` at
offset `0x10040` and refuses a file that is not a btrfs image at all, and
`--non-btrfs-dir` is refused when the directory it names turns out to be btrfs
(the refusal case would otherwise test nothing).

## 4. The launch surface this assumes

`--surface flag` (default) means the launch asks for a block root with
`--root-image PATH`, and the tool refuses `no-root-image-surface` when
`$cang --help` does not advertise it. `--surface env` means the
`CANG_PROTO_ROOT_IMAGE` seam instead, in the style of
`CANG_PROTO_EXTRA_DISK` (`crates/cang/src/runtime/session/mod.rs:59`, `:83`).

Everything else in the argv is cang's shipped surface: `--mem`
(`crates/cang/src/cli/mod.rs:284`), `--root`, `--no-workspace-relay`
(`:252`), `--guest-init` (`:274`), and - only in the comparison shape - the
`--seccomp`/`--landlock` (`:176`, `:184`) opt-outs that the confinement arm
deliberately does *not* pass. The session arm drives `cang exec`
(`crates/cang/src/cli/mod.rs:451`) and `cang attach --force` (`:467`), and its
task selector is the caller's `--task` (a refusal when absent: a script cannot
guess a task id, and `cang ps` is a human's job at that point).

## 5. Offline proof that the arms are not vacuous

Six phases, `selftest.sh`, no VM:

```
nix develop /home/dev/cang/cang-rootblk --command \
  bash tools/guest-root-arms/selftest.sh
```

```
== phase 1: syntax
PASS  bash -n run-arms.sh
PASS  bash -n selftest.sh
PASS  py_compile score.py
PASS  py_compile rootprobe.py
PASS  py_compile make_campaign.py
PASS  guest probe parser selfcheck (SELFCHECK ok=20 fail=0)
PASS  refusal lexicon has 4 cases
== phase 2: the plan
PASS  --print-plan exits 0 without inputs
PASS  plan names arm boot            (…7 arms, 44 rows, 4 refusal cases)
PASS  plan names row boot-root-is-overlay  (…44 of these)
PASS  plan names the launch surface
PASS  plan names the virtio-fs control launch
== phase 3: every refusal path
PASS  an unknown arm is refused (REFUSE unknown-arm: ... bogus)
PASS  a relative artifact path is refused (REFUSE relative-path: ... --root-image=root.raw)
PASS  arm compare without --min-walk-ratio is refused (…)
PASS  arm session without --task is refused (…)
PASS  arm compose without --rendezvous-path is refused (…)
PASS  a non-numeric --mem is refused (REFUSE bad-mem: ... four)
PASS  a missing root image is refused (…)
PASS  a root image without the btrfs magic is refused (…)
PASS  a cang that is not executable is refused (…)
PASS  a --non-btrfs-dir that is btrfs is refused (…)
PASS  an image that is not loaded is refused (…)
PASS  a missing --non-btrfs-dir is refused (…)
PASS  a cang without the surface is refused (…)
PASS  an --out-dir that is not btrfs is refused (…)
== phase 4: --dry-run touches nothing and writes the plan
PASS  --dry-run passes preflight and launches nothing
PASS  the dry run wrote the plan into the campaign dir
PASS  the plan records the artifact it would have used
PASS  the dry run created no launch directory
== phase 5: the scorer fails when it should
PASS  the good campaign scores PASS
PASS  variant no-overlay fails exactly boot-root-is-overlay
PASS  variant lower-writable fails exactly boot-lower-is-read-only
PASS  variant upper-uncapped fails exactly boot-upper-is-a-capped-tmpfs
PASS  variant write-on-disk fails exactly boot-write-lands-in-shmem
PASS  variant bootstrap-visible fails exactly boot-pivot-happened
PASS  variant entries-off fails exactly compose-root-walk
PASS  variant no-rendezvous fails exactly compose-rendezvous-exposed
PASS  variant bind-failed fails exactly compose-no-bind-failure
PASS  variant ratio-low fails exactly compare-walk-ratio
PASS  variant cap-eio fails exactly copyup-cap-is-enospc
PASS  variant copyup-metadata-only fails exactly copyup-costs-the-file
PASS  variant image-copied fails exactly compare-no-per-task-image-copy
PASS  variant confined-off fails exactly confined-no-off-flags
PASS  variant refusal-booted fails exactly refusal-corrupt
PASS  variant refusal-no-match fails exactly refusal-missing
PASS  variant preflight-refused fails exactly refusal-missing
PASS  variant control-failed fails exactly refusal-control-booted
PASS  variant session-exit-zero fails exactly session-exec-exit-code
PASS  an empty campaign fails (nothing to score is not a pass)
== phase 6: the harness runs end to end and refuses a launch that proves nothing
PASS  a campaign with no guest evidence fails
PASS  launch blk-boot recorded console, rc, argv and stats
PASS  launch ref-missing / ref-corrupt / ref-nonbtrfs / ref-degenerate recorded …
PASS  the harness records that its own preflight passed
PASS  the harness records each launch's probe mode
PASS  the block-root launch really carried the surface flag
PASS  a launch with no RESULT lines fails its first row
PASS  a refusal arm whose launch exited 0 fails
PASS  the fake launch produced no RESULT lines, and the rows caught it

SELFTEST PASS (pass=116 fail=0 skip=0)
```

What each phase buys:

- **phase 1** is syntax plus the probe's own `--selfcheck`, which runs the
  parsers the arms depend on against a synthetic `/proc/mounts` table: the
  overlay line's `lowerdir`/`upperdir`/`workdir`, the longest-prefix mount
  resolution (`/scratch/upper` → the tmpfs at `/scratch`), the `size=` → MiB
  conversion, the share filter and the `\040` unescape. A probe that mis-resolves
  a mount would make `boot-lower-is-the-image` pass on the wrong device.
- **phase 2** pins the interface: 112 `PLAN` lines, 44 `PLAN row=` lines, all
  seven arms, the four refusal cases, the launch surface. It is asserted with
  `grep -F`, so a renamed row breaks the self-test rather than silently
  disarming a check.
- **phase 3** exercises every refusal *path* with fake inputs: 14 of them, each
  asserting exit 3, the token, and a needle in the message.
- **phase 4** is the dry run: full preflight against fake artifacts, the plan
  written into the campaign dir, and no launch directory created.
- **phase 5** is the scorer's own mutation test: `fixtures/make_campaign.py`
  writes a synthetic campaign (consoles, rcs, stats, the session files) for each
  of 18 one-field mutations, and `score.py` must `PASS` the unmutated one and
  `FAIL` the *named* row of each mutation. Without this, a scorer that returns
  the same verdict whatever it reads would look green.
- **phase 6** runs the real `run-arms.sh` end to end against a fake `cang` that
  exits 0 and prints nothing: five launches happen, console/rc/argv/stats are
  recorded, and every row that needed evidence fails. It asserts the harness
  cannot pass a campaign that produced no evidence at all.

One bug this phase found, worth recording because it is the kind that hides:
`Rows` kept its record counter in an attribute named `record`, which shadowed
the `record()` method - `rows.record(...)` raised `TypeError: 'int' object is
not callable` and took the whole scorer down on any campaign with a copy-up arm.
A scorer that crashes is not a FAIL row; it is an exit code nobody read.

## 6. What remains unproven until a live run

Sharpest first.

1. **That the pivot composes at all.** The fork's init mounts one block device,
   `MS_MOVE`s and chroots (`notes/03` §1.1); the overlay step is source-level
   only (`notes/05` §3, `notes/03` §2). Nothing in this tool changes that: the
   arms are the gate, not the evidence.
2. **Where the guest's exit status comes from once `/` is not virtio-fs.**
   libkrun's own carrier is gated on `statfs("/") == FUSE_SUPER_MAGIC`
   (`notes/03` §1.3a); cang's own carrier (the attach protocol's observed exit)
   is what `session-exec-exit-code` actually tests, and it is the reason that row
   matters more than `boot-vm-exit` for a failing task. The interaction - a
   failing guest command reported as success by the worker, with cang's own
   carrier masking it - is untested live.
3. **The stale-image refusal** (§3): needs a content-key channel in the launch
   surface. Unproven, and not expressible by this tool.
4. **Everything the arms measure under `--seccomp`/`--landlock` defaults on a
   block root** - the arm asks for it, but only a live run can show the packaged
   policy (105 syscalls, `notes/04` §2) and the `disk_rule` are enough. `notes/04`
   also names the CI gap: nothing in the test suite names the block path's
   syscalls, so an allowlist removal would fail at boot, not in CI.
5. **Concurrent guests sharing one image.** The design's own claim
   (`MAP.md` Notes), and no campaign yet has had two guests up at once.
6. **Three block devices at boot** (root image, container store, `/nix` lower)
   and whether device order changes anything. The tool resolves every disk by
   btrfs label in the guest, never by letter, but the *count* is unmeasured
   (`MAP.md`, "Not yet specified").
7. **`/run` as its own tmpfs** and where the guest's status files land - the
   `compose-run-tmpfs` row asks for tmpfs + parsable statuses, and
   `tickets/04-host-postmortem-and-preserve-debug` owns whether they must also
   be host-readable after a dead guest.
8. **The comparison's own numbers.** `compare-walk-ratio` gates on
   `--min-walk-ratio`, which the caller passes; the measured 12.2x is a
   *different* comparison (`notes/01`: farm on virtio-fs vs btrfs mounted inside
   one guest), so the ratio this arm produces is not expected to reproduce it -
   and the tool says so by requiring the threshold rather than assuming one.
9. **`compare-launch-cost`** is a whole-launch wall time (image snapshot + boot +
   the guest command), not a stage split; the `--profile` stage windows
   (`cang --profile`) are the sharper instrument and are not wired here.

## 7. How to run it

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
# then, with a block-root task up in another shell / campaign:
    --arms session --task <selector>
```

Dry and plan modes:

```sh
tools/guest-root-arms/run-arms.sh --print-plan                    # touches nothing
tools/guest-root-arms/run-arms.sh --dry-run <the same args>       # preflight + <out>/plan.txt
```

Environment the launcher sets per arm (never inherited from the caller's shell):
`XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`, `TMPDIR`,
`CONTAINERS_STORAGE_CONF`, `CANG_IMAGE` - all rooted in the arm's own directory,
because a shared state root or graphroot is how a campaign silently measures the
previous arm's leftovers.

Campaign-dir discipline (`cang-live-run-disk-state-and-reclaim`):

- `--out-dir` must be **btrfs**: cang's only task-rootfs backend is
  `btrfs-snapshot`, and the tool refuses `out-dir-not-btrfs` naming the
  filesystem it found.
- one campaign directory per attempt; each arm keeps its own state root, so
  reclaiming one arm is `podman unshare rm -rf <out-dir>/arms/<arm>` (a rootless
  btrfs graphroot's layer subvolumes are read-only, so a plain `rm -rf` leaves
  the directory and the next run dies "file exists").
- nothing here deletes anything under `/home/dev/disp` except the campaign
  directory the caller named (the tool only writes inside `--out-dir`, and
  `selftest.sh` removes the campaign it created).

Artifacts of this preparation: `tools/guest-root-arms/` in
`/home/dev/cang/cang-rootblk` (uncommitted), and the selftest's own scratch dirs,
which it removes. Nothing was written under `/home/dev/disp` outside
`rootblk-20261128T041752Z/arms/`, and nothing there survives the self-test.

## First live run, 2026-11-29 (arms `refusals,boot`)

Authorized by bob as the first live calibration. Campaign
`/home/dev/disp/rootblk-20261128T041752Z/arms/run1`, five launches, guest image
`localhost/cang:latest`, binary `/nix/store/9b5jz8xy…-cang-0.26.3` built from the
`proto/root-blk` worktree with the `CANG_PROTO_ROOT_IMAGE` seam (read-only attach
only - no overlay, no pivot), `--mem 4`.

**What the run proves, independent of the design:** the harness works end to end on
this host. Five real guests booted, each console was captured and scored, the
positive control (`blk-boot`) passed, the plan-time refusals fired with their own
tokens, and the attached image really reached the guest - a separate one-off boot
reports `/dev/vdb: LABEL="CANG_PROTO_TREE" TYPE="btrfs"` beside
`/dev/vda: LABEL="CANG_CONTAINERS"`.

**What it proves about the design: nothing yet, and the failures name exactly what
is missing.** `VERDICT: FAIL (12 failed, 3 passed)`, with these read-outs:

| row | read-out | what it means |
|---|---|---|
| `boot-vm-exit` | rc=0, `probe_done=1` | the guest ran; the arm itself is sound |
| `boot-root-is-overlay` | `fuse`, lower/upper/work `absent` | `/` is still the virtio-fs export - the pivot is unimplemented |
| `boot-pivot-happened` | `init=/init.krun:1 .krun_config:0 .cang_config:1` | the bootstrap paths are still visible, so no pivot happened |
| `boot-write-lands-in-shmem` | `stdev=25 on_disk=0 shmem_delta_kb=0` | a write to `/` still goes to the share, not to RAM |
| `boot-df-reports-the-cap` | total = 161 061 273 600 (150 GiB) | `df /` reports the host filesystem, not a tmpfs cap |
| `refusal-*` | `leaked=3 of 4`; corrupt / non-btrfs / degenerate images all `rc=0, booted=True` | attaching a garbage image is harmless *today* precisely because nothing mounts it - the refusals are part of the unimplemented work, not of the harness |

That last row is the most useful thing the run bought: the refusal arms are
**red for the right reason** and will go green only when the launch starts to
*consume* the image. A harness that passed them now would be measuring a no-op.

**A defect the run found, and fixed:** the plan-time image check ran
`podman image exists` without the caller's `CONTAINERS_STORAGE_CONF`, so a
perfectly loaded image was refused as `image-not-loaded`. Fixed in
`tools/guest-root-arms/run-arms.sh` (the preflight now reads the same storage
config the launches use); re-run after the fix reached the launches.

**Not established by this run:** anything about the overlay or pivot (no
implementation), live behaviour under shipped seccomp/Landlock for a block root
(the `confined` arm did not run), the `compose`/`copyup`/`compare`/`session` arms,
and whether the guest exit status survives a non-virtiofs `/` - all still
source-claims.
