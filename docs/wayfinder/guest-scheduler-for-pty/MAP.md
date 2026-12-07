---
label: wayfinder:map
title: The guest CPU scheduler on the PTY session path
---

## Destination

**REACHED (2026-12-06).** All six tickets closed; the decision is in
[06](tickets/06-ship-decision.md) - leave bpfland's default alone. The interactive-latency
question this map opened (notes 13-19) ends with a **retraction**: the figures were the
harness, and `notes/19` says why. A future effort on interactive latency needs a probe
whose
 response comes from the thing under test, not from the payload flooding the same pty.

**That effort ran on 2026-12-07** - `scripts/pty-master.pl` is the probe (it owns the pty
master and types/reads it from one process on one clock), `notes/19` is the retraction it
confirms, and `notes/20` prices the transport end to end. Outcome: four levers taken, three
priced and left out, no lever left on the path - see the follow-on entry under Decisions.


A **measured decision** on the scheduler that decides the guest's PTY session
path, and - if the measurement supports it - the curated flag set that decision
ships. Reached when all four hold:

- **The transport's own share is known.** An arm separates how much of the
  observed byte-rate gap belongs to the *pump* (scheduling the coalescing,
  framing and forwarding threads) from how much belongs to the *payload's* own
  CPU rate, so a tuning result is attributed and not merely correlated.
- **A curated flag set, or none, beats the reference.** Candidates run against
  the reference the map fixed: `--scx off`'s numbers on the same storm. A flag
  set that does not reach it is not a win, and the answer is "no flags".
- **The freeze is attributed or exonerated - or the map says it could not be
  reproduced and stops gating on it.** Taken: 46 boots without an event, including
  an arm that reproduces the *historical condition* (a second guest saturating the
  host), give a 95 % upper bound of ~6.4 % on the rate
  ([note 12](notes/12-contended-arm-no-freeze.md)). The scheduler's involvement in the
  note-17 freeze is a hypothesis with a Fisher p ≈ 0.51 behind it, so the map must
  either show the freeze with the scheduler **off** (exonerating it) or say
  "implicated, not proven", with the owner readout (CPU starvation vs reclaim vs
  terminal work vs the host hop) for every stall it saw. A gate asserted on a
  coincidence is not a gate.
- **The four gates hold together**: keystroke p50/p95 under the concurrent
  storm, sustained throughput, **zero `sched_ext` runnable-task stalls** across
  the campaign, and no build-speed regression (wall and CPU) beyond +2 %.
- **The default is decided and recorded.** Either tuned `scx_bpfland` stays the
  default with its flags, or the default becomes the fair class and `--scx on`
  is the opt-in - with the number that decided it in `notes/`, and the same
  numbers in `docs/` where a user reads them.

"If an arm shows a lever costs more than it buys, the map ends by recording that
number and leaving the lever out - that is a reached destination, not a
failure." "Reached" means a live arm, never a green `cargo test`.

## Notes

- **Decisions (bob, 2026-12-05), Round 1:**
  - **Destination** (a): measure, then ship **only if tuning wins** - the map
    carries execution, like [the /nix upper map](../nix-upper-on-block/MAP.md).
  - **No user knob** (a): cang ships a **curated default flag set** chosen by
    evidence. Not a `--scx-args`/`CANG_SCX_ARGS` surface.
  - **Metrics** (agree): keystroke p50/p95 under the concurrent storm, sustained
    throughput, a no-`sched_ext`-stall gate, and build-speed as a *regression*
    check.
  - **Out of scope** (agree): other scx policies, `SCX_OPS_SWITCH_PARTIAL`,
    kernel/firmware changes, and tuning for non-PTY workloads.
- **Decisions (bob, 2026-12-05), Round 2:**
  - **Acceptance bar** (a): **beat the fair class**. Tuned bpfland must match or
    beat `--scx off`'s numbers on the same storm; otherwise the verdict is "off".
    Makes the decision binary instead of an argument about noise.
  - **Arm mechanism** (a): a **build-time const**, recompiled per arm. Zero new
    surface. A hidden env or flag is the user knob ruled out above.
  - **Boot budget** (a): **~30 boots** for the whole map, with stop rules (an
    arm that loses clearly on two boots is dropped). Allocation is in each
    ticket: attribution 4, campaign 8, freeze 18 - the campaign was sized for
    sixteen while [01](tickets/01-bpfland-flag-semantics.md) was open, and 01
    shrank the candidate list to two flags, so the boots moved to the freeze
    rate instead.
  - **Carried-over items** (a): the `--scx` default becomes the final ship
    ticket ([06](tickets/06-ship-decision.md)); the longer freeze campaign becomes
    [05](tickets/05-freeze-and-sched-ext-correlation.md).
