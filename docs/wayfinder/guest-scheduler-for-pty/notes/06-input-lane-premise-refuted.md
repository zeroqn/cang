---
label: wayfinder:note
ticket: 08-input-lane-latency-for-a-raw-mode-reader
---

# Ticket 08's premise is refuted: the input lane delivers promptly, and "90 % lost" was a matcher on a one-to-many stream

Read-only plus four boots, 2026-12-06. Evidence: `/var/tmp/in-raw`, `/var/tmp/in-tr2`
(guest probe + `--pty=trace`), `/var/tmp/trws2/cang-terminal.trace`, and a VM-free
host test of the payload (`payload_test.sh`, 25/25 keys on a host pty).

[Note 05](05-input-lane-latency.md) claimed a raw-mode reader loses ~90 % of its
keystrokes with a ~2.3 s p50. **That claim does not survive the trace.** What the
evidence actually shows, in order:

## 1. Host to the guest's input path is prompt and complete

With `--pty=trace` the guest records every input frame it receives:
**100 `host-to-guest-pty-input` events**, one byte each, at the probe's exact
cadence (first at `…950056`, then `…950159`, `…950488`, `…950820` - ~330 ms apart
for a 300 ms probe). So the CLI's stdin lane, the relay, and the port's input ring
all deliver. The hop [08](../tickets/08-input-lane-latency-for-a-raw-mode-reader.md)
suspected first was never the problem.

## 2. The payload is not the problem either

The arm's TUI loop (`stty -icanon -echo min 1 time 0`, `read -rsn1 -t 0.25`,
marker per read) was run on this host under `script` (a real pty) and fed 25
letters at 300 ms: **25 received**, 46 repaint frames. And in the guest the payload
is the terminal's foreground process group, not a background one -
`/proc/self/stat` gives `pgrp=782 sid=782 tpgid=782` on `pts/0`, and `ps` agrees
(`bash 782 ppgrp 782 tpgid 782 tty pts/0`), so the line discipline is not holding
input for a non-foreground reader. That hypothesis is refuted too.

## 3. The app did read keys throughout the run - and that is what broke the matcher

The captured stream contains **269 `K<letter>` markers and the tap recorded 269
lines** for **107 typed keys**. So keys were being read and rendered all through
the run, roughly 2.5 markers per key. It is that multiplicity that makes the
arm's matcher fail: it pairs one probe to one echo, in order, and a stream with
more markers than probes misaligns, reports the excess as `lost`, and reports the
few matched pairs with an inflated round trip (p50 2.3 s). The `14 answered /
101 lost` of [note 05](05-input-lane-latency.md) is that matcher, not the path.

The marker design is what allows one-to-many in the first place: `printf 'K%s'`
after *every* successful `read`, and a `read -t` that can return without a marker
is not a lock-step protocol. A round-trip probe needs a *request/response* pairing
(a unique token per probe, echoed once) - the design the storm path already uses
(and which works there because the tty's own echo answers exactly once).

## 4. What is true, and what it does not say

- The TUI payload's own rate (~4.7 repaints/s, ~24 KB/s) is its **design**:
  `read -t 0.25` blocks a quarter second whenever no key arrives, then a 5 KB
  repaint follows and the loop sleeps 50 ms. That is a slow workload on purpose,
  not a slow path; the pump and its reader thread are correspondingly idle (0.13 s
  and 0.04 s of runtime in 38 s).
- Nothing here implicates the scheduler: the same host delivers 56-204 keystrokes
  at p50 7-9 ms to a reader that does not consume stdin, under both schedulers
  ([note 02](02-transport-or-payload-attribution.md) §, [note 03](03-exoneration-arm.md)).
- **The map has no measured PTY-path defect left.** Every anomaly this map
  chased has resolved to one of its own instruments: the `$`-is-truthy marker
  ([note 04](04-tui-arm-and-a-placeholder-trap.md)), the frame that re-emitted
  probe letters (note 05), the probe that never started in TUI mode (note 05), and
  now a one-to-many echo protocol. That is worth recording as the map's own
  finding: the effort spent on probe defects exceeded the effort spent on the
  hypothesis, and each defect produced a *plausible* wrong answer.

## What a next session should do instead

If bob still wants the interactive path measured, the instrument to build is a
**lock-step round-trip probe**: one unique token per probe (a per-probe id drawn
from a space the payload never emits), the payload echoing exactly that token once
per read, and a matcher that asserts one echo per id. Then p50/p95 mean what they
say. The measurement infrastructure, not the transport, is what this map has
proven to be missing.
