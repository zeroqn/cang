---
label: wayfinder:note
ticket: 08-input-lane-latency-for-a-raw-mode-reader
---

# The tap owns the pty master now - and the queue's append defect

Written 2026-12-07 on the closed map `guest-scheduler-for-pty`, to leave the next
session the instrument [note 19](19-the-latency-figures-were-my-harness.md) asked for,
and the defect the work on it found. **Nothing here was measured on a guest**: this
note records a host-only control and VM-free tests.

## What replaced `script`

`scripts/pty-master.pl` is now the whole host end of the console-port PTY path. It
allocates the pty itself (`/dev/ptmx` + `TIOCSPTLCK` + `TIOCGPTN`, because this host has
no `IO::Pty`), puts it in raw mode (no echo, no OPOST, no ISIG), sizes it, spawns the
launch with the slave as stdin *and* stdout, reads the master itself, types probes from a
fifo into the master, and stamps the send and the arrival in **one process on one clock**.
It keeps the output clock (`bytes=` in a counter file, rewritten atomically every 250 ms)
and a rotating capture tail, so nothing on the measurement path grows without bound.

`scripts/cang-pty-freeze-arm.sh` lost `script`, the typescript, the perl echo filter and
the two-clock join with the typist: its output clock is the tap's counter, its keystroke
quantiles come from the tap's own two stamps, and `--control` runs the same harness and
the same payload with no cang and no guest anywhere in the chain. The arm also proves the
tap *before a boot is spent*, functionally - real pty, real payload, two probes typed,
two answers required inside a round trip a host pty can produce - because the old tap was
"proved" by feeding it three synthetic bytes, which said nothing about the pty.

## The control, measured offline (2026-12-07)

`--control`, 40x120 TUI payload repainting every 50 ms, one host:

| run | probes answered | p50 | p95 |
|---|---|---|---|
| letter mode, 20 s | 60/60, 0 lost | 1 ms | 58 ms |
| ids mode, 12 s | 26/26, 0 lost | 0 ms | 1 ms |
| ids mode, 15 s | 33/33, 0 lost | 0 ms | 1 ms |

Note 19's host-only control *through `script`* was 845-910 ms p50, with 1.66 s on its
output leg alone. So the withdrawn figures are attributable to `script` and its perl
filter, not to "a payload writing into a busy pty" - which is what makes `--control`
worth running beside any cang run. The 58 ms p95 in letter mode is the payload's own
repaint tick (it sleeps 50 ms between draws), not the instrument.

## Live runs: the arm on a real guest, this build against the one before it

Four boots, one host, 60 s each, every run reclaiming its own task directory. HEAD here
is `d81119e0` built from a clean checkout (`cang-0.30.0` / `cang-static-…-0.30.0`), so
the comparison is the change and nothing else.

| arm | host bytes / 60 s | pump bytes | ratio | frames | keystroke p50 / p95 | lost |
|---|---|---|---|---|---|---|
| storm, 6 writers, this build | 779.1 MB | 747.1 MB | 1.04 | 280 757 | not scored (see below) | - |
| storm, 6 writers, HEAD | 824.8 MB | 785.6 MB | 1.04 | 307 290 | not scored | - |
| `--tui interactive`, this build | 1.436 MB | 1.389 MB | 1.03 | 938 | **2 ms / 7 ms** | 0 of 255 |
| `--tui interactive`, HEAD | 1.441 MB | 1.379 MB | 1.04 | 999 | **2 ms / 3 ms** | 0 of 249 |

Readings that hold:

- **The stream is intact** in every run: host bytes and the pump's own `bytes` agree to
  3-4 % (framing overhead), which is the property the cursor and the write changes had
  to preserve, measured end to end through a live guest.
- **No stall**, and zero lost keystrokes in the TUI arm on both builds.
- **Interactive latency is 2 ms p50** with a repainting payload - the first cang number
  in this corpus that is not the harness. It is also the number note 19 could not
  produce: the control (`--control`, no cang) is 0-1 ms p50, so the path costs about a
  millisecond at the median and the instrument is no longer the floor.
- **Burst throughput is noise**: this build 779-784 MB/60 s over two runs, HEAD
  675-825 MB/60 s over two. A 6-writer storm on a 28-core host never starves the
  writers or the pump, so the rate is the payload's, not the path's - the per-frame
  costs this change removes (a syscall per small frame, a payload copy, a memmove per
  32 KiB) do not move a byte rate that is not the bottleneck. What would move is pump
  CPU per byte ([note 03](03-transport-or-payload-attribution.md)'s 19.7 vs 18.8 MB per
  pump-CPU-second), and this arm does not measure it.