- **Starting facts (verified 2026-12-05, this checkout):**
  - cang spawns the scheduler with **no flags at all**:
    `components/scx.rs`'s `spawn_scheduler(SCHEDULER_BINARY, ...)`; the status
    body records `state=started / switch_all=1`, so switching is global, and
    `CANG_GUEST_SCX=0` (host `--scx=off`) is the only knob.
  - The image carries **`scx_full-1.1.4`**
    (`nix/image/layers.nix:569-601`); `scx_bpfland --help` at that version
    exposes, in the words of its own help text: `--slice-us` (default 1000),
    `--slice-min-us` (0), `--slice-us-lag` (default 40000 = 40 ms), `--throttle-us`
    (0), `--idle-resume-us` (-1), `--local-pcpu` ("can introduce unfairness and
    potentially **trigger stalls**"), `--local-kthreads` ("noticeable
    interactivity issues"), `--no-wake-sync` (disables direct dispatch during
    synchronous wakeups, which "may come at the cost of reduced efficiency for
    pipe-intensive workloads that benefit from tighter producer-consumer
    coupling" - that is our pump), `--sticky-tasks` ("can negatively impact on
    latency"), `--primary-domain`, `--preferred-idle-scan`, `--disable-smt`,
    `--disable-numa`, `--cpufreq`, `--stats`, `-d/--debug`. There is **no
    `--preempt`** at this version.
  - **The scheduler's own clock**: `CONFIG_HZ=250` in this guest
    (`config-libkrunfw_x86_64-kvm:446`), so bpfland tests slice expiry in
    `task_tick_scx` - a **4 ms floor** under any `--slice-us`. A flag that only
    shortens the slice below 4000 buys nothing on this kernel
    ([note 01](notes/01-bpfland-flag-semantics.md)).
  - **Measured today** (paired 5+5 boots, one host, one storm, 8 concurrent
    full-screen writers on one tty, from [note 17](../pty-on-console/notes/17-freeze-diagnosis-and-throughput.md)):
    bpfland default forwards **1.585 GB/110 s (568 156 frames, p95 23.0 ms, p50
    8 ms)**; `--scx off` forwards **1.820 GB/110 s (665 414 frames, p95 16.6 ms,
    p50 8 ms)**. Throughput ~15 % and p95 ~6 ms apart, medians equal; 0/10 boots
    froze in either arm.
  - **One guest reported its own scheduler failing**: `sched_ext: BPF scheduler
    "bpfland_1.1.4_x86_64_unknown_linux_gnu" disabled (runnable task stall)` and
    `bash[859] failed to run for 7.516s` - a task starved for 7.5 s. It did not
    reproduce in 10 further boots, so it is a plausible mechanism, not a cause.
    The kernel reverts to the fair class on such a failure by design, so the
    failure mode is "back to CFS", not "wedged guest".
  - **The interactive threads are already nice `-20`** (`runtime/priority.rs:11`,
    pump and input threads, exec listener) - and bpfland advertises itself as
    prioritising interactive workloads. Whether those two double-count or fight
    is fog below, until [01](tickets/01-bpfland-flag-semantics.md) answers how
    bpfland treats nice.
  - **The map that owns scheduling today is not this one**:
    [guest-responsiveness](../guest-responsiveness/MAP.md) ships on/off and
    reserves *tuning bpfland's flags* out of scope; its destination is reached.
    This map exists because that reservation is now the question.
- **Tracker: local markdown**, this directory. Land through `main`.
- **One ticket per session**, except research tickets, which may run in
  parallel. A session claims a ticket by filling `claimed_by` before any work.
- **Skills every session should consult**: `cang-live-guest-evidence-harness`
  (boot, delegate an arm, clean window, kill strays),
  `evidence-capture-reliability` (counters vs causes, arm discipline),
  `cang-wayfinder-corpus-work` (this corpus), `cang-feature-question-source-verdicts`
  (source verdicts without launching), `cang-libkrunfw-firmware-verification`
  (what the guest kernel really has).
- **The instrument already exists**: `scripts/cang-pty-freeze-arm.sh` (the
  concurrent-writer storm, a host-clock keystroke probe, the pump's published
  counters, a stall dump with kernel lines, `--scx on|off`, `--apps/--burst-frames/
  --quiet`). A flag set goes in as a build-time const, so an arm is: edit the
  const, `nix build .#cang .#cang-musl`, boot.

## Decisions so far

<!-- the index: one line per closed ticket, enough to judge relevance, then zoom the link for the detail the ticket holds -->

- **Follow-on: the interactive-latency question, reopened with a probe that is not the
  harness** - closed 2026-12-07, [note 19](notes/19-the-tap-was-the-harness.md) and
  [note 20](notes/20-pty-master-instrument-and-the-append-defect.md). The retraction's cause
  was the tap (`script` + a line filter: a host-only control reproduced 0.85-1.7 s with no
  cang in the path); the replacement owns the pty master, so a keystroke's send and arrival
  are stamped by one process. With it: **2 ms keystroke p50** (no-cang control 0-1 ms, so the
  path adds ~1 ms), **the input lane's hop removed** (540-880 us -> 165-222 us per keystroke,
  and a 60 KiB stdin burst accepted 4x faster with no wedge), **no allocation per forwarded
  frame** (normalizer 35-40 % cheaper per MB), and the screen model's unused history dropped.
  Priced and left out: moving the `vt100` parse off the pump thread (9 % worse per byte, 127
  dropped batches), host-input frames and the port queue's growth (not on the hot path), and
  the output leg itself (port flush 1 % of a round; the parse is the storm's shape, not an
  interactive cost - 0.08 % of a 40 s TUI session). **No lever is left on the transport**:
  what remains is the host hop's ~1 ms and one unexplained 72 ms output-chunk tail, both
  named in note 20. Boots spent: 46.

