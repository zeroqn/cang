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


## Second half (same day): the pump is wired

`serve_attached_client_over_port` in `session.rs` now runs the attached session
over the port: one poll set over the port fd (`POLLIN`, `POLLOUT` only while
something is queued, `POLLHUP`/`POLLERR`), the PTY reader keeps its own thread
and the **depth-4 queue is unchanged**. What the wiring changed, per the ticket:

- **The input thread is folded in**: frames are decoded in the loop
  (`read_frames`), `Data` goes to the PTY, `Resize` calls `set_winsize` **and**
  `terminal_state.resize` before the next output batch, `Detach` ends the
  session. There is no per-client socket to stop, so the old
  `stop_client_input` path is not used.
- **Stalls are named**: one `flush_queued` per round; a `Stalled` result emits
  `console-port-stall` with `stalls=` and `queued=` and the poll waits for
  `POLLOUT`. The transport counts episodes, so a wedged pipe is a number, not a
  silent park.
- **Detach**: `HostGone` from a zero-length read (or `POLLHUP`).
- **Entry**: `CANG_PTY_CONSOLE_PORT=<name>` makes the managed session skip the
  vsock pre-start handshake, start the payload immediately and serve it over the
  port (`run_console_port_session` → `run_port_event_loop`). Unset means the
  existing path, byte for byte.
- The two output helpers now take `&mut impl Write` and `PortTransport`
  implements `Write` (queue on `write`, attempt the device on `flush`), so the
  normalisation, coalescing, profile accounting and final drain are the same
  code on both transports.

Green: `cargo test -p cang-guest-init` 455 passed, clippy `-D warnings` clean,
`cargo fmt --check` clean.

### Still owed

- **Host plumbing for a live arm**: the guest only sees
  `CANG_PTY_CONSOLE_PORT` if the env allowlist forwards it, and the launch must
  use a guest-init built from this tree (`--guest-init`), plus the port already
  attached (`CANG_PROTO_PTY_CONSOLE`). Then: keys through a real PTY, a resize
  mid-burst, and one stall read-out from the pump (not just the transport).
- **The vsock arm must be re-run** after this change (it should be untouched:
  the gate is one env var and the wrappers gained a generic parameter).

## Third half (same day): the live arm - the pump serves a real PTY over the port

Arm `pump-1` (`.scratch/pty-console/arm-pump-1.sh`, assets `pump-1-*.txt`): the
worktree's musl guest-init (`.#cang-musl`) booted with
`CANG_PTY_CONSOLE_PORT=cang-pty` and the arm's port attached
(`CANG_PROTO_PTY_CONSOLE`), payload `bash -l`, and the host side playing the
attach client: FIFO fds held read-write (never EOF, never block), frames written
by hand (`tag + u32 BE len + payload`), frames read back from the out fd.

| step | what the host sent | what came back (decoded from the port) |
|---|---|---|
| boot | - | `Data` frames: bash's prompt (a real PTY, `bash-5.3#`) |
| `stty size` | `Data("stty size\r")` | `Data("24 80\n")` - the pump's initial winsize |
| resize mid-session | `Resize { rows: 40, cols: 120 }` | - |
| `stty size` again | `Data("stty size\r")` | `Data("40 120\n")` - **the resize reached the PTY** |
| `exit` | `Data("exit\r")` | `Data("logout\n")` then `Exit { code: 0 }` |

So on one boot: keys/commands reach the PTY, terminal output comes back as
frames, a `Resize` takes effect while output is flowing, and the child's exit is
reported as `Exit { code: 0 }`. Device side: `port start id=0
dev=cang-pty:in=true:out=true`, `PORT_OPEN 1`, and `PORT_OPEN 0` only when the
session ended; no `console-port-stall` episode (the sink was drained).

### Two findings this arm produced

1. **The launch's readiness gate is still the vsock attach socket.** `cang`
   exited 1 with `vm-worker-exited-before-ready while waiting for libkrun attach
   socket …: exited with status 0` (`managed_ready.rs:145-201`) *after* the
   session had already run to completion over the port. That is ticket
   [02](../../tickets/02-who-accepts-the-host-clients.md)'s host half, now with a
   concrete symptom: with host-side accept the readiness question is answered by
   the host listener, not by a guest vsock port.
2. **The attach client's initial size no longer reaches the guest.** The pump
   used `apply_initial_winsize(fd, None)` because there is no pre-start client to
   carry `initial_size`; the shell started at 24x80 and only the later `Resize`
   corrected it. Any product shape must send the initial size over the port
   before or with the first output (ticket [04](../../tickets/04-frame-delivery-parity.md)
   territory).

