---
label: wayfinder:note
ticket: 08-input-lane-latency-for-a-raw-mode-reader
---

# Sparse-output keystroke latency: a 100 ms poll floor is real, but it does not explain 1284 ms

Follow-up on [note 13](13-concurrent-tui-latency.md)'s inversion - the same reader got
**1284 ms p50 with one painter and 274 ms with five**. Source read, no boots.

## What the code says

The guest pump's session loop polls with a **100 ms** timeout:

- `POLL_TIMEOUT_MS = 100` (`crates/cang-guest-init/src/guest_init/runtime/session.rs:29`),
  used by the session loop (`:650`), the handshake (`:802`) and the burst path (`:867`);
- the code itself records the consequence: *"put a `POLL_TIMEOUT_MS` floor under every
  burst - measured at ~103 ms"* (`:852`).

So a small, isolated write can wait up to one poll interval before the loop notices and
flushes it - and when output is continuous (five painters) the loop is never idle, so
the floor does not apply. That is a real mechanism and it explains the *direction* of
the inversion.

## The number it does not explain

| painters | output / 60 s | p50 | p95 |
|---|---|---|---|
| 0 | **0 bytes** (arm void: nothing forwarded) | - | - |
| 1 | 1.4 MB | **1284 ms** | 2411 ms |
| 3 | 4.3 MB | 447 ms | 856 ms |
| 5 | 7.0 MB | 274 ms | 506 ms |

1284 ms is ~13 poll intervals. Stacking the known floors - reader thread 100 ms
(`:852`), session loop 100 ms (`:650`), the relay's own poll round, the CLI's stdin
filter tick (up to 100 ms for a partial escape), and the round trip - reaches a few
hundred ms at most, not 1284. **So the 100 ms floor is a contributor, not the
explanation**, and the rest is unaccounted for in source.

Two more candidates the numbers cannot separate yet:

- the **relay**'s per-round chunking (`RELAY_READ_CHUNK`, one 16 KiB write per poll) on
  the host side of the port;
- the **port's** `flush_queued` schedule (`crates/cang-console-pty/src/port.rs`), which
  is only attempted once per session-loop iteration (`session.rs:1009`).

## What would separate them (and what it needs)

`CANG_ATTACH_PROFILE=1` already emits per-stage timings in the pump
(`normalize_total_us`, `parser_total_us`, `frame_write`), and `--schedstat` gives the
reader/loop threads' runnable-vs-running time. Neither is available in
`--payload-script` mode, because the arm's guest probe lives in its *generated* payload -
so the first step is to inject the probe into script payloads too (small arm change),
then run `1 painter` boots with profiling on and read which stage owns the 1284 ms.

Until that lands, the honest statement is: **sparse output costs hundreds of
milliseconds to a couple of seconds, the pump's 100 ms poll floor is part of it, and the
rest is not yet attributed.** That is a lead worth a session, not a conclusion, and it
is the first line of enquiry in this effort that speaks to bob's original report rather
than refuting a scheduler theory.
