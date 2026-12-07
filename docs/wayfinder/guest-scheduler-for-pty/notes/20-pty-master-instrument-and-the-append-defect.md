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

## The screen model: measured, implemented behind a const, and not shipped

`CANG_ATTACH_PROFILE=1` on a 45 s six-writer storm finally splits the pump's own work
(328 MB, 84 743 frames):

| stage | time | per frame |
|---|---|---|
| `vt100` screen model (`parser_total_us`) | **4.00 s** | 47 µs, max **33 ms** |
| frame write to the port (`frame_write_total_us`) | 3.16 s | 37 µs, max 30 ms |
| output normalizer (`normalize_total_us`) | 1.07 s | 13 µs |
| pty reads (reader thread) | 4.69 s | - |

So the parser is the largest term the pump pays, it runs *after* the frame write and
*before* the next round reads host input, and one 70 KB repaint frame blocks the pump for
33 ms. That is the corpus' lever 6, confirmed with its own instrument.

Implemented as the corpus prescribed: `crates/cang-guest-init/src/guest_init/runtime/
screen.rs` puts the parser on its own thread behind a bounded queue (8 batches), the
pump hands batches over with `try_send` and never waits, a drop is counted and reported
(`screen_drops` in the profile), a resize travels on the same queue so it lands where the
stream had it, an attach asks for a snapshot with a round trip so the repaint sees every
byte recorded so far, and the worker takes the same `INTERACTIVE_NICE` as the other
session threads. `SCREEN_MODEL_THREAD` is a build-time const; the inline model is the
shipped value and what every existing test drives (453 guest-init tests pass with it).

Three paired storm runs on this host said **not yet**:

| run | MB | pump CPU | MB/pump-CPU-s | parse | worst batch | drops |
|---|---|---|---|---|---|---|
| threaded (before the priority fix) | 431.5 | - | - | 15.45 s | **270 ms** | 246 |
| inline | 395.7 | - | - | 10.14 s | 22 ms | 0 |
| threaded | 401.1 | 8.14 s | 46.97 | 14.80 s | 25.5 ms | 127 |
| inline | 246.8 | 4.60 s | 51.13 | 6.99 s | 4.1 ms | 0 |

- **The first run was a defect in the implementation, not the design**: a nice-0 worker
  behind nice--20 producers was descheduled mid-parse (one 270 ms batch, 1.5x the parse
  cost per byte, 246 drops). Taking the session's `INTERACTIVE_NICE` cut the worst batch
  to 25.5 ms - still 5x the inline model.
- **Even fixed, it is not a win**: 9 % worse per byte in the paired run, parse cost per
  byte up rather than down (likely locality: the parser's working set is evicted between
  batches), and **127 dropped batches**, which is exactly the repaint quality this
  feature exists to provide.
- The host was too noisy to settle it: the same inline arm moved between 246.8 and
  309.7 MB per 60 s in two runs, and the TUI lane showed 25 % probe loss on both builds.
  A verdict needs a quiet host and five pairs, not two.

The shipped value therefore stays `SCREEN_MODEL_THREAD = false`, and the lever is left
out rather than shipped on a hopeful number - with the mechanism, its tests and its
counter in place for the arm that decides it properly. What the three runs *do* establish
is that the parse is a real 40 % of the pump's CPU and that moving it costs nothing in
correctness: the bytes agree (ratio 101-105 in every run) and the repaint still works.

## Allocation on the forwarding path: what it cost, and what it bought

Asked whether reducing allocation speeds the path up, the honest answer is a split one:
one stage got measurably cheaper, one removed the largest *count* of allocations without a
separate number, and two removed allocations that the frame path had already avoided.

What a forwarded frame allocated before, on the pump thread:

| # | allocation | where |
|---|---|---|
| 1 | one `Vec` per PTY read, 16 KiB (`buf[..n].to_vec()`) | reader thread, ~120 000/min in a storm |
| 2 | one `Vec` per coalesced batch | pump, once per frame |
| 3 | one `Vec::with_capacity(len)` per frame in the normalizer | pump, once per frame |
| 4 | `Frame::Data(payload)` - a move, not a copy, in Normalized mode; a copy in RawPassthrough | pump |

