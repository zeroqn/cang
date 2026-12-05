# 17 · A frozen console-port session: what was refuted, what was measured, what will name it next

Date: 2026-12-04. Tree: `cang` at `25e45e24` (v0.29.2) plus the changes below.
Host: 28 vCPU, 17 GB, `localhost/cang:latest`, block root, default transport
(`cang-pty` console data port, no `CANG_PTY_TRANSPORT`).

Reported symptom (bob, v0.29.2): an interactive TUI session froze - **both
directions dead, no echo** - intermittently, no evidence kept. The suspicion was
the console tx thread's `assert_eq!(n, desc_len)` (`deps/libkrun`,
`virtio/console/process_tx.rs:32`).

## 1 · The short-write assert is not reachable on this path [REFUTED]

`process_tx` asserts each descriptor wrote its full length, and vm-memory issues
**one** `libc::write` (`vm-memory-0.18.0/src/io.rs:262-275`), so a short write
would panic the tx thread. Measured on this host with AF_UNIX `SOCK_STREAM`
pairs, a non-blocking sender whose peer has partial room:

| writer chunk | `send` returns | outcome |
|---|---|---|
| 4 KiB | full | 0 short in 300 writes (17 EAGAIN) |
| 32 KiB | full or **EAGAIN** | 0 short in 300 writes (179 EAGAIN) |
| 64 KiB | short (36544) | 88 shorts |
| 128 KiB | short (36544, 109632) | 92 shorts |
| 32 KiB, `SO_SNDBUF=8192` | short (8064) | 150 shorts |

A short count appears only when the write exceeds what the socket can ever take
in one go (~36 KiB at the default buffer). The console port caps every write at
**32 KiB** (`virtio_console.c:858`, one `sg_init_one` per `write`), so the assert
cannot fire from cang's pump. It stays a latent hazard for any future caller that
writes more per descriptor - it is not this freeze.

## 2 · What the shape of the freeze rules out

- **The relay cannot die mid-session.** The device never drops the port's fds when
  a host end goes away: it queues a `PORT_OPEN 0` control message
  (`console_control.rs:109-117`) and the rx thread keeps the fd. So the worker's
  relay is not terminated by a client leaving, and any death of it would be its
  own panic.
- **A pump panic would not be a freeze.** `cang-guest-init` is the image
  entrypoint (`nix/image/config.nix:83-87`), so a panic in the pump thread takes
  PID 1 down, libkrun's init exits, and the guest reboots or dies loudly. bob saw
  a silent freeze.
- That leaves a pump that is *parked or spinning*, or a host-side thread that is
  parked - three states that were indistinguishable from outside, which is what
  §4 fixes.

## 3 · The path sustains ~24-32 MB/s and does not wedge under a repaint storm

Arm: `scripts/cang-pty-freeze-arm.sh` (new) - one guest, a 40x120 full-screen
repaint storm written by a shell builtin loop, `stty` on the host pty so the storm
geometry matches, cang's tracing redirected off the pty, the output capture
bounded and deleted at the end.

| run | storm | host bytes | pump `frames` | pump `bytes` | stall episodes | frozen ≥ 2 s |
|---|---|---|---|---|---|---|
| `/var/tmp/pty-freeze-2` | 80 s | 2,529,054,720 | 607,207 | 2,466,508,410 | 15 | no |
| `/var/tmp/pty-freeze-7` | 100 s | 2,385,010,688 | 583,127 | 2,332,240,453 | 1 | no |

Two independent clocks - the host's typescript size and the pump's own `bytes`
counter - agree within 2.2-2.5 % (framing overhead), and `age_ms` stayed `0`
throughout in both runs: the pump was never idle. Sampling at 365 ms found no
interval in which the output stopped growing.

Limits: this is a synthetic payload with synthetic pacing; it says the *path* does
not collapse under maximum-rate output. It does **not** reproduce bob's freeze,
and it cannot speak for an interactive TUI's event pattern (idle periods,
keystrokes, detach/reattach), which is what the next arm must cover.

**Baseline worth keeping:** ~24 MB/s sustained end to end (guest PTY -> pump ->
console port -> relay -> CLI -> sink) at ~5,800 coalesced frames/s. This is the
first throughput number for the port transport; every earlier figure in this
corpus was measured on the retired vsock arm.

