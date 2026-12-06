---
label: wayfinder:grilling
title: The ship decision - tuned bpfland as the default, or the fair class?
status: closed
blocked_by: ["04-curated-set-vs-fair-class", "05-freeze-and-sched-ext-correlation"]
claimed_by: ""
---

## Question

The decision the map is finding its way to. With [04](04-curated-set-vs-fair-class.md)'s
per-arm table and [05](05-freeze-and-sched-ext-correlation.md)'s freeze rate in
hand, settle with bob:

- **If [04](04-curated-set-vs-fair-class.md) could not separate the arms even
  before tuning**: the finding *is* the answer - record that bpfland and the fair
  class are indistinguishable on this workload (with the mechanism evidence:
  no starvation, cheaper-per-byte forwarding under bpfland), leave the default
  alone rather than change it for noise, and close the map with that number
  instead of a code change.
- **If a curated set beat the fair class on all four gates**: it ships as
  `components/scx.rs`'s default flags (a build-time const, no user knob), the
  arm's numbers go into `docs/` where the `--scx` help text already promises
  "bpfland's earlier-deadline policy", and the flags are named in the status
  body so a live guest records which set it ran.
- **If no set reached the bar**: the default becomes the fair class, `--scx on`
  stays the opt-in, `docs/` and the `--scx` help text are corrected to say what
  the measurements found, and the map records the refused candidates with the
  number that refused each - the same discipline [guest-responsiveness'
  ticket 10](../guest-responsiveness/tickets/10-ship-and-docs.md) applied to
  sched_ext as a whole.
- **Either way**: whether `scx.log`/`/run/cang/scx.status` should record the
  flags and the scheduler's own version, so a freeze report from a user names
  what ran (that is what [note 17](../pty-on-console/notes/17-freeze-diagnosis-and-throughput.md)
  needed and did not have).

This ticket carries execution (bob's Round-1 destination decision), so its
resolution includes the code change, the docs change and the gates (fmt, clippy,
`cargo deny`, `cargo test`, `nix build .#cang .#cang-musl`), then a commit on
`main`.

## Resolution

**Leave the scheduler default alone: `scx_bpfland` stays on, with no flags.**

The evidence that decided it, all from this map:

- **No candidate flag exists** ([02](02-candidate-flag-set.md)): the placement family
  resolves to an identical CPU domain in a cang guest, the slice family is bounded by
  the 4 ms tick, and no flag adds wakeup preemption.
- **Nothing to fix** ([03](03-transport-or-payload-attribution.md)): no runnable
  starvation anywhere on the path (pump 0.3 %, writers 0.1 %, `run_delay` 0.00), and
  3 % between the scheduler and the fair class in a matched pair where the earlier
  means said 15 %.
- **The scheduler is healthy** ([08](../notes/08-verifying-the-scheduler-is-live.md)):
  `state=enabled`, `switch_all=1`, `nr_rejected=0`, and `tasks -> r: 4/26` with exactly
  three busy loops - it is scheduling the guest's tasks, not merely loaded.
- **Its costs are the guest's, not its own**: forwarding under bpfland is cheaper per
  pump-CPU-second (19.7 vs 18.8 MB), and the one kernel self-report
  (`disabled (runnable task stall)`) is the watchdog reacting to a genuine >= 5 s
  starvation, not a scheduler defect ([note 01](../notes/01-bpfland-flag-semantics.md)).
- **The freeze it was added to mitigate is not reproducible**: 46 boots, three
  workloads, scheduler on and off, including a host-contention arm
  ([note 12](../notes/12-contended-arm-no-freeze.md)).

So the default stays as it is, `--scx=off` remains the opt-out, and **documentation
carries the one fact a user would otherwise rediscover the hard way**: in a cang guest
bpfland runs on a degenerate topology (one NUMA node, SMT off, one CPU domain, uniform
capacity, no EPP), so its placement and "performance profile" flags cannot change a
scheduling decision. That is recorded in `docs/diagnostics.md` with the one-boot recipe
that proves it.

**Also landed from this map, independent of the scheduler question** (they are cang
bugs found by measuring):
- the guest's stage profile was never reported when a session ended by payload exit
  (`crates/cang-guest-init/src/guest_init/runtime/session.rs`, child-exit path);
- a diagnostic-arm preflight abort used to be scored as a measured path failure;
- the console relay gained a host-clock timing log behind `CANG_PTY_TIMING_LOG`
  (`crates/cang-console-pty/src/relay.rs`).

**Not shipped, deliberately**: no flag set, no scheduler switch, no kernel or firmware
change. A different policy (`scx_layered`, which can match `CommPrefix` and needs no
topology signal) is named in the map's Out-of-scope as a fresh effort, not a resumption.
