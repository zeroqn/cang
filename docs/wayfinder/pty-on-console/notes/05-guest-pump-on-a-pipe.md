# 05 - the guest pump on a pipe: what the prototype does so far

Ticket 05, prototype. This note records the first half: the transport module and
the semantics the pump must honour, all taken from the pinned kernel rather than
assumed, plus what is still owed.

## What exists now

`crates/cang-guest-init/src/guest_init/runtime/pty_port.rs` - `PortTransport`, a
console-port transport with framing built in. Seven unit tests, no VM needed:

- a frame split across two reads decodes whole, keeping the partial in place;
- several frames in one read come back in order;
- a closed host shows up as a **zero-length read** (`PortRead::HostGone`);
- a stalled flush counts **one episode** (not one per retry), keeps the frame
  queued, and resumes to `Drained` once the sink drains - the received bytes are
  the whole frame, decodable;
- `poll_events` asks for `POLLOUT` only while bytes are queued;
- `Drop` restores the `O_NONBLOCK` state it found (verified through a duplicate
  descriptor, so the check survives the fd closing);
- an oversized frame header is refused rather than allocated for.

## The three kernel facts the module encodes

1. **One opener.** A second `open()` is `EBUSY` (`virtio_console.c:1078-1086`),
   measured live (arm `ebusy-4`). So the pump owns the conversation; there is no
   second client to accept, and a re-open on reconnect is not possible while the
   old fd lives.
2. **Detach is a zero-length read.** `port_fops_read` returns 0 when
   `!host_connected` and nothing is queued (`:782-792`); under `O_NONBLOCK` it
   returns `EAGAIN` while the host *is* connected (`:790-791`). `POLLHUP`
   (`:1012-1013`) is the second signal, `SIGIO` the third. `-ENODEV` is only the
   guest's own close.
3. **A full tx ring returns a zero-length write.** `send_buf` frees the buffer
   when `virtqueue_add_outbuf` fails and returns `in_count = 0` (`:640-700`), and
   `port_fops_write` returns that count. So a write of 0 means "not accepted",
   never "a partial frame went through" - the queue keeps the bytes and the
   episode is counted once.

## Counter names (the ticket's "named condition")

- `PortTransport::stalls()` - stall **episodes**: one per transition into
  `Stalled`, so a wedged pipe reads as a number, not as a silent park.
- `PortTransport::queued_bytes()` - output still waiting for the device; the
  depth-4 PTY channel above it is unchanged, so an app still blocks exactly as
  the map accepts.

## Still owed before this ticket closes

- **Wiring into `serve_attached_client`**: one poll set over PTY master, the
  port fd and (vsock arm only) the listener; the input thread at
  `session.rs:863-895` folded into that set, with a separate pty-writer thread
  so a slow pty write cannot stall the loop.
- **`Resize` reaching the pump while output is backed up** - today one mutex
  serialises them.
- **The vsock arm must not regress**: the same code path must keep working on
  the `AF_VSOCK` stream (the port arm is env-gated).
- **A live arm** on ticket 01's console setup: keys through a real PTY on the
  port, plus the measured stall behaviour of the wired pump (the earlier
  `stall-3` numbers are the transport's, not the pump's).