- [06 The ship decision - tuned bpfland, or the fair class?](tickets/06-ship-decision.md)
  — closed 2026-12-06. **Leave the default alone**: bpfland stays on with no flags,
  `--scx=off` the opt-out, and `docs/diagnostics.md` carries the fact that its
  placement/profile flags cannot change a decision in a cang guest. Also shipped
  three cang fixes found by measuring: the guest stage profile is now reported on
  child exit, a diagnostic-arm preflight abort is no longer scored as a measurement,
  and the console relay has a host-clock timing log behind `CANG_PTY_TIMING_LOG`.
- [04 Does the decided candidate set beat the fair class?](tickets/04-curated-set-vs-fair-class.md)
  — closed 2026-12-06. **Not run, nothing to run**: 02 closed with an empty candidate
  list and 03 removed the premise (no starvation, 3 % not 15 %). 0 of its 8 boots spent.
- [02 Which flag candidates get arms?](tickets/02-candidate-flag-set.md) — closed
  2026-12-06. **No flag set is a candidate**: `--primary-domain performance` resolves
  bit-identically to the default in this guest ([note 07](notes/07-performance-profile-is-a-no-op.md)),
  the placement family dies with it, `--slice-us` below 4000 is unenforceable at
  `CONFIG_HZ=250`, no flag adds wakeup preemption, and there is no starvation to
  remove ([notes 01](notes/01-bpfland-flag-semantics.md), [08](notes/08-verifying-the-scheduler-is-live.md)). 0 boots.
