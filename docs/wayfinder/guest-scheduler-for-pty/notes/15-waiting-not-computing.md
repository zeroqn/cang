---
label: wayfinder:note
ticket: 08-input-lane-latency-for-a-raw-mode-reader
---

# The 1.4 s sparse-output latency is *waiting*, not computing - and the cross-clock split was invalid

Live, 2026-12-06, one painter + the lock-step reader, `CANG_ATTACH_PROFILE=1`,
`--schedstat on`, `--pty=trace`. Evidence: `/var/tmp/prof-w1`, `/var/tmp/prof-w1t`,
`/var/tmp/tracew3/cang-terminal.trace`.

## What is measured, on one clock each

| reading | value | clock |
|---|---|---|
| keystroke round trip, 1 painter | **p50 1375-1401 ms**, p95 2427-3114 ms, max 4-4.8 s | host only (the arm's tap) |
| guest pump main thread | 0.62 s runtime / 55 s = **1.1 % CPU**, run_delay **0.00** | guest (schedstat) |
| guest reader thread | 0.66 s / 55 s = 1.2 %, run_delay 0.00 | guest |
| guest pty-input thread | 0.01 s / 55 s = 0.0 % | guest |
| host CLI: frames / bytes | 11 226 frames, avg **132 bytes**, max 1 397 | host (profile) |
| host CLI: write + read time | **81 ms + 71 ms** over 60 s, 10 048 writes | host |

So: **the pump is idle, the host is idle, and the frames are tiny.** Nothing here is
spending 1.4 s computing. The latency is waiting, and it scales *down* with more
output (274 ms at five painters, note 13).

## The invalid measurement (recorded so it is not repeated)

With `--pty=trace` I tried to split host-side from guest-side by pairing
`host-to-guest-pty-input` events (guest `ts_us`, epoch microseconds inside the guest)
with the tap's echo times (host ms) and with the probes' send times (host ms). It
reported `send->guest-input p50 203 ms`, `guest-output->host-echo p50 29 ms` against a
real total of p50 1401 ms - a sum that cannot add up, because **the two ends are on
different clocks**. A 45 s boot can drift well past the millisecond, and this guest has
no independent time source. The numbers from that pairing are discarded.

## What IS attributable, and what is not

- **Attributable:** ~300 ms, from three documented 100 ms floors - the pump's session
  loop (`session.rs:29`, `:650`), the reader thread's per-burst floor (`:852`, whose own
  comment says "measured at ~103 ms"), and the host CLI's stdin tick.
- **Unattributed:** the remaining ~1 s. Candidates, none yet separated: the relay's
  once-per-round handoff, the CLI's stdin→frame batching, and the port's flush being
  attempted only once per session-loop iteration (`session.rs:1009`).

## The next instrument, and why it is not another boot of this kind

The split needs **one clock on both ends**. The relay and the CLI are both host
processes, so host-side timestamps exist on the same clock as the tap: adding a
timestamped line in `crates/cang-console-pty/src/relay.rs` when a client's bytes are
forwarded, and in the CLI's stdin path when a frame is written, splits the path into
"host-side (measurable against the tap)" and "everything downstream (the guest, whose
clock is unusable for this)". That is a small source change plus one boot - and it is
the only way this question gets an answer.

Until then: **sparse output costs ~1.4 s per keystroke; the guest and the host are both
idle while it waits; ~300 ms is accounted for; the rest is unattributed.**
