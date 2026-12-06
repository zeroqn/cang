---
label: wayfinder:note
ticket: 08-input-lane-latency-for-a-raw-mode-reader
---

# The guest's stage profile was never reported, and once reported it shows the pump's own work is ~63 ms

Two things in one: a real defect in cang's code, and the number it was hiding.

## The defect

`GuestAttachProfiler::report_to` was called from exactly one place -
`session.rs:925`, the **host-gone** branch. A session that ends because the *payload
exited*, or because the launch was killed, published no guest timings at all, which is
why three profiling boots found only the host's line (`role=host ...`) and none of the
guest's. Fixed by reporting on the child-exit path too (`session.rs:978`, just before
`finish_attach_profile`). No behaviour changes when the profile is off: `report_to`
returns early unless enabled.

## What the profile says

One boot, one painter, bounded reader, payload exits on its own (so the fixed path is
the one that runs). Guest stderr, `CANG_ATTACH_PROFILE=1`:

```
pty_readable=128 pty_reads=174 pty_bytes=32616 pty_read_avg_bytes=187
pty_drain_events=128 pty_drain_would_block_count=128 pty_drain_bound_hit_count=0
pty_drain_coalesced_events=40 pty_drain_coalesced_reads=46
pty_read_total_us=1804  normalize_parse_total_us=23431  normalize_total_us=4502
frame_write_total_us=57449  frame_write_max_us=17032  frames=128
```

- **The pump's own work is ~63 ms in total** (1.8 read + 4.5 normalize + 57 frame write)
  for 128 frames, 32 KB. Nothing like a second.
- **`pty_drain_would_block_count = 128` of 128 drains**: every drain finds no more data
  and returns to poll. The reader is event-driven and spends its life waiting.
- `bound_hit_count=0`: the 256 KiB coalesce bound is never reached, so coalescing is not
  what delays anything here.

So the ~1.4 s is **not** in the stages this profile measures: it is in the *waiting
between* events, and the guest profile now proves the pump is idle by measurement rather
than by inference (as [note 15](15-waiting-not-computing.md) could only say from
schedstat).

## Where the remaining second must be

The hops between events are: pty write -> app's `read` (immediate), app's write ->
reader wakes (POLL_TIMEOUT_MS floor), reader -> session loop (floor), session loop ->
port write (`frame_write_total_us` says the write itself is fast, so the cost is when it
is *attempted*, not how long it takes), port -> relay (host, 4 ms measured in
[note 16](16-downstream-of-the-relay.md)), relay -> client, client -> tap.

Three floors at 100 ms each account for ~300 ms. The unaccounted remainder is the
*interval* at which each of those floors repeats - a stage that waits two or three
floors because a wake is missed, or because the pty's own input path adds a wait the
profile does not time. That is now a tractable question: the profile names every stage
the pump times, and every stage is small, so the cost lives between them.

## Caveat on this boot's numbers

This boot is not a clean latency measurement: the payload exits by design after 50
reads, so the arm scored `probes=3 lost=56 p50 4138 ms` against a shrinking window
(33 KB forwarded). The **profile** is the boot's product, not the round trip; a clean
1.4 s figure stands from [note 16](16-downstream-of-the-relay.md)'s run.
