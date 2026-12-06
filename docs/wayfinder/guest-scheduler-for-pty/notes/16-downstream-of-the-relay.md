---
label: wayfinder:note
ticket: 08-input-lane-latency-for-a-raw-mode-reader
---

# The 1.4 s is downstream of the relay: host-side input cost is 4 ms, the rest is inside the guest

Live, 2026-12-06, one painter + lock-step reader, with a **host-clock** timing line added
to the relay on both directions (`CANG_PTY_TIMING_LOG`, shipped as a gated diagnostic;
`crates/cang-console-pty/src/relay.rs`). Evidence: `/var/tmp/relay-timing.tsv`,
`/var/tmp/timing-w1`, and the arm's report.

## The split, all three timed on the host clock

| hop | p50 | p95 |
|---|---|---|
| probe sent -> relay forwards it to the port | **4 ms** | 511 ms |
| relay forwards it -> the echo reaches the host | **1431 ms** | 2638 ms |
| total (send -> echo) | 1435 ms | 3149 ms |

That is the first *valid* split of this question: the relay, the CLI and the keystroke
tap are all host processes, so these differences are one clock's arithmetic. Result:
**the host side of the path costs 4 ms at the median and the remaining 1.43 s is spent
after the relay's write - inside the guest** (port -> pump -> pty -> app -> back ->
port), where [note 15](15-waiting-not-computing.md) already showed the threads are idle
(1.1 % CPU, `run_delay` 0.00).

Note the p95 on the first hop (511 ms) against its p50 of 4 ms: the host-side upstream is
usually immediate but occasionally queues, which is a separate, smaller problem.

## What this rules out

- Not the CLI's stdin lane, not the relay's handoff to the port, not the host's write
  cadence: 4 ms.
- Not CPU starvation in the guest, and not the pump's arithmetic: 1.1 % CPU, and the
  host profile shows 11 226 frames of 132 bytes written in 81 ms.
- Therefore the ~1.4 s is **waiting inside the guest**, between the port's input ring and
  the port's output ring.

## What it leaves, and the honest state

The known 100 ms floors (session loop, reader thread's per-burst floor, CLI stdin tick)
account for ~300 ms; the remaining ~1.1 s is unattributed. The guest's own stage profile
(`normalize_total_us`, `frame_write_total_us`, `pty_read_total_us`) would name it, but
**that line was not found in any of the boot's artifacts** - not in `helper.stderr.log`,
not in the console log, not in `/workspace` - so either it needs a different switch than
`CANG_ATTACH_PROFILE=1` in this build, or it is emitted only at teardown on a path this
boot did not take. That is the next thread to pull, and it is a one-line question to the
pump's own code rather than another boot.

## What ships from this

`relay.rs` gains `timing_log()`: off unless `CANG_PTY_TIMING_LOG` is set, one line per
forwarded chunk with the host timestamp, both directions. It is the first diagnostic in
this effort that measured the path without trusting a guest clock, and it turned a
1.4-second mystery into "somewhere after the relay's write".
