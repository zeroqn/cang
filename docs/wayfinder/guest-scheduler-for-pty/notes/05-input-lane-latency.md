---
label: wayfinder:note
ticket: 08-input-lane-latency-for-a-raw-mode-reader
---

# A raw-mode reader gets host input late and lossy: 14-18 of 120 keys answered, p50 2.3 s - and that is not the scheduler

Live arms, 2026-12-06, current build, default scheduler, `--tui interactive`,
`--probe-ms 300`. Evidence: `/var/tmp/mxfix-1`, `/var/tmp/mxfix-2` (and the two
earlier `/var/tmp/mx-*` runs that exposed the measurement defect below).

## What is measured

The TUI payload puts the tty in raw mode (`stty -icanon -echo min 1 time 0`), reads
one key with `read -rsn1 -t 0.25`, and after **every delivered key** prints exactly
one `K<letter>` marker. The host tap timestamps those markers, so a round trip is
one clock at both ends and the marker is unambiguous: the repaint frames contain
only escapes, `#`, digits and newlines, and no probe letter ever appears outside a
`K` marker.

| boot | bytes / 40 s | keystroke probes answered | lost | p50 | p95 | max |
|---|---|---|---|---|---|---|
| mxfix-1 | 946 KB (23.6 KB/s) | 14 of 120 | 106 | 2335 ms | 3096 ms | 3096 ms |
| mxfix-2 | 930 KB (23.2 KB/s) | 18 of 120 | 101 | 2329 ms | 3353 ms | 3353 ms |

Output flows the whole time (the app repaints ~4.7 times a second, which is what a
`read -t 0.25` loop does when keys are not arriving), and ~90 % of the typed keys
never produce a marker during the run. They are not lost outright: in the earlier
`/var/tmp/mx-1` run the pty flushed **4 685 queued bytes** into the capture at the
moment the payload exited and the terminal modes were restored - i.e. the keys sat
in the pty's input queue and were released at teardown.

**This is the "input dead, output alive" shape** bob's original report had, at a
scale that fits inside a 40 s boot. It is an input-lane problem, and the scheduler
cannot be its owner: the same storm shape delivers 56-204 keystrokes at p50 7-9 ms
under both schedulers when the reader is *not* in raw mode
([note 02](02-transport-or-payload-attribution.md),
[note 03](03-exoneration-arm.md)).

## The measurement defect this ticket started with (superseded numbers)

[Note 04](04-tui-arm-and-a-placeholder-trap.md)'s keystroke figures - p95 39-46 ms,
max ~1.2 s, "204 answered, 0 lost" - are **withdrawn**. The TUI payload used to
render the last key into every repaint (`KEY:<letter>`), so each of ~470 frames
re-emitted a probe letter: the tap counted 4 685 "echoes" for 305 probes, and the
pairing matched its own frame text instead of a round trip. That is why the same
payload reported "0 lost" in one batch and "277 lost" in another: both were
measurement artifacts of the same code. The fix (one `K<letter>` per delivered
key, nothing else in the frame) is what makes the numbers above mean anything, and
the fix is also what revealed the input-lane behaviour.

Two more arm defects found in the same pass, both now fixed:

- **`--schedstat on` never started the probe in TUI mode** (the probe was launched
  only in the storm branch), so two TUI boots produced no per-thread rows at all.
  No probe file went unnoticed because the arm reports `schedstat=missing` only in
  the report body, which the grep for scored lines does not show.
- The TUI branch's marker gate is now a literal `yes` comparison
  ([note 04](04-tui-arm-and-a-placeholder-trap.md)'s `$`-is-truthy trap).

## What comes next (ticket 08)

The next session has the instrument it needs: `--tui interactive --schedstat on`
starts the probe, so the rows around each late keystroke exist, and the pump's
input thread (`session-pty-port-input`) and its run_delay/reclaim state can be read
against the host's tap. The question to answer is *which hop* holds the keys -
the CLI's stdin lane, `PtyInputThread`, the port's input ring, or the pty's own
queue - and the earlier `PtyInputThread` defect (a pump parked in a blocking write
to a full PTY, fixed in `69baa5c4`) is the first thing to compare against, since
this looks like its sibling: a lane that only drains at teardown.