- [08 Which hop holds a raw-mode reader's keys?](tickets/08-input-lane-latency-for-a-raw-mode-reader.md)
  — closed 2026-12-06, [note 06](notes/06-input-lane-premise-refuted.md). **Refuted by
  its own evidence**: `--pty=trace` shows 100 input frames arriving at the guest's
  exact probe cadence, the payload gets 25/25 keys on a host pty and *is* the
  terminal's foreground process group in the guest, and the stream carries 269
  echo markers for 107 keys - so the "90 % lost, p50 2.3 s" was a one-to-one matcher
  reading a one-to-many marker protocol. Nothing implicates the scheduler, and the
  map is left with **no measured PTY-path defect**; the missing piece is a lock-step
  round-trip probe, not a transport change.
- [07 Does a real TUI freeze?](tickets/07-tui-shaped-freeze-hunt.md) — closed
  2026-12-05 (keystroke numbers **withdrawn** 2026-12-06, see
  [note 05](notes/05-input-lane-latency.md); the no-freeze result and byte rates
  stand), [note 04](notes/04-tui-arm-and-a-placeholder-trap.md). **No**, in 6
  boots of a raw-mode TUI that repaints per keystroke: 870-889 MB/90 s, p50 9-10 ms,
  **p95 39-46 ms**, 1 226/1 226 probes answered. With 0/12 scheduler-off storm
  boots and ~20 storm boots on the current build, the freeze has not appeared in
  ~36 boots and three workloads agree it is not reproducible on demand - so the
  gate stays the kernel line and 06 must not claim a fix or a cause. Also records
  the instrument bug that read like "the old build freezes 4/4" (an empty `__TUI__`
  substitution left `[ -n "$" ]`, which is true).
- [05 Is bpfland responsible for the note-17 freeze?](tickets/05-freeze-and-sched-ext-correlation.md)
  — closed 2026-12-05, [note 03](notes/03-exoneration-arm.md). **Neither exonerated
  nor implicated**: 12 `--scx off` boots, 0 freezes (8 base + 4 "provoked", the
  provocation moving *less* data - 1485 vs 1770 MB - so adding writers is not the
  lever). Fisher ON 2/12 vs OFF 0/12 is **p = 0.48** (pooled 0/19 → 0.14), and at a
  hypothesised 12 % rate twelve clean boots had a 21 % chance anyway. The outcome
  is a **change to the map**: the no-stall gate becomes the kernel's own
  `sched_ext`/`Oops`/`BUG`/`Call Trace` line, scorable on every boot, and the
  freeze-rate question moves to [07](tickets/07-tui-shaped-freeze-hunt.md).
- [03 Is the 15% the transport or the payload?](tickets/03-transport-or-payload-attribution.md)
  — closed 2026-12-05, [note 02](notes/02-transport-or-payload-attribution.md).
  **Neither: nobody is runnable-starved.** With a per-thread `schedstat` probe
  running through the storm, the pump's runnable-wait is 0.3 % (0.08 s / 28 s
  runtime) under bpfland and 0.5 % under the fair class, and the writers are
  0.1 %; bpfland shifts CPU from the pump (-8 s) to the payload (+43 s) per
  ~64 s window and forwards 1.017 GB against 1.046 GB - 3 %, not the campaign's
  15 %. Cheaper per byte under bpfland (19.7 vs 18.8 MB per pump-CPU-second).
  So "the scheduler starves the transport" is refuted for this workload, and the
  gap [04](tickets/04-curated-set-vs-fair-class.md) was charted to chase needs a
  paired longer campaign before it is believed.
- [01 bpfland flag semantics](tickets/01-bpfland-flag-semantics.md) — closed
  2026-12-05, [note 01](notes/01-bpfland-flag-semantics.md). Per-flag table for
  `scx_bpfland` 1.1.4; `nice` **is** honoured (via `p->scx.weight`) and scales the
  pump's slice 86.68×; no flag adds wakeup preemption; the 7.5 s stall is the
  kernel watchdog (5 s `ops.timeout_ms`, sampled at 2.5 s) returning the guest to
  the fair class; `--disable-numa` is a no-op in this guest and `--slice-us` below
  the 4 ms tick buys nothing.

## Not yet specified

- **The input lane, not the CPU, may be this map's real subject.** A raw-mode
  reader loses ~90 % of its keystrokes to a ~2.3 s lateness and gets the backlog
  flushed at teardown ([05](notes/05-input-lane-latency.md)); that is the
  "input dead, output alive" shape the freeze was reported as, at a scale a boot
  can measure, and it has nothing to do with the scheduler (7-9 ms p50 with a
  storm that does not read stdin, under both schedulers). [08](tickets/08-input-lane-latency-for-a-raw-mode-reader.md)
  owns it. If it resolves to a cang bug, [06](tickets/06-ship-decision.md) will
  close on "no scheduler change" and this becomes the map's real finding -
  which is a reason to run 08 before spending the remaining campaign boots.

<!-- in-scope fog that cannot be pinned to a question yet; graduates as the frontier advances -->

