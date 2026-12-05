---
label: wayfinder:prototype
title: Which hop holds a raw-mode reader's keys? Input arrives late and lossy while output flows
status: open
blocked_by: []
claimed_by: ""
---

## Question

A TUI that reads keys in raw mode receives host input **late and lossy** on the
console port, while output flows normally: 14-18 of 120 keystrokes produce a
round trip inside a 40 s boot, p50 2.3 s, and the rest are released in one flush at
teardown ([note 05](../notes/05-input-lane-latency.md), `/var/tmp/mxfix-1`,
`/var/tmp/mxfix-2`). A storm that does not read stdin delivers 56-204 keystrokes at
p50 7-9 ms under both schedulers, so the difference is the reader, not the CPU.

Find the hop. The candidates, in the order the code puts them:

1. **the CLI's stdin lane** (`crates/cang/src/runtime/session/attach.rs`): the
   writer threads, the 5 ms `MSG_PEEK`-ish timeouts and the 100 ms stdin filter -
   a lone byte passing a partial CSI waits up to the tick;
2. **`PtyInputThread`** in the guest pump (`session.rs`, ~:1055) - the thread that
   does the blocking write to the PTY master, and the subject of the earlier defect
   `69baa5c4` where the pump parked in a write to a full PTY. This looks like its
   sibling: a lane that only drains at teardown;
3. **the port's input ring** (`crates/cang-console-pty/src/port.rs`): depth 4, the
   `PORT_OPEN`/HUP mutes, and its stall semantics;
4. **the pty's own input queue**: a raw-mode slave with a full queue parks the
   master's write - and the 4 685-byte teardown flush suggests exactly that queue.

Method: `--tui interactive --schedstat on` (now starts the probe in TUI mode too),
`--probe-ms 300`, 40-60 s; the probe's per-thread `run_delay` against the host tap's
per-key timestamps says whether the guest thread was runnable-but-starved (never
seen so far: 0.3 %), blocked in a write (`wchan`/no run_delay), or simply not woken.
Compare with `--scx off` on one boot as the control that keeps the scheduler out of
it.

The answer names the hop, quotes the probe rows and the tap timings, and - if the
fix is small and in cang's own code - lands it with a VM-free test. This ticket is
about the *input lane*, not the scheduler, and if it swallows the map's remaining
purpose then say so: [06](06-ship-decision.md) would close on "no scheduler
change" and this becomes the finding that matters.

Budget: 4 boots.

## Resolution

_(resolved with the named hop, the probe rows, and the fix or the refusal)_