Backpressure is exercised but brief: 15 (then 1) outbound `PortFlush::Stalled`
episodes per run, i.e. the console tx ring went full and recovered inside one
sample. The relay's one `RELAY_READ_CHUNK` read plus one write per poll round is
what makes that possible - the drain-to-empty change (the vhost-user branch's
habit) targets exactly this.

## 4 · The pump now publishes its state where the host can read it [CHANGE]

`crates/cang-guest-init/src/guest_init/runtime/pump_status.rs` (new) keeps the
existing readiness contract and adds the pump's own account to
`/run/cang/pty-port.status` - host-visible at
`<task>/{rootfs-btrfs-snapshot,prepared-root}/status/pty-port.status`:

```
state=ready
port=cang-pty
device=/dev/vport0p1
pump=attached
frames=583127
bytes=2332240453
stalls=1
age_ms=0
```

- one write per 2 s (and immediately on a state change), atomic replace, last body
  wins - so the file is the same size for a long session and a freeze cannot be
  mistaken for a full disk;
- `pump=` ∈ `idle | attached | detached | host-gone | exited`, plus
  `starting`/`failed` from the readiness handshake;
- `host-gone` is the `PORT_OPEN 0` state: the device saw the *host end* of the
  port go away, which a client detach does not cause (`detached` is that case), so
  it names a relay or worker that dropped its fds;
- a panic hook writes `state=failed / reason=panic / thread= / message= /
  location=`, so a dead pump names the thread that died in the file instead of
  vanishing into a console nobody keeps.

`docs/diagnostics.md` has the reading instructions ("Diagnosing a frozen PTY
session"): `age_ms` advancing with frozen counters is a live pump with nothing to
forward (host lane); everything frozen is a pump that stopped; the file stopping
altogether is a pump that is gone.

## 5 · Harness defects found while building the arm (kept as rules)

- An inline `/proc` thread census was a **4.5 s blind window every cycle** - wider
  than the stall it was looking for. The census now runs beside the sampler.
- Truncating the typescript to bound disk use is wrong: `script` keeps its own
  file offset, so the file refills as a **sparse hole** at that offset and `stat`
  reports a size nobody wrote. Two clocks disagreed (pump 2.87 GB vs harness
  435 GB) and the harness was the liar. The capture is now capped by a
  free-space guard and deleted at the end, keeping only its tail.
- A stall detector armed at t=0 fires on guest boot. It arms on the first output.
- `strings` is not installed in this devshell; a `grep -c` over its missing output
  is a 0 that means nothing. Verify a build includes a change with
  `grep -ac 'the literal' <binary>`.

## 6 · Concurrency is the axis that reproduces it [MEASURED, intermittent]

bob's objection to the storm arm was right: one stream is not the workload. A
multiplexed session is several full-screen writers on **one** tty, each painting in
bursts. The arm now does that (`--apps N --burst-frames N --quiet S`, all writers
on the same tty) and types into the session while it storms, timing each keystroke
on one clock.

Keystroke round trip = host pty write -> CLI stdin -> frames -> relay -> port ->
pump -> PTY -> line-discipline echo -> the same path back -> the host's own tap on
the CLI's stdout. No guest/host clock pair, so no skew to argue about.

| boot | apps x frames | output | pump frames | keystroke p50 / p95 / max | lost | freeze |
|---|---|---|---|---|---|---|
| `pty-multi-10` | 6 x 40 | 982 MB / 90 s | 343,355 | 12 / 2378 / 6656 ms | 0/166 | no |
| `pty-scx-on-2` | 8 x 60 | 1.49 GB / 110 s | 523,960 | **8 / 18 / 404 ms** | 0/196 | no |
| `pty-multi-11` | 8 x 60 | 1.01 GB | 357,890 | (matcher broken) | — | **yes, at 79.5 s** |
| `pty-multi-12` | 8 x 60 | 94.8 MB | 24,404 | — | — | **yes, VM died at 17 s** |

Three things to read off it:

1. **Steady state is healthy.** p50 8-12 ms, p95 18-33 ms with 6-8 concurrent
   writers, ~13-16 MB/s, hundreds of thousands of coalesced frames. The
   interactive path is not slow under concurrent load.
2. **The `pty-multi-10` tail is the launch, not the path.** Its probes 0-13 read
   6656, 6131, 5603, 5067, 4537, 4006, 3470, 2913, 2378, 1849, 1311, 776, 247,
   **13** ms - a clean linear ramp to a single instant, i.e. everything typed
   before the session was ready came back at once. The arm now excludes the
   pre-ready window (`pre_ready=`) from the quantiles; quoting that tail as
   latency would have been a harness artefact reported as a transport defect.
3. **Roughly half the concurrent boots freeze**, and one of them names its cause
   in the guest kernel:

   ```
   [ 9.87] sched_ext: BPF scheduler "bpfland_1.1.4_x86_64_unknown_linux_gnu"
           disabled (runnable task stall)
   [ 9.88] sched_ext: bpfland_...: bash[859] failed to run for 7.516s
   ```

   A guest task did not get CPU for 7.5 s. That is the shape of the reported
   symptom - output and echo both stop, for seconds - and it is *not* the
   transport: in that boot the pump's counters stopped advancing and its status
   file stopped being rewritten (a starved pump thread, not a stalled port).

   **Do not conclude `--scx` is the cause.** The same storm with `--scx on` died
   once (`pty-multi-12`) and survived once (`pty-scx-on-2`), and `--scx off`
   survived once. n=1 per arm supports nothing; the freeze is intermittent, which
   is why it needs a repeated campaign (several boots per arm, `--scx on|off`) and
   not another single run.

The arm now greps `sched_ext|Oops|BUG:|Call Trace|panic` out of the preserved
task's `helper.stderr.log` at a stall (the guest's kernel messages land there
through the console port), so the next freeze names a kernel-side cause if it has
one, instead of leaving it to be inferred from a frozen byte count.

