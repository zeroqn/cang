---
label: wayfinder:note
ticket: 08-input-lane-latency-for-a-raw-mode-reader
---

# Concurrent TUIs on one pty: no freeze, but a keystroke costs 262-279 ms (p95 ~505 ms) - 30x the idle figure

Live, 2026-12-06, current build (pairing hash-verified), 3 boots of 90 s. Evidence:
`/var/tmp/conc/summary.tsv` and each boot's report.

## The workload, and why it is new

Every previous arm was one PTY session with either several *writers* and no reader
(storm) or one *reader* and one writer (TUI). bob's report was a multiplexer: several
full-screen apps painting one terminal **while keys arrive**. `tmux` was tried as the
literal shape and abandoned - two host-pty attempts produced no panes at all (its own
send-keys quoting and rendering), and the wire shape does not need it: five
background painters writing into the same tty, with the foreground reading keys.

## The probe, now lock-step

`--probe-mode ids`: each keystroke sends a **unique 4-digit id**, and the workload
echoes `@<id>` once per delivered key. The host joins on the id, so "is this byte the
payload's own output?" - the question that invalidated every earlier reading - does
not arise. Verified VM-free before the boots (20/20 ids matched on a host pty) and in
the guest: **599 of 599 probes matched, 0 lost across the three boots.**

## Result

| boot | output / 90 s | pump frames | p50 | p95 | max |
|---|---|---|---|---|---|
| 1 | 10.9 MB | 114 790 | **262 ms** | 506 ms | 534 ms |
| 2 | 10.9 MB | 107 714 | 271 ms | 511 ms | 537 ms |
| 3 | 10.8 MB | 105 703 | 279 ms | 505 ms | 551 ms |

No freeze, no stall, no lost input.

**The finding is the latency, and it is 30x.** With a reader that is not competing
with writers, the same host delivers keystrokes at **p50 7-9 ms** (storm arms, echo
only) and **9-10 ms** (single TUI reader). With five apps repainting one terminal it
is **262-279 ms median, ~505 ms p95**. Nothing is lost and nothing wedges: the
interactive path still works, it just costs a third of a second to answer a keypress
- which is exactly the shape a person describes as "the terminal is frozen" even
though output is flowing.

The mechanism candidates, in the order the numbers point:

1. **The pump's coalescing under a busy output queue.** Up to 256 KiB is coalesced
   per frame; a 5-byte `@id` written into a tty whose master has a backlog rides
   behind the coalescer, and the frame is flushed on its own schedule. That fits
   262-279 ms nearly constant across boots with wildly different write rates.
2. **Contention on the tty itself**: five painters writing ~140 KB/s (≈100 repaints/s)
   contend for the line discipline's output path, so the echo competes with them.
3. **My reader is a bash builtin loop sharing the shell with five background
   subshells** - real, and the reason this number should not be compared to a
   *zero*-writer baseline without saying so.

## What this means for the map

- **The interactive cost is measurable now** (~262 ms p50 / ~505 ms p95 under five
  concurrent repainters), which is what the map said it lacked. Any scheduler or
  transport proposal can be scored against it.
- **It is not a scheduler effect**: this arm ran with bpfland at its default, and
  every earlier measurement showed no runnable starvation (pump 0.3 %).
- The next question is which of the three above it is - and that is answerable by
  splitting the writers from the reader (`--apps 0` with a reader only, then 1, 3, 5
  writers) on this same arm, three boots, no new instrument.

## Caveat that must travel with any figure from this note

The payload script mode does not inject the guest's `--schedstat` probe (the probe
lives in the arm's *generated* payload), so no per-thread rows exist for these boots;
the claim "not a scheduling effect" rests on the earlier storm measurements, not on
this arm.