## Fourth half (same day): the launch passes its readiness gate - `cang` exits 0

Arm `pump-1`, re-run after two host fixes. Result: **`cang_exit=0`**, with the
pump's frames intact in one boot:

| host sent | decoded from the port |
|---|---|
| — | `Data`: `bash-5.3#` prompt |
| `Data("stty size\r")` | `Data("24 80\n")` |
| `Resize { rows: 40, cols: 120 }` | — |
| `Data("stty size\r")` | **`Data("40 120\n")`** |
| `Data("exit\r")` | `Data("logout\n")`, then `Exit { code: 0 }` |

and the readiness fact on disk (preserved with `--preserve-debug`):

```
<task>/rootfs-btrfs-snapshot/status/pty-port.status
state=ready
port=cang-pty
device=/dev/vport1p0
pump=console-port
```

What changed to get there, and the two things it taught:

1. **Readiness is the guest's status file** (`managed_ready::
   wait_for_console_port_ready`). The guest writes it as soon as it opens the
   port (`write_pty_port_status`); the helper polls it instead of the guest's
   vsock attach socket, under the same worker-exit and deadline checks.
2. **The file is not under `prepared-root/status`.** A block-root launch puts the
   rendezvous share at `rootfs-btrfs-snapshot`, so the guest's `/run/cang`
   appears at `<task>/rootfs-btrfs-snapshot/status/` - the first version of the
   gate looked only at `prepared-root/status` and never saw it. The gate now
   tries both share names, and the reason is recorded where it is read
   (`console_port_status_paths`).
3. **The CLI's own attach step still has no host side.** With readiness satisfied
   the launch went on to the vsock attach handshake and died
   `failed to attach … ready socket …: Permission denied`, which is the socket
   the guest would have served. For the arm, a launch with the selector set now
   waits for the helper like a launch with nothing attached, so the pump's
   behaviour can be measured; **accepting attach clients on the port is ticket
   06**, and the client's initial size (ticket 04) travels with that handshake.

## Fifth half (same day): the pump speaks the real attach handshake

Ticket [06](../../tickets/06-a-host-listener-the-cli-can-reach.md) needs a
listener the **CLI** can reach, and the CLI's attach path expects the protocol's
post-start handshake: the guest greets with `Hello`, the host answers `Attach`,
and only then does the session stream. The pump now does exactly that
(`port_post_start_handshake`): it queues `Frame::Hello { version }`, flushes, and
then waits for `Attach` - applying a `Resize` that arrives first and treating
`Detach` or a closed host as "nobody attached".

Arm `pump-1`, re-run with the arm script sending `Attach` (tag 2) after reading
the greeting. The frames in `cang-pty-out` now start with the greeting:

```
001 00000002 0001            -> Frame::Hello { version: 1 }
003 00000012 ESC[?2004h...   -> the bash prompt
003 00000022 ... "24 80" ... -> stty size
003 00000019 ... "40 120" ...-> the resize took effect
006 00000004 00000000        -> Frame::Exit { code: 0 }
```

`cang_exit=0` again, and no stall episode: the greeting is queued before the
reader thread starts, so the client sees `Hello` first even though the payload's
first output is already waiting in the PTY.

### What is still missing, and why it is a design step rather than a wiring step

The listener cannot simply be opened by the CLI: **the VM worker owns the
console port's fds** (libkrun's console device holds them), so the port's host
side lives in the worker process and the CLI has no handle on it. The options:

1. **Worker-side relay** (the shape ticket 06 describes): the worker binds a
   listener at `<task>/pty-port.sock` and runs a byte-transparent pump
   `client <-> port`. The CLI keeps its current attach code unchanged, because
   the relay adds no protocol. Cost: a thread in the worker that must not
   disturb the VM's own polling, and the listener path must be derived from the
   task directory (no new launch-config field).
2. **Fd hand-off by SCM_RIGHTS** over that same socket: the CLI receives the
   port fds and talks to them directly, which makes `Busy`/`ForceAttach` a pure
   CLI concern but needs the worker to own the socket anyway, plus fd
   inheritance rules this launch does not have.

Both are the same first move (a listener in the worker), so the relay is the
smaller step. It is not done here: it is a new process-boundary component whose
failure mode would break the arm that works today, and it deserves its own
build-and-boot cycle rather than being tacked onto this one.