Now: the reader takes a buffer from a pool the pump refills (each chunk's buffer goes back
as soon as its bytes are copied), the coalescer appends into a buffer the pump keeps, the
normalizer appends into another (`normalize_into`, capacity reused), the protocol frames a
borrowed slice (`write_data_frame`), and the inline screen model parses the borrowed slice
instead of copying it (that copy was a regression from the screen-model commit). A
steady-state session now allocates nothing per frame.

Measured live, two paired 60 s storms (this build against its own parent, alternating):

| run | MB forwarded | normalizer | frame write | parse |
|---|---|---|---|---|
| before-1 | 506.4 | 3147 ms | 5458 ms | 11 624 ms |
| after-1 | 458.9 | **1695 ms** | 5683 ms | 12 664 ms |
| before-2 | 474.0 | 2140 ms | 5563 ms | 12 406 ms |
| after-2 | 554.5 | **1691 ms** | 5765 ms | 13 085 ms |

Per forwarded MB the normalizer falls from 4.5-6.2 us to 3.0-3.7 us - **35-40 % less**, and
the only stage that moved, exactly the one whose allocation was removed. Frame writes are
unchanged, as predicted: in Normalized mode that frame's `Vec` was already moved into the
`Frame`, so framing from a slice removes nothing there. Parse time tracks bytes, not the
build. Byte accounting is identical on both (guest forwarded vs host received 104-105 %,
the framing overhead) and no run stalled, so the recycling neither lost nor duplicated a
byte; a unit test pins that a recycled buffer carrying a shorter read never leaks the
previous read's tail into a frame.

Two corrections recorded rather than glossed:

- **`pump_mb_per_cpu_s` is the host-side PTY path, not the guest pump.** The guest pump's
  threads live inside the guest kernel's vCPUs (`init.krun`, excluded by the metric), so a
  guest stage timing and this metric are in different processes. Reading the two tables
  together, as if the guest's `normalize_total_us` were part of the host sum, adds up to
  more CPU than the host report shows - which is correct, and was a tempting wrong reading.
- **Allocation counts are not instrumented.** musl has no `mallinfo`, and a counting global
  allocator in the guest binary is a bigger change than the fix it would measure. The
  reader's recycling is therefore a mechanism plus its test, not a number; the normalizer's
  saving is the number.

## The screen model's history, and the size of the parse under a real load

Two candidates from the same list, priced:

**Screen-model scrollback (2 000 rows) is pure memory, and I had the mechanism wrong.**
The hypothesis was that a full-screen repaint scrolls once per line of every frame, and each
scroll copies a row into the history ring. Refuted by the crate's own code: `Grid::scroll_up`
does `scrollback.push_back(removed)` / `pop_front()` on a `VecDeque<Row>`, i.e. it moves row
*pointers*. Measured, three paired 60 s storms (history 2 000 vs 0): parse per forwarded MB
21.5 / 22.6 / 21.3 against 23.1 / 22.0 / 23.4 - no change, and nominally the *worse* way for
the no-history build, which is noise. So the only win is memory: `Cell` is a 22-byte content
array plus length and attributes (>= 24 B), and the model retained 2 000 rows x cols of them -
~5.5 MiB at 120 columns, ~3.8 MiB at 80 - for state nothing reads, since `snapshot()` renders
the visible screen, cursor, attributes and input mode only. Kept as a simplification with no
speed claim, pinned by a test that history never reaches the repaint panel.

**Two more allocation candidates, rejected with their sizes**: the pump's host-input frames
(`Frame::Data(Vec<u8>)` per keystroke) are ~1/s in the interactive arm and absent in a storm,
so they are not on the hot path; and `PortTransport`'s queue grows by amortized doubling to a
1 MiB bound, i.e. a handful of reallocations once per session against 500 MB forwarded.

