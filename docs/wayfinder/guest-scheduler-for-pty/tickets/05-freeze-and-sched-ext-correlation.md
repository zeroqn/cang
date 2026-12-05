---
label: wayfinder:prototype
title: Is bpfland *responsible* for the note-17 freeze? A scheduler-off exoneration arm, with every other owner ruled in or out
status: closed
blocked_by: []
claimed_by: "pi (agent, 2026-12-05)"
---

## Question

**The honest state of the evidence, before anything is spent:** the claim "bpfland
causes the freeze" is *unsupported*. Two freezes in ~12 concurrent boots with
bpfland on, none in 7 with it off, is a two-sided Fisher p ≈ **0.51** - the data
cannot distinguish the arms. One boot ever printed the kernel's own
`disabled (runnable task stall)` line, and even that boot is ambiguous: `bash[859]`
was a *payload* writer (not the pump), and that boot's VM **died at 17 s** rather
than freezing. Meanwhile
[03](03-transport-or-payload-attribution.md) measured **no runnable starvation at
all** during 70 s of the same storm under bpfland (pump 0.3 %, writers 0.1 %).

So this ticket is not "does the freeze track sched_ext" (correlation). It is a
**falsification**: can the freeze happen with the scheduler switched off, and if
it can, what else owns it? 18 boots.

**A · Exoneration arm (the decisive one, ≥ 8 boots).** The freeze-prone shape
(`--apps 8 --burst-frames 60 --quiet 0.05`, 110 s) under `--scx off` only.
**Decision rule, fixed now:** *if a freeze appears with the scheduler off, bpfland
is exonerated as the cause* and the map's premise ("bpfland costs throughput" and
the whole "optimize bpfland" framing) is answered "no" - that outcome is a
reached destination, not a dead end. If ≥ 8 OFF boots produce no freeze while ON
boots do at the recorded rate, that is the first real evidence for the scheduler -
and still not proof, which the note must say.

**B · Ownership readout (every stall, automatically).** The arm's guest probe now
records, once a second through `/workspace`, the four things that separate the
owners of a freeze, because two of them leave no schedstat trace:

| owner | fingerprint in the probe |
|---|---|
| scheduler starvation | `psi cpu` some/full climbs while a thread's `run_delay` climbs |
| memory/reclaim | `psi memory` full` climbs, `pgscan_direct`/`allocstall`/`pswpout` climb, `zram` `mem_used_total` at its limit, and `run_delay` stays ~0 (a task in reclaim is not runnable) |
| guest terminal work | the pump's `runtime` fraction climbs to ~100 % with `run_delay` ~0 (it is running, just slowly) |
| host or relay | the pump's counters keep advancing while the *host* typescript stops - the arm's three clocks already say this, and the host thread census shows which hop is parked |

**C · Provocation, so the rate is measurable.** 12 % needs ~30 boots per arm to
separate. Spend up to 4 of the 18 trying to *raise* it deterministically, and
record which attempt worked: a client that stops reading for 3 s while the storm
runs (drives the relay's 1 MiB buffer and the port's tx ring into the stall
regime the pump reports as `stalls`), a detach/reattach cycle mid-storm, and a
`--mem`-tight guest (if the owner is reclaim, a small budget makes it likelier).

The answer states: the OFF freeze rate with its denominator, what froze when it
did (per the table above), whether a provocation raised the rate, and whether
bpfland is exonerated, implicated, or still undecided.

## Resolution

**Twelve `--scx off` boots, zero freezes: bpfland is neither exonerated nor
implicated, and the no-stall gate cannot be scored as written** -
[note 03](../notes/03-exoneration-arm.md).

- base shape (8 x 60, 110 s): 8 boots, 0 freezes, mean 1770 MB / 608 429 frames,
  p50 8-9 ms, p95 13-17 ms.
- provoked shape (12 x 200): 4 boots, 0 freezes, and *less* data (1485 MB) - adding
  writers contends inside the pump's forwarding loop without touching the port's
  tx ring, so it is not the provocation.
- Fisher: ON 2/12 vs OFF 0/12 → **p = 0.48**; pooled with every OFF boot on
  record (0/19) → p = 0.14. Undecided, and at a hypothesised 12 % rate twelve
  clean boots had a 21 % chance of happening anyway (`0.88^12`), so this arm
  could not have settled it.

**The outcome is a change to the map, not a verdict on the scheduler**: the
no-stall gate becomes *the kernel's own line* (no `sched_ext: ... disabled`, no
`Oops`/`BUG`/`Call Trace` in any boot's `helper.stderr.log`) - scorable on every
boot for free - and the freeze-rate question moves to
[07](07-tui-shaped-freeze-hunt.md), which needs a faithful workload (a real TUI),
not a bigger storm. 12 boots spent; 16 of the map's ~30 remain.