- **Whether the lever is `nice` at all, and in which direction.** [01](tickets/01-bpfland-flag-semantics.md)
  answered the fog this replaced: bpfland honours `nice` through
  `p->scx.weight` and is weight-consistent, so the pump's `-20` already multiplies
  its slice 86.68x without being double-counted. What that leaves is the opposite
  question - whether the *workload* should be pushed down (`nice` up) rather than
  the pump up, which is the one lever 01 called "the cheapest untried" and it is
  guest-init's (`runtime/priority.rs`), not a scheduler flag.
- **Whether sched_ext's own introspection can attribute decisions inside the
  guest.** `scx_bpfland --stats`/`-d` exist, and `/sys/kernel/sched_ext` exposes
  state; if a dump can be captured from a live guest, an arm could say *why*
  a wakeup lost rather than only that it did. Depends on what [01](tickets/01-bpfland-flag-semantics.md)
  finds about the counters and on whether the guest can run them at all.
- **Whether the stall watchdog is deterministic enough to arm.** [01](tickets/01-bpfland-flag-semantics.md)
  settled the mechanism: `ops.timeout_ms = STARVATION_MS` (5000) sampled every
  half-threshold, not tunable, so "7.516 s" is the sampling instant of a genuine
  ≥5 s starvation, after which the kernel itself returns the guest to the fair
  class. What remains open is only whether the load shape provokes it -
  [05](tickets/05-freeze-and-sched-ext-correlation.md)'s job.
- **What a "session-only" guest means for a shared default.** One default serves
  both an interactive session and a build storm; the build-speed gate covers
  regression, but whether a flag that helps the PTY path hurts a `nix build`
  (which is CPU-bound and long-slice) is a trade only a build arm can price -
  fog until [04](tickets/04-curated-set-vs-fair-class.md) runs one.
- **Whether the 15 % claim was ever real.** [03](tickets/03-transport-or-payload-attribution.md)
  found 3 % in a matched pair against the campaign's 15 % mean over five boots
  whose ranges nearly touch (1.362-1.711 vs 1.673-2.032 GB). If a paired, longer
  campaign cannot separate the arms, the whole "bpfland costs throughput" premise
  - the reason this map exists - is noise, and [06](tickets/06-ship-decision.md)
  should say so rather than ship a change for it.

## What this map found, and what it cost

Four of six tickets closed on **negative or refuting** results, and that is the
map's honest content:

- the scheduler is not the freeze's cause (p≈0.5, then 0/12 with it off) and
  is not implicated in the input path;
- bpfland costs ~3 % throughput in a matched pair, not 15 %, and buys cheaper
  forwarding per byte (19.7 vs 18.8 MB per pump-CPU-second);
- no hop on the PTY path is runnable-starved (pump 0.3 %, writers 0.1 %);
- the raw-mode input "loss" was an instrument defect.

The **cost** is the part worth carrying forward: of ~35 boots, **11 were void**
because of defects in the arm itself, and four of those defects each produced a
*plausible* wrong headline (a `$`-is-truthy marker, a payload that re-emitted
probe letters, a probe that never started in TUI mode, and a one-to-many echo
protocol matched one-to-one). For an effort whose subject is measurement of a
latency path, the instrument deserved more scrutiny than the hypothesis.

## Out of scope

- **Other scx policies.** `scx_lavd`, `scx_flash`, `scx_eevdf`, `scx_beerland`,...
  are not candidates (bob, 2026-12-05): the decision is bpfland-with-flags or the
  fair class. A different policy is a fresh effort, not a resumption.
- **Partial switching (`SCX_OPS_SWITCH_PARTIAL`).** Switching stays global;
  cang's status body records `switch_all=1` today and nothing here changes it.
- **Kernel and firmware changes.** The sched_ext core, its stall watchdog
  threshold and any `libkrunfw` symbol work: a firmware effort, not this one.
- **Tuning for non-PTY workloads.** Build throughput is a *regression gate*, not
  a goal: no flag is chosen because it speeds a compile.
- **A user-facing scheduler knob.** No `--scx-args`, no `CANG_SCX_ARGS`: the
  flag set is curated and default (bob, Round 1), varied per arm by a build-time
  const.
- **The transport's own efficiency.** Relay batching, the console device, the
  pump's frame size: [the pty-on-console map](../pty-on-console/MAP.md) owns
  them, and note 17 §9 records what the relay's drain-to-empty was worth (nothing
  measurable).