## 7 · Measurement hazards this arm now checks itself against

Every one of these produced a wrong number before it was fixed, and each is now
guarded:

- **A missing tool is not a negative.** `strings` is not in the devshell; `grep -c`
  over its empty output read as "the change is not in the binary". `grep -ac` on
  the binary is the check.
- **A payload that does not parse prints nothing.** `[ "$i" -le 40; do` (a missing
  `]`) turned `repaint` into an empty string: the launch booted, served, and wrote
  nothing for 90 s. The arm now runs `bash -n` on the payload before booting.
- **The probe alphabet must be absent from the storm.** A 26-letter alphabet
  matched the storm's own `ESC[..H`/`ESC[2J` 2,513 times against 163 probes; 24
  letters (no `H`, no `J`) plus a check that the payload emits none of them is the
  rule.
- **A tap must not be line-oriented nor re-reading.** `grep -o` on a stream with no
  newlines exhausted memory; a scanner that re-read `tail -c +N` of a 1 GB capture
  reported its own lag as latency (p50 91 ms, p95 3.6 s - all harness). One perl
  filter on fixed-size reads, self-tested on three bytes before the boot.
- **A multi-process tap can die quietly.** `tee | grep | while read` left the
  capture frozen at 4.5 MB while the guest forwarded 614 MB.
- **A token can tear.** Six writers interleave their output with the echo, so
  `Z0018Z` arrives as `Z0`, a frame, `018Z` and scores as a lost keystroke. One
  byte cannot tear.
- **A repeating token needs a time window.** Letters cycle every 24 probes, so one
  misalignment matched an echo from the previous cycle: `-12.9 s` round trips,
  exactly one cycle long. A match must arrive after its probe was typed and within
  5 s.
- **The capture must be bounded, and truncation is not bounding.** `script` keeps
  its own file offset, so truncating from outside refills the file as a sparse
  hole: `stat` reported 435 GB for 2.9 GB of payload. The capture is capped by a
  free-space guard, deleted at the end, and its tail kept.
- **A stall detector must arm on output.** Armed at t=0 it fires on guest boot.
- **An inline /proc census is a blind window.** It forked per thread and cost
  4.5 s per cycle - wider than the stalls being looked for - so it runs beside the
  sampler now.

## 8 · The paired campaign: `--scx` costs throughput, and does not explain the freeze

Ten boots, alternating `--scx on` / `off`, same concurrent storm (8 apps x 60
frames, 50 ms quiet, 110 s, 500 ms keystroke probes), interleaved so host warm-up
cannot favour one arm. Evidence: `/var/tmp/camp/summary.tsv`.

