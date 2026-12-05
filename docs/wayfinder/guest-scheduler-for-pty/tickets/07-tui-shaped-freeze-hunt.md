---
label: wayfinder:prototype
title: Does a *real* full-screen TUI freeze, given keystrokes, idles and detach cycles?
status: closed
blocked_by: []
claimed_by: ""
---

## Question

The reported symptom was an interactive TUI - a multiplexer with panes - that froze
both directions intermittently. What the arms have actually tested so far is a
synthetic repaint storm of shell loops, and that storm **does not reproduce the
freeze on demand**: 12 scheduler-off boots produced none, and a "provoked" shape
with more writers moved *less* data than the base shape
([note 03](../notes/03-exoneration-arm.md)). The one thing
[note 17 §6](../../pty-on-console/notes/17-freeze-diagnosis-and-throughput.md) said
the storm could not speak for is exactly the thing that froze: **a TUI's event
pattern** - a burst on keystroke, quiet in between, a full repaint on resize or
detach/reattach, and a screen model in the guest that does work per frame.

Raise the workload's fidelity and see whether the freeze appears at a rate an arm
can measure. Concretely, in the guest:

- a real full-screen program that redraws on input (a NCurses/pager/TUI already in
the image, or a tiny scripted one), driven by the same host-clock keystroke probe
  the arm already has: type, wait for the repaint, measure the round trip;
- interleave idle periods (seconds of nothing) with bursts, and a resize, since
  those are the transitions a storm never exercises;
- two attach cycles (detach mid-burst, reattach), which is where the pump's
  greeting/detach bookkeeping and the CLI's repaint meet;
- the probe stays on (`--schedstat on`), so if it does freeze, the owner readout
  (CPU starvation vs reclaim vs terminal work vs the host hop) is available
  instead of inferred.

The answer states whether a TUI-shaped workload freezes at all, the rate with its
denominator, and - if it does - which owner the probe names. A "no freeze in N
boots of the faithful workload" is a reached answer too: it would mean the
symptom needs something neither arm reproduces, and [06](06-ship-decision.md)
must not gate on it.

Suggested budget: 8 of the map's remaining 16 boots.

## Resolution

**A real TUI-shaped workload (raw mode, a repaint per keystroke, idle ticks) does
not freeze either** - [note 04](../notes/04-tui-arm-and-a-placeholder-trap.md).

- 6 boots, `--tui interactive`, default scheduler: 870-889 MB per 90 s (9.7-9.9
  MB/s), 358 959-381 712 frames, p50 9-10 ms, **p95 39-46 ms**, max 1.16-1.27 s,
  203-205 probes answered per boot with **zero lost**.
- That is 0/6 on top of 0/12 scheduler-off storm boots and ~20 storm boots on the
  current build: **the freeze has not appeared in ~36 boots** and no arm shape
  reproduces it. Three workloads now agree, so the freeze cannot be gated on;
  [04](04-curated-set-vs-fair-class.md) keeps the kernel-line gate and
  [06](06-ship-decision.md) must not claim the freeze is fixed or caused.
- The kept number is the interactive one: **p95 39-46 ms with a repaint per
  keystroke**, against the storm's 13-17 ms - what a user feels, and the figure
  the ship ticket should be measured against.
- The ticket also paid for an instrument bug that briefly read like "the old build
  freezes 4/4": an empty `__TUI__` substitution left `[ -n "$" ]`, which is true,
  so five "storm" boots ran the TUI. It is recorded in the note with the check
  that caught it (a number that should have moved, and printing the payload
  instead of the report), and the marker is now a literal `yes`/`no` comparison.