A storm cannot score keystrokes, and the arm now says so instead of failing the lane:
the generated writers never read stdin and the payload puts the guest's pty in raw
mode, so nothing answers a typed byte (measured: 0-1 answered out of ~190 on both
builds, with and without a host-side line-discipline echo). Keystroke scoring is the
`--tui interactive` arm with `--probe-mode ids`, where the payload paints the marker.

## The smoke's detach check is broken on this host, for HEAD too

`scripts/smoke-pty-console.sh` scores five transport facts and then a detach/reattach
lifecycle. On this host the transport half passes on every build (launch, port output,
`state=ready` with the pump's counters, the relay socket handed to the caller, the relay
thread), while **"the detached task kept running" fails** - the task directory is gone
within seconds of the client leaving.

That is not this change: the same check fails on the HEAD build built from a clean
checkout (`smoke-head` passed once, then HEAD failed twice - 13 GiB and 4 GiB guest RAM
alike), and a hand-driven detachment keeps the task in `cang ps` for the few seconds the
probe watches. The worker's log ends mid-balloon (`memory_reclaim … freed_kib=0`), so
the best available reading is host memory pressure killing the detached VM on a 16 GiB
host, not a transport defect - but it was not diagnosed, and **no claim about a
regression here should be believed until the check is made reliable**. A poller that
watches the state instead of reading it once is what showed this (the check's single
read after `script` returns is too early in some runs and too late in none).

Bisecting this change against the smoke's failure was itself a lesson: variants that
reverted one half at a time all "failed", because the check was failing for the
environmental reason above. The HEAD control is what stopped a correct change from being
reverted to satisfy a flaky gate.

## The defect this work found

`ByteQueue::push` (then `RelayBuffer::push`, shipped in `e874a318`) had a "reuse the
consumed prefix" branch: with `data.len() <= off` it wrote the new bytes at
`buf.len() - off` and reduced `off`. That writes the new bytes over the **tail of the
still-pending region** and then presents the *consumed* prefix as if it were pending, so
the far side receives earlier bytes again where the new ones belong. It reads as correct
only when the consumed and the pending bytes are the same byte - which is exactly what
the test that pinned it used (`[1u8; 4096]`, then `[2u8; 2048]`; both uniform).

The shape that reaches it: the console device accepts at most 32 KiB per write
(`virtio_console.c:858`), so after one 32 KiB write of a larger frame `off` is 32 KiB,
and the next `push` of a small frame - a keystroke - is inside the branch. A burst with
a keypress behind it is the reported workload.

Fixed by deleting the branch and letting compaction bound the slack (at most
`COMPACT_AT` = 64 KiB of consumed prefix, reset when the queue empties). The new tests -
`an_append_lands_after_the_bytes_still_pending` (`buffer.rs`, `relay.rs`) and
`a_partial_write_hands_over_the_rest_of_the_frame_in_order` (`port.rs`) - fail on the
pre-fix code (verified by restoring it) and pass after.

## What shipped beside it, and what each is worth

- **`ByteQueue`** (`crates/cang-console-pty/src/buffer.rs`): one queue for both halves,
  consumed from a cursor. The guest's `PortTransport` still drained `Vec::drain(..n)` on
  both directions, so every hand-over copied the frame's whole remainder: invisible for
  a keystroke, quadratic for a burst.
- **`write_frame`**: one `write` for payloads ≤ 256 bytes (a keystroke was three - tag,
  length, payload), two for larger ones, and `Data`'s payload borrowed instead of cloned
  (a full-payload copy per forwarded frame, in front of the frame's own copy).
- **The relay's port write** is attempted every round rather than only when the
  *previous* poll set reported `POLLOUT` - a set built before the client is read, so a
  keystroke waited an extra round for a writability report about bytes it had already
  produced.

What the live runs above say about them: the stream survives (byte agreement), and the
interactive median is 2 ms against a 0-1 ms no-cang floor. Their *size* is not measured -
`write_frame`'s saving is a syscall count (a host-only test counts the writes), the
relay's is one loop iteration no VM-free test can time, and the queue's is a memmove
volume that only shows as pump CPU per byte, which this arm does not sample.