**The parse is not an interactive cost at all.** The same profile on `--tui interactive
--probe-mode ids` over 40 s: 969 KB forwarded, 445 frames, parser **31 ms total**, normalizer
3.0 ms, frame writes 48.8 ms, and `screen_drops=0` - the parser is **0.08 %** of the session.
Per MB it is denser than the storm's (32 vs 21.5 ms/MB, escape traffic), but there is a
thousandth of the traffic. The "40 % of pump CPU" figure is the storm's shape - a payload
repainting 40 x 120 cells ~1 850 times a second - not the path's, and it is why moving the
parser to its own thread bought nothing measurable. No parse lever is worth pulling for
interactive latency; the keystroke path is where the milliseconds are.

## The input lane: the pump writes the keystroke itself

A keystroke reached the pty through the pump's frame read, a channel send, a thread wake and
then the write. The first two of those are what a lever can remove, and the instrument that
says how much they cost is the lane's own account - two intervals, stamped in the guest on
one clock: the hand-off (pump stamps the frame, the input thread sees it) and the write.

Before, on the threaded-only shape, in four interactive runs of 30-40 s:

| run | keystroke frames | hand-off per frame | write per frame |
|---|---|---|---|
| threaded-1 | 283 | 657 us | 223 us |
| threaded-2 | 287 | 396 us | 217 us |
| t200-threaded | 96 | 321 us | 268 us |
| earlier (in14) | 466 | 311 us | 221 us |

So the hand-off is 300-650 us of a keystroke's guest-side cost, comparable to the whole
write. Now the pump holds its own descriptor for the same master and writes the frame itself
when the tty takes it whole: hand-off **zero**, and nothing handed over at all.

| run | direct frames | hand-off | write per frame | handed |
|---|---|---|---|---|
| direct-1 | 287 | 0 | 207 us | 0 |
| direct-2 | 285 | 0 | 164 us | 0 |
| t200-direct | 100 | 0 | 222 us | 0 |

Per keystroke the lane falls from 540-880 us to 165-222 us: **350-650 us removed**, with
every frame of every run taking the direct route.

Three things make that safe rather than fast:

- **Ordering.** `pending` counts frames the thread holds and has not finished, so the pump
  writes directly only when nothing is queued ahead of it. A frame the tty takes only
  partly hands its *tail* over, and the next frame finds `pending > 0` and queues behind it.
  A resize is counted the same way, so a resize can never land behind a keystroke the pump
  wrote after it was queued.
- **The wedge.** The direct write needs a non-blocking master, so the requirement lives in
  `PtyInputThread::spawn` rather than in the caller: a lane spawned on a blocking master
  would park the pump on the first full tty, which is the 20 KB wedge this thread exists to
  prevent. Every handler of that description tolerates `EAGAIN` - the input thread's blocking
  writer, the reader (a wakeup that finds nothing is not the end of the stream), and the
  detached drain, which no longer "restores" blocking because the description is shared.
- **The fallback is unchanged.** A full tty still gets the remainder written by the thread
  that may park; the pump returns.

Two defects of my own, both caught by tests that already existed. Removing the mode
handling from `drain_detached_pty_output` (to stop it clearing the flag) left it reading a
*blocking* master before the session had a lane, so the repaint hung:
`output_queued_while_the_pump_waits_is_forwarded_without_the_poll_timeout` timed out and
`an_attach_repaints_the_detached_screen_and_wakes_the_foreground_group` sat for over 60 s.
And `the_pump_hands_pty_input_to_its_own_thread` hung for the mirror-image reason - it spawns
the lane directly, so the requirement had to move into `spawn`. Both are why the shape above
is what it is, and both now have their own tests: `a_keystroke_goes_straight_into_a_tty_that_takes_it`
and `a_full_tty_hands_the_rest_over_instead_of_parking_the_pump` (an 8-frame 16 KiB burst
against a payload that reads nothing: every pump call returns in under 100 ms, the tty takes
part of it, the thread parks with the rest queued, and nothing is counted twice).

**Not measured, stated plainly**: the live 20 KB wedge repro was not re-run this round, so
the wedge evidence is unit-level; and there is no round-trip number for this change, because
the probe lane was unusable on the host today - 65 of 73 and 71 of 138 probes lost with a
p95 of 4.4-4.5 s, on **both** builds, at both 100 ms and 200 ms probe rates. That is the
same host-state flake already recorded, and it hits both arms identically, so it bounds
nothing here and proves nothing either.

