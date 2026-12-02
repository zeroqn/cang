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

