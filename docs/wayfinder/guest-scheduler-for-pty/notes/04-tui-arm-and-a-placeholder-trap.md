---
label: wayfinder:note
ticket: 07-tui-shaped-freeze-hunt
---

> **CORRECTION (2026-12-06).** The keystroke figures below (p95 39-46 ms, max
> ~1.2 s, "204 answered, 0 lost") are **withdrawn**: the TUI payload rendered the
> last key into every repaint, so the tap counted the payload's own frames (4 685
> "echoes" for 305 probes). [Note 05](05-input-lane-latency.md) fixes the marker
> and reports what a raw-mode reader actually gets. Note 04's *no-freeze* result
> and byte rates stand - they do not depend on the tap.

# A TUI-shaped workload does not freeze either - and an instrument bug nearly produced the opposite headline

Live arms, 2026-12-05. Six boots of a TUI-shaped workload under the default
scheduler, plus the boot that re-proved the instrument after a defect was found in
it. Evidence: `/var/tmp/tuiarm/summary.tsv`, `/var/tmp/tui-sanity`, `/var/tmp/fixctl`.

## The workload, and why it is different from the storm

The writer storm never **read** stdin: eight shell loops wrote frames as fast as
they could, so the pump's input lane was exercised only by the host's keystroke
probe, and output was never driven by input. A real TUI is the opposite: it puts
the tty in raw mode (no line-discipline echo), reads one key, and repaints the
whole screen in response, plus repaints on an idle tick. The arm's `--tui interactive`
payload does exactly that, and it renders the typed key into its own screen so the
keystroke probe still has something to match with echo off.

## Result: six boots, no freeze

| boot | bytes / 90 s | frames | p50 | p95 | max | probes answered |
|---|---|---|---|---|---|---|
| 1-6 | 870-889 MB (9.7-9.9 MB/s) | 358 959-381 712 | 9-10 ms | 39-46 ms | 1.16-1.27 s | 203-205 each, **0 lost** |

So the TUI-shaped workload does not reproduce the freeze either: 0/6 on top of
0/12 scheduler-off storm boots ([note 03](03-exoneration-arm.md)) and ~20 storm
boots on the current build. **The freeze has not appeared in ~36 boots since the
two recorded events**, and no arm shape tried - concurrent storm, scheduler off,
TUI-shaped - brings it back.

One number worth keeping: the TUI arm's keystroke **p95 is 39-46 ms against the
storm's 13-17 ms**, and its max is ~1.2 s. Interactive repaints cost more per
keystroke than bulk writing does, which is the pattern an interactive user
actually feels - and it is a latency difference, not a freeze.

## The instrument bug that nearly became a headline (read this before trusting a verdict)

The TUI payload was gated by `[ -n "$__TUI__" ]`, with `__TUI__` substituted **empty**
when the TUI was off. A bare `$` in a shell is a one-character literal, so the
payload became `[ -n "$" ]` - **true** - and every "storm" boot in that window
silently ran the *TUI* instead. The symptom was subtle: ~2 KB frames instead of
5 KB, 19 KB/s instead of 16 MB/s, and the keystroke probe losing 190 of 207 with
p50 2.4 s. Five boots read like "the old build freezes 4 out of 4" and one read
like "the new build freezes too"; both were the TUI running under a storm's
name. What caught it was comparing against a number that should have moved
(1.8 GB in the exoneration arm on *those same binaries* minutes earlier) and then
printing the payload rather than the report. The marker is now `yes`/`no` with
a literal comparison, and the fix's control boot read 473 MB / 30 s, 162 431
frames, 56/56 keystrokes at p50 7 ms.

## What this does to the map

- **The freeze cannot be gated on.** Three workloads and ~36 boots say it is not
  reproducible on demand, so [04](../tickets/04-curated-set-vs-fair-class.md)'s
  gate stays the kernel-line check (no `sched_ext: ... disabled`, no `Oops`/`BUG`/
  `Call Trace`), which every boot can score.
- **[06](../tickets/06-ship-decision.md) must not claim the freeze is fixed or
  caused by anything.** The honest record: two events on a pre-instrumentation build,
  never since, cause unproven, and the mechanism that once printed itself was a
  payload writer starved for 7.5 s in a boot whose VM died rather than froze.
- The TUI workload and its keystroke numbers are the useful part: **p95 39-46 ms**
  with a repaint per key is the interactive figure to beat, and it belongs in the
  ship ticket's evidence whatever the scheduler question settles to.