## The wedge, live: a 60 KiB stdin burst against a payload that reads none of it

The row from the previous entry ("unit-level only") now has an arm. `--wedge-burst N` makes
the tap write N bytes into the master once, three seconds in, in chunks that resume on
`EAGAIN`; the bytes travel the real lane (master -> launch's stdin -> the session's input
path), the launch keeps draining so the tap never blocks, and the payload - a storm, which
never reads stdin - takes none of it. Three runs of 30 s, 6 writers:

| run | burst written | time to hand it over | frames grown in the last 2 s | verdict |
|---|---|---|---|---|
| direct build | 61 440 | **240 ms** | 5 685 | PASS |
| threaded-only build | 61 440 | **1 003 ms** | 10 562 | PASS |
| control: payload stalls after one screen | 61 440 | 5 233 ms | **6** | **FAIL** (as designed) |

- **No wedge on either build**, which is the expected result - both have the input thread as
  the fallback - and now it is an observation rather than an inference.
- **The direct lane absorbs the same burst four times faster** (240 ms against 1 003 ms;
  228 ms in an earlier run). The host's writes into the pty stall exactly as long as the
  session's input path takes to accept them, so this is a second, independent effect of
  moving the write: burst intake latency, not just per-keystroke latency.
- **The row can fail, and proving that took a correction.** The first version asked whether
  `frames` *grew* in the last two seconds, and the control - a payload that had already
  stopped - passed it with six late frames. It now requires a floor (100 frames in two
  seconds) and reports the number it saw: 5 685 and 10 562 for the storms, 6 for the
  control. The control is `scripts/pty-wedge-stall-payload.sh`, kept for that reason.

What this does *not* show: it cannot reproduce the original intermittent 1-in-3 hang at
20 KB, because that build had no input thread to fall back on and no longer exists; and
"output kept flowing" is the observable signature of a pump that did not park, not proof
that no syscall on that thread ever blocked.

## The output leg, priced: there is no lever on it

The leg I proposed next was `cang-pty-reader` -> wake pipe -> pump -> port, with the same
question the input lane answered. Instrumenting it took two counters and gave a complete
bill, because the last stage of a round - the write into the console data port - had never
been measured either.

45 s storm, 6 writers, 386 MB forwarded, 110 313 frames:

| stage | time | share of the pump's own work |
|---|---|---|
| `vt100` parse | 8.59 s | 65 % |
| frame write (framing into the port's queue) | 3.38 s | 26 % |
| output normalizer | 1.16 s | 9 % |
| **port flush (the actual write to the data port)** | **0.08 s** | **1 %** - 0.7 us a round, max 687 us |
| pty reads (reader thread) | 4.44 s | - |

110 313 rounds in 45 s is 408 us a round, of which only 120 us is measured work. The rest is
not the pump: 386 MB in 45 s is 8.6 MB/s, which is what the pty and the payload deliver - the
pump is waiting for bytes that were never produced. That matches the earlier finding that a
storm's rate is the payload's and nobody starves six writers on 28 cores.

**The one number that would have been misread**: the reader->pump hand-off measures 82 us a
chunk, 12.1 s over the run, 42 % of the sum of all stages - and it is *not a cost*. It is the
time a queued chunk waits for the pump to take it, and the pump is busy or the pty is empty.
The input lane's identical-looking counter (`handoff`) meant the opposite: there the consumer
was an idle thread, so its number *was* the hop. Same instrument, opposite meaning; recorded
here so the two are not added together later.

Interactive, 30 s `--tui interactive --probe-mode ids`: 378 frames, port flush 2.1 us a
round, parse 41 ms for the whole session, and the output hand-off 568 us a chunk, max 72 ms.
With `status_stalls=0` for the entire run, that tail is **not** port backpressure - it is
unexplained, and the next step if it matters is to join a chunk's wait against what the pump
was doing at that instant (the round's own stages are all in the profile now, so that join is
possible without a new boot).

Verdict: no lever on the output leg. Every stage is either cheap (flush 1 %, normalize 9 %),
the payload's own shape (parse 65 %), or the pty's delivery rate; and unlike the input lane
there is no blocking hazard on it that a design change could remove.

