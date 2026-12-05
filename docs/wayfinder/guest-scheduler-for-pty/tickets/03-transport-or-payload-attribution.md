---
label: wayfinder:prototype
title: Is the 15% a scheduler effect on the transport, or on the payload's own CPU rate?
status: open
blocked_by: []
claimed_by: ""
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

_(resolved with the readings, the surviving gap, and what it implies)_
