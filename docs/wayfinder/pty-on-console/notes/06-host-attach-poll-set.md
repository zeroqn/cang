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