| arm | boots | output (mean) | min-max | pump frames (mean) | p95 | lost probes | freezes |
|---|---|---|---|---|---|---|---|
| `--scx on` (bpfland, the default) | 5 | 1.585 GB | 1.362-1.711 | 568,156 | 23.0 ms | 5.2 | **0** |
| `--scx off` (fair scheduler) | 5 | 1.820 GB | 1.673-2.032 | 665,414 | 16.6 ms | 3.0 | **0** |

Two findings, and one that is absent:

1. **`--scx off` forwards ~15 % more and holds a ~6 ms better p95**, paired across
   five boots each, every boot of both arms completing. This is the first paired
   number on the guest scheduler for this workload, and it does not favour
   bpfland: the earlier-deadline policy buys nothing measurable here and costs
   throughput and interactive tail latency.
2. **The freeze did not reproduce in 10 boots.** So the earlier single-boot
   correlation (one storm boot dying with `sched_ext: ... disabled (runnable task
   stall)`) proves nothing about causation and must not be written as a cause.
   What survives from it is narrower and still real: *bpfland itself declared it
   had starved a task for 7.5 s* in a guest of this shape, and the kernel then
   disabled it - a scheduler that can do that once under this workload is a
   plausible freeze mechanism, not a demonstrated one.
3. Keystroke p50 is 7-8 ms in **both** arms with 8 concurrent writers, so the
   interactive path's median is not scheduler-sensitive; what moves is the tail
   (p95 23 vs 17 ms) and the byte rate.

`lost` counts probes whose echo did not arrive after the probe was typed within 5 s
(mean 3-5 of ~198 per boot, all boots). That is a matching-noise floor as much as
a delivery floor - the probe alphabet repeats every 24 keystrokes and the matcher
looks one arrival ahead - so treat single-digit `lost` as "nothing was dropped",
not as a measurement of the input lane.

Open, in the order the data wants: a longer campaign (more boots, longer storms)
to catch the freeze again now that the dump carries the kernel lines; then the
relay's drain-to-empty, which 1-15 outbound stall episodes per storm boot make
worth its ~15 lines; then the question this campaign raises for the product -
whether `--scx` should default to `off`.

## 9 · The relay's cursor and drain-to-empty: a copy removed, no measured speedup

`crates/cang-console-pty/src/relay.rs` forwarded one `RELAY_READ_CHUNK` (16 KiB) per
poll round and consumed each queue with `Vec::drain(..n)`, which shifts everything
still queued. Handing 16 KiB out of a full `RELAY_BUFFER_LIMIT` (1 MiB) queue
therefore copied ~1 MiB: 64 bytes of copying per byte forwarded, growing exactly
when a queue did. The relay now consumes from a cursor (one copy per 64 KiB of
consumed prefix), reuses the consumed prefix for new appends, drains reads and
writes to `EAGAIN` rather than one chunk, and keeps the same 1 MiB bound and the
same backpressure rule (`room()` gates both the poll set and the read loop, so a
slow far side still stops its source).

Measured A/B, the arm's 8-writer storm on this host, `--scx on`, two boots after
the change against the campaign's five boots before it:

| | output mean | pump frames mean | p50 | p95 |
|---|---|---|---|---|
| before | 1.585 GB | 568,156 | 8 ms | 23.0 ms |
| after | 1.591 GB | 577,360 | 8.5 ms | 23.5 ms |

**Nothing changed end to end**, which is what the queue depths predict: the pump
reported only 1-15 outbound stall episodes per boot and recovered each inside one
sample, so the queues are short and the memmove was real but never binding. The
change is a removed O(queue) copy and fewer `poll` syscalls per burst - worth
keeping for the day a client is slower than the guest, not a speedup to claim
today. Recorded here rather than in a commit message alone because "we removed a
quadratic cost" and "it got faster" are different statements, and only the first
one is measured.

The tests that ship with it pin the invariants rather than the speed: a full
buffer's cursor hands bytes over byte-exact with no copy of the queue behind it,
the consumed prefix is reused so an append does not grow past the limit, `room()`
reaches zero and comes back, and a burst wider than one chunk crosses the socket
whole. None of them would fail on the old relay (it was correct, only wasteful) -
they pin the new shape against regression, and the numbers above say what the old
shape cost: nothing measurable on this workload.
