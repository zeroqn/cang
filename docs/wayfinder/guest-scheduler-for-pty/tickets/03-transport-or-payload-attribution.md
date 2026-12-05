---
label: wayfinder:prototype
title: Is the 15% a scheduler effect on the transport, or on the payload's own CPU rate?
status: closed
blocked_by: []
claimed_by: "pi (agent, 2026-12-05)"
---

## Question

The deciding number today is confounded. Under an 8-writer storm, `--scx off`
forwards 1.820 GB/110 s against bpfland's 1.585 GB, and nobody has shown whether
that is the *pump* being scheduled worse (its coalesce/frame/write loop losing
CPU) or the *payload* producing fewer bytes per second (eight shell loops that
fork, build a repaint buffer and write). Both live in the same guest and the
same scheduler, so the byte count alone cannot say which.

Raise the fidelity with one concrete instrument and one reading: build the arm
shape that separates them - e.g. a storm whose writers are paced by a `sleep`
(o) so their *own* rate is pinned across both arms, or a payload that reports
its own bytes-written and its CPU time, or a guest-side sampler of the pump
thread's `runnable`/`wait` time per byte - and run it under the two
schedulers that already exist today (`--scx on` default, `--scx off`). Budget 4
boots (2 per arm).

The answer states: how much of the gap survives when the payload's own rate is
held constant, and therefore whether [02](02-candidate-flag-set.md)'s flags can
have a transport effect at all. If the gap collapses, record that - it changes
the destination's meaning (the scheduler may not be tunable for the transport
at all, and the verdict is "off" on the payload's behalf).

Skill: `cang-live-guest-evidence-harness` for the boot; reuse
`scripts/cang-pty-freeze-arm.sh`, and put any new instrument under `scripts/` if
it earns a place.

## Resolution

**No thread on this path is runnable-starved under either scheduler, and the
15 % does not reproduce in a matched pair** - [note 02](../notes/02-transport-or-payload-attribution.md).

- bpfland: pump main thread 28.0 s runtime with **0.08 s run_delay (0.3 %)**,
  `cang-pty-reader` 0.06 s (0.3 %), writers 0.26 s (0.1 %); 1.017 GB in 70 s.
- `--scx off`: pump 36.1 s with **0.17 s (0.5 %)**, reader 0.05 s (0.2 %),
  writers 0.11 s (0.0 %); 1.046 GB in 70 s - 3 % apart, not 15 %.
- The shift is *distribution*, not starvation: bpfland gives the payload 43 s
  more CPU and the pump 8 s less over the same window, and the forwarding path
  costs 19.7 MB per pump-CPU-second against 18.8 - cheaper per byte under
  bpfland.

So "the scheduler starves the transport" is refuted for this workload; the gap
that [04](04-curated-set-vs-fair-class.md) was chartered to chase needs a
paired, longer campaign before it is believed at all. 4 boots spent (2 void).
