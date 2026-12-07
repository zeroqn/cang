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

## Correction: the smoke's detach check was broken, not the transport

An earlier version of this note said `scripts/smoke-pty-console.sh`'s detach check
failed "on this host, for HEAD too" and blamed host memory pressure. **That was wrong,
and the check was.** The task never died.

The check read the state **once**, immediately after `script` returned, and matched the
task id with `grep -F`. Two defects in that:

- **`cang ps` truncates its task-id column** with `…`, so matching the whole id finds
  nothing while the task is listed two lines above it. Every failing run's saved table
  shows the task as `running`.
- **One read at one instant** cannot tell "not registered yet" from "died later": the
  watcher that replaced it recorded the task `running` in 25 of 27 polls, from `+632ms`
  to `+10.8s`, on the HEAD build as well as this one.

Rewritten as a scored arm: a 250 ms watcher records `(t_ms, cang ps row)` for the whole
arm and keeps a live copy of the *worker's* log (a teardown deletes the directory that
log lives in), and the score comes from that state -

- PASS when the task is observed `running` and the last row still says so, quoting the
  observed window;
- FAIL `never registered as running in N ms of watching`, or FAIL
  `died after the detach: running at +Ams, gone by +Bms`, each dumping the table the
  check read and, if the task was seen, the worker's last lines.

Live, both builds: **14 of 14 checks pass**, mine and HEAD,
`observed running from +632ms to +10480ms` (HEAD) and `+654ms to +10243ms` (this build),
with the full reattach passing on both - a command run in the re-attached session, the
detached screen repainted into it, a clean second detach, and `cang kill` reaping it.

Bisecting this change against the old check was itself a lesson: variants that reverted
one half at a time all "failed", because they were measuring the instrument. What stopped
a correct change from being reverted was running the HEAD control; what explained the
"failure" was reading the state file the check's own watcher had written.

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

What the live runs say about them: the stream survives (byte agreement in every run),
and the interactive median is 2 ms against `--control`'s 0-1 ms floor. What they are
*worth* is measured below, and on this workload it is: not much, yet.

## Cost per byte: in the arm, and indistinguishable between the builds

A byte rate cannot price a per-frame cost: a storm that is not CPU-bound reports the
payload's pace. So the arm now turns the guest probe's per-thread `schedstat` runtime
into **`pump_mb_per_cpu_s`** - the PTY-path threads' (`session-pty*`, `cang-pty-*`)
runtime against the guest's own forwarded bytes (`pump_bytes`), run_delay excluded - and
proves the parser on a known fixture (two threads, 1.5 s of runtime) before spending a
boot, the way it already proves the tap.

Three paired storm runs, builds alternating so a slow host phase cannot land on one of
them (6 writers, 40 frames/burst, 50 ms quiet, 60 s, `--schedstat on`):

| pair | this build MB / pump-CPU-s | HEAD MB / pump-CPU-s |
|---|---|---|
| 1 | 43.81 | 41.43 |
| 2 | 38.49 | 38.87 |
| 3 | 45.76 | 43.03 |
| mean | **42.69** | **41.11** |

Pair-to-pair spread is ±8 %, the difference between the builds +4 %: **the per-frame
work this change removes does not show up as pump CPU per byte on this workload.** What
does show, in the same rows, is where the pump's runtime actually goes - the per-byte
normalizer and the 2000-row vt100 screen model (untouched here) plus the payload's own
pacing, against which three syscalls becoming one and one payload copy disappearing are
small. The first single-run pair (39.95 against 46.85) was noise; it is recorded so it is
not quoted later.

## The TUI lane's outliers are the host, not the build

In the same session the `--tui interactive` arm went from 0 lost probes with p95 3-7 ms to
about 25 % lost with p95 ~3.3 s and maxima near 5 s - **on both builds, and with the
guest probe off as well as on** (63 of 276 lost with `--schedstat` off, 74 with it on,
same honest p50 of 2 ms in both). Neither the probe nor either build owns that: a host
that has booted a dozen 13 GiB guests is a different host, and one TUI run cannot carry a
regression claim in either direction. What does hold in every run: **p50 2 ms** on both
builds, `--control` 0-1 ms.
