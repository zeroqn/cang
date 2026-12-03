# 06 - the host attach path: one writer, two lanes

Ticket [06](../tickets/06-host-attach-poll-set.md). The shipped host attach path
already drained the terminal off the reader's thread (`e4f8bbd9`), but **every
frame the CLI sent** went through one `Arc<Mutex<UnixStream>>`, so a data write
parked on a full socket held the lock that `Resize` and `Detach` needed.

## What changed

`InputSink` (`crates/cang/src/runtime/session/attach.rs`) replaces that mutex with
one writer thread and two lanes:

- **control** (`Resize`, `Detach`, the end-of-input byte): unbounded, and drained
  **first on every pass** of `drain_input_frames`, so a resize is never behind a
  data backlog;
- **data** (`Frame::Data`): a bounded queue (`INPUT_DATA_QUEUE_DEPTH = 64`), which
  is what a stalled socket parks.

Both `attach_stream_after_hello` entry points (the plain one and the `--daemon`
bootstrap) spawn it, and both join it and report the counters when stdin stops.

Counters, emitted as one `input_writer` trace event per session:
`data_high_water` (deepest data backlog) and `writer_blocked_ms` (time spent
inside a write that took over 500 us) - beside the existing `stdout_*`/`frame_*`
ones.

## What is pinned

`a_control_frame_jumps_a_data_backlog` drives `drain_input_frames` with a writer
that **parks its first write** until released, then queues four more data frames
and a `Resize` while it is parked. After release the decoded frames are: the
in-flight data frame, **the resize**, then the four remaining data frames - i.e.
the control lane jumped the queued data, and nothing was split or reordered.

## What is not

- The **single `poll` set** over stdin, the attach fd and the writer that the
  ticket also asks for: not done. Input still arrives on its own thread
  (`proxy_stdin` polls stdin), which is enough for the freeze question - the
  thread no longer holds a write lock - but it is not the one-loop shape.
- The **pressure-arm numbers**: they need a terminal and the herdr repaint-storm
  arm, which this harness cannot provide (the same gap notes/05 and notes/08
  record).
- The same code now serves both transports by construction (the sink sits above
  the socket), but only the vsock path has been exercised by the existing tests;
  the console-port path was measured end to end in [08](08-host-listener-and-relay.md).

## Pressure arm: what it measured, and what it could not

The map's ticket 06 asked for the `InputSink` counters under pressure: `data_high_water`
and `writer_blocked_ms` while a session backs up, plus proof that a `Resize` jumps the
backlog. Driven live (a launch inside `script`, 200-400 KB of input piped into it, a
payload that never reads stdin), the arm produced a real finding and no clean numbers:

```
host stdin frames sent to the guest: 45
frames the guest actually received:   4
arm exit code:                       124 (script killed it at its own timeout)
```

So the chain saturates exactly as designed - CLI lane -> relay buffer -> console port ->
PTY - and the guest trace stops producing events at that point. Two defects fell out of
it, both fixed and pinned:

- **The proxy parked inside a saturated lane past the stop flag.** `send_data_waiting`
  now checks the session's `active` flag, so the teardown that joins the proxy cannot
  wait for room that will never arrive (`a_parked_send_leaves_when_the_session_stops`).
- **The pump parked forever writing to a full PTY.** `write_all_retrying_would_block`
  polled POLLOUT inside the write, so a payload that stops reading stopped the pump
  serving anything at all - no output forwarding, no `reap_child`, and no exit report
  for a payload that had already exited (measured: the CLI still alive with its main
  thread in `unix_stream_read_generic`, waiting for an `Exit` frame that could no longer
  be produced). The port arm now writes what the PTY accepts and holds the rest
  (`write_pty_input_available`), retrying from its own poll set on POLLOUT, so the loop
  keeps turning (`unwritten_pty_input_is_handed_back_instead_of_parking_the_pump`).

The **counters themselves are measured deterministically** instead, since a VM cannot
give a stable number: `the_input_counters_report_the_pressure_a_stalled_session_applies`
fills the lane with a stalled writer and asserts the queue reaches its bound
(`INPUT_DATA_QUEUE_DEPTH` minus the one frame the writer holds). Control-before-data
ordering stays pinned by `a_control_frame_jumps_a_data_backlog`.

What the live arm still cannot answer: a *live* `Resize` during saturation. Changing the
pty's size from inside a `script` wrapper does not take effect (`stty` from a background
job of the same terminal reports `Inappropriate ioctl for device`), so the resize arm
needs a real terminal or a `TIOCSWINSZ` on the master from a helper that holds it.

## `cang exec` was broken on the console-port transport (fixed, live-verified)

Found while trying to look *inside* a saturated guest:

```
cang: failed to connect to cang exec socket '/tmp/cang-1000/e-<hash>.sock': Permission denied (os error 13)
```

