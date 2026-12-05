---
label: wayfinder:prototype
title: Can the freeze from note 17 be reproduced, and does it track sched_ext?
status: open
blocked_by: []
claimed_by: ""
---

## Question

The report that started this line of work: an interactive TUI session that froze
both ways, intermittently, under v0.29.2. [Note 17](../pty-on-console/notes/17-freeze-diagnosis-and-throughput.md)
reproduced it in 2 of 4 concurrent storm boots and then failed to reproduce it in
10 more; **one** of those boots had the guest kernel declare
`sched_ext: BPF scheduler "bpfland" disabled (runnable task stall)` with
`bash[859] failed to run for 7.516s`. Ten boots is not enough to say either way,
and the no-stall gate in [04](04-curated-set-vs-fair-class.md) needs to know what
it is gating.

Spend the map's **18** freeze boots on it (the campaign's surplus landed here
once [01](01-bpfland-flag-semantics.md) shrank the candidate list), with the arm
as it stands today (the
stall dump already carries the pump status, the host thread census, a `cang exec`
liveness probe and the kernel lines):

- how often does the freeze appear under the storm (record the denominator this
  time: boots attempted vs boots with a stall ≥ 2 s), and is it the same shape -
  the pump's counters frozen while the VM is alive, or the VM dying?
- when it appears, does it coincide with a `sched_ext` line, or with something
  else in the kernel log (a reclaim stall, a `BUG`, a `Call Trace`)?
- one control arm worth naming: the same storm with `--scx off`. If the freeze
  appears there too, the scheduler is not the mechanism and the gate must be
  scored on its own.

The answer states the rate with its denominator, whether the kernel line tracks
it, and what [04](04-curated-set-vs-fair-class.md)'s no-stall gate should
actually count.

## Resolution

_(resolved with the rate, the coincidence, and the gate's definition)_
