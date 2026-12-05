---
label: wayfinder:note
ticket: 05-freeze-and-sched-ext-correlation
---

# Twelve scheduler-off boots, no freeze: the freeze is not reproducible on demand, and the no-stall gate cannot be scored as written

Live arms, 2026-12-05. Twelve boots of the freeze-prone shape, all with
`--scx off`, plus the guest probe (schedstat + PSI + reclaim + zram) on every
boot. Evidence: `/var/tmp/exon/summary.tsv` and each boot's out-dir.

## What was run

| shape | boots | storm | result |
|---|---|---|---|
| base | 8 | 8 writers x 60 frames, 50 ms quiet, 110 s | **0 freezes**, mean 1770 MB / 608 429 frames, p50 8-9 ms, p95 13-17 ms |
| provoked | 4 | 12 writers x 200 frames, 50 ms quiet, 110 s | **0 freezes**, mean 1485 MB / 554 450 frames, p50 9-10 ms, p95 13-15 ms |

The provocation did not provoke, and it also moved *less* data than the base
shape (1485 vs 1770 MB): more writers with longer bursts contend inside the pump's
single forwarding loop without driving the console port's tx ring or the relay's
1 MiB buffer into anything new. Raising pressure by adding writers is not the
lever.

## The arithmetic, which is the actual finding

| comparison | two-sided Fisher |
|---|---|
| ON 2/12 vs OFF 0/12 (this arm) | **p = 0.48** |
| ON 2/12 vs OFF 0/19 (every OFF boot on record) | p = 0.14 |

Even pooled, the data does not implicate bpfland. And this arm cannot exonerate
it either - exoneration needed a freeze to *appear* with the scheduler off, and
none did. The honest verdict is **undecided**, and the reason is not the
scheduler: it is that **a synthetic repaint storm does not reproduce the freeze at
a rate an arm can measure**. Twelve boots × 0 events at a hypothesised 12 % rate
has a 21 % chance of seeing nothing anyway (`0.88^12`), so this arm could not
have settled it even if the rate were real.

## What this does to the map

- **The no-stall gate has to change shape.** "Zero freezes across the campaign"
  cannot be scored: the event is not reproducible on demand, and a gate nobody
  can score is not a gate. What *can* be scored on every boot, for free, is the
  kernel's own line - `sched_ext: ... disabled (...)`, `Oops`, `BUG:`, `Call
  Trace` - grepped out of the preserved task's `helper.stderr.log`. That is now
  the gate: **no boot's kernel log may show sched_ext withdrawing or a fault**,
  and the freeze-rate question is separated out as its own investigation
  ([07](07-tui-shaped-freeze-hunt.md)) because it needs a faithful workload, not
  a bigger storm.
- **The freeze's owner is still unknown.** No boot in this arm froze, so none of
  the four owners (CPU starvation, reclaim, terminal work, the host hop) could be
  read off a stall. The instrument is in place and untested against a real event.
- **Adding writers is not how to provoke it** (1485 < 1770 MB). A faithful
  workload is the next lever: an actual full-screen TUI in the guest, driven by
  keystrokes and idle periods, is what the reported symptom was - and what
  [note 17 §6](../../pty-on-console/notes/17-freeze-diagnosis-and-throughput.md)
  said the arm did not cover.
