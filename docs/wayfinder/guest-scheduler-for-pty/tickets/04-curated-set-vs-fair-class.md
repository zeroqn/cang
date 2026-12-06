---
label: wayfinder:prototype
title: Does the decided candidate set (flags, nice, or neither) beat the fair class on all four gates?
status: closed
blocked_by: ["02-candidate-flag-set", "03-transport-or-payload-attribution"]
claimed_by: ""
---

## Question

The campaign the map's destination rests on. With the ordered candidate list
from [02](02-candidate-flag-set.md), the build-time const mechanism (edit the
const in `components/scx.rs`, `nix build .#cang .#cang-musl`, boot), and
[03](03-transport-or-payload-attribution.md)'s attribution saying what may be
credited, run the arms against the reference the map fixed.

- **Arms**: today's flagless default (the baseline), `--scx off` (the bar), and
  whatever [02](02-candidate-flag-set.md) decided - possibly an empty set, in
  which case this ticket's answer is "nothing to run" and the campaign boot
  budget returns to [05](05-freeze-and-sched-ext-correlation.md). Interleaved
  rather than batched (a fixed-order campaign confounds host warm-up). **8 boots**
  as re-scoped by 02 (the map's 16 was sized for a list that 01 shrank);
  the rest of the map's ~30 stay with 05.
- **Four gates per boot**: keystroke p50/p95 from the arm's host-clock probe;
  sustained throughput (bytes and pump frames); `stalls` from the pump's status
  file plus a `grep` of the preserved task's `helper.stderr.log` for
  `sched_ext`/`Oops`/`BUG` from the preserved kernel log - **that** is the no-stall
  gate, because the freeze event itself is not reproducible on demand
  ([05](05-freeze-and-sched-ext-correlation.md), [note 03](../notes/03-exoneration-arm.md));
  and for the build
  arm, `nix build` wall and CPU against the same derivation under both schedulers.
- **First question, before any flag**: can a **paired**, longer campaign
  (alternating arms boot by boot, ≥ 5 per arm, 110 s storms) separate `--scx on`
  from `--scx off` at all? [03](03-transport-or-payload-attribution.md) read 3 %
  where the earlier campaign's means read 15 % with near-touching ranges, so
  until a paired campaign shows a gap, every flag result is a measurement of
  noise and the map's premise is unproven.
- **What a win means**: the chosen set **matches or beats `--scx off`'s**
  throughput and p95 (the map's Round-2 bar), stalls zero times across its
  boots, and costs no more than +2 % build wall.

The answer records the per-arm table, the winner (or "none"), and the raw
out-dir paths. A "none" is a reached answer: it settles [06](06-ship-decision.md)
towards the fair class.

## Resolution

**Not run, and nothing to run.** [02](02-candidate-flag-set.md) closed with an empty
candidate list: the placement family resolves to an identical CPU domain in this guest,
the slice family is bounded by the 4 ms tick, and no flag adds wakeup preemption
([notes 01](../notes/01-bpfland-flag-semantics.md),
[07](../notes/07-performance-profile-is-a-no-op.md)).

The campaign's premise went first: [03](03-transport-or-payload-attribution.md) found no
runnable starvation and 3 % between the scheduler and the fair class where the earlier
means said 15 % ([note 02](../notes/02-transport-or-payload-attribution.md)), and the
scheduler has since been verified live and healthy
([note 08](../notes/08-verifying-the-scheduler-is-live.md)).

0 of its 8 boots were spent. The ship decision rests on the attribution, the
live-scheduler verification and the flag refusals, which is why
[06](06-ship-decision.md) closes on "leave the default alone" rather than on a tuned set.