The vsock readiness path repairs the exec socket after its attach handshake
(`repair_exec_socket_with_namespace_root`), but `wait_for_console_port_ready` -
which is the readiness path on the console-port default - repaired only its own
relay socket. The worker binds the exec socket as the guest's uid, so the unprivileged
CLI could never connect: `cang exec` was dead on the default transport, a regression
of the flip.

Both sockets are now handed over in the console-port readiness path. Pinned by
`console_port_arm_readiness_hands_the_exec_socket_over_too`, which records the chown
targets and requires the exec socket to be among them. Verified live immediately
after: the same task that refused now answers `cang exec`.

## The pressure arm, part two

With `exec` working, the same arm can be inspected from inside the guest. A 200 KB
burst piped through `script` now completes cleanly and reports its counters:

```
role=host event=input_writer data_high_water=1 writer_blocked_ms=0
```

i.e. with the pump no longer parking on the PTY write, the burst drains through the
lens without the CLI's writer ever blocking, and the payload's exit reaches the host.
The counters' *bound* behaviour (what happens when the lane really is full) is measured
by `the_input_counters_report_the_pressure_a_stalled_session_applies`.

Open, and named as a harness question rather than a product one: a 200 KB burst fed
from a pty this repository's own Python feeder owns (`/tmp/cang-arms/pty-pressure.py`,
kept out of the repo) leaves the CLI waiting for an `Exit` frame that the guest never
sends, while the same burst through `script` completes. The feeder differs in holding
the master itself and never closing it; until that is settled, the `script` arm is the
one to trust.

## Settled: the feeder question, and what it uncovered

The open question was whether a 200 KB burst fed from a pty the arm's own Python
feeder owns behaves differently from the same burst through `script`. Settled: the
feeder is not the difference, and neither is the transport.

**What the arm actually measured**, feeding a burst from a pty this process holds
(so the window size can change mid-flight):

| payload | fed | result |
|---|---|---|
| `sleep 15`, no input | 0 B | exits in 18.5 s |
| `sleep 15` | 20 KB | **hung** before the fix, exits in ~15 s after |
| `sleep 15` | 200 KB | exits in 18.2 s, 18.5 s (2/2) |
| `sleep 12` | 20 KB | 4/4 exit in ~15 s |

The hang was intermittent before the fix (1 of 3 at 20 KB) and reproduced as a
*pump that never reaped its payload*: the guest showed `sleep` as a zombie with
`ppid` = the pump, while two other pump threads sat in `S`. The pump was parked in a
write to a full PTY even though `POLLOUT` had been seen, because **the write handle
was blocking**: `POLLOUT` on a blocking tty does not promise room for a whole chunk.

Two fixes, in order, both pinned:

- poll the PTY before each write (`poll_pty_writable`, zero timeout) - not enough:
  the intermittent hang persisted, since a spurious `POLLOUT` still blocks.
- move host input onto a **dedicated thread** (`PtyInputThread`, the shape the vsock
  arm has always used): the pump hands frames over and never waits, the thread does
  the blocking write, and `shutdown` deliberately does not join it, because joining
  a thread parked in a PTY write would put the pump back where it started.
  Pinned by `the_pump_hands_pty_input_to_its_own_thread`.

The trace that named it, before the fix:

```
role=guest event=pty-input-backlog pending_before=45057 pending_after=45057 writable=false
```

i.e. 45 KB parked with the PTY never writable again.

**What this arm cannot decide, and neither transport can**: `bash -c '(timeout 8 head
-c 60000 | wc -c); sleep 2'` reports **0** bytes on the console port *and* on
`CANG_PTY_TRANSPORT=vsock`, while the PTY echoes the input back. So a piped payload
under a pty does not see the bytes its own line discipline echoes - identical on both
transports, therefore not a property of this map's transport flip. Recorded as its own
question rather than folded into this one.

### Correction: the "0 bytes" reading was this note's own harness

The paragraph above reports a piped payload counting 0 bytes on both transports and
calls it a separate question. It is not a product finding: the Python feeder breaks out
of its loop as soon as `child.poll()` reports an exit and stops draining the master, so
whatever the payload printed in its last moments - including `wc -c`'s own output - is
discarded. The trusted arm settles it:

```
$ ( sleep 9; printf 'hello-pty\n'; sleep 2 ) | script -q -e -c \
    "stty rows 40 cols 120; exec ./result/bin/cang --root --log-level info \
       --guest-init result-musl/bin/cang-guest-init -- \
       bash -c 'read -r line; echo GOT=$line; sleep 1'" /tmp/r/typescript.log
hello-pty
GOT=hello-pty
```

A payload's `read` gets the line and its echo comes back, so stdin delivery and payload
output are both fine on the console port. The rule this leaves: **a burst arm that holds
its own pty must drain the master until the child's output reaches EOF**, not until
`poll()` says the child exited; otherwise it will manufacture exactly this kind of
"payload saw nothing" finding. The `script`-driven arms in this note are the ones whose
numbers mean anything.
