---
label: wayfinder:grilling
title: Who accepts the host clients, and what replaces a closed connection as detach
status: closed
blocked_by: []
claimed_by: "pty-on-console-01"
---

## Question

A vport is **one always-open byte pipe**: no `accept()`, no per-client
connection, no EOF when a client dies. Today the guest owns that lifecycle -
`VsockListener::bind(DEFAULT_ATTACH_PORT)` then `accept()` per client
(`crates/cang-guest-init/src/guest_init/runtime/session.rs:87,194`), `Busy` for a
second client and `ForceAttach` for a takeover (`:116-134`, `:955-974`),
`Frame::Detach`, and connection close as the signal that the client went away -
while the host's readiness gate opens the socket, reads `Hello`, closes
(`crates/cang/src/runtime/session/supervisor/managed_ready.rs:145-201`).

Decide where that state machine lives once the transport is a pipe, and name the
consequences:

1. **Host-side accept.** The worker already owns the port's fds
   (`add_inout_port` dups them); it runs a listener at the existing
   `<task>/.../attach.sock` path and demultiplexes clients onto the port,
   answering `Busy`/`ForceAttach` itself, so the guest sees one continuous
   stream. Cost: new host code (listener + framing + per-client state), and who
   answers the readiness `Hello`.
2. **Guest-side accept kept over the pipe.** The first frames of a stream carry
   a client identity; `Busy`/force are answered in-guest; detach is an explicit
   frame only. Cost: an attach-protocol header change
   (`crates/cang-attach-protocol/src/lib.rs`), and the CLI can no longer use
   close-as-detach.
3. **Single client per pipe.** One attached client at a time, `--force` retired,
   detach shuts the CLI down only. Cost: a user-visible surface loss, cheapest
   code.

Also settle, explicitly: what replaces EOF as "the client died" (a host-side
reader thread that notices its socket close and tells the guest, an explicit
frame, or a timeout); whether the readiness gate keeps `Hello` or gets an
out-of-band answer; and whether `CANG_ATTACH_PORT`,
`DEFAULT_ATTACH_PORT = 50 426` and `ManagedSessionConfig::guest_port` survive.
Do not decide the vport's device index here - that is
[03](03-which-vport-does-the-port-become.md).



## Evidence gathered for this decision (2026-12-02)

- **The port genuinely has no `accept()` and exactly one opener.** Live arm
  `ebusy-4`: the first `open()` succeeds, the second and third fail with
  `Device or resource busy` (`/dev/vport1p0`). Source: `port_fops_open` returns
  `-EBUSY` when `guest_connected` (`virtio_console.c:1078-1086`) and `-ENXIO` for a
  console port (`:1072-1074`). So *any* multi-client story needs a demultiplexer
  somewhere; the only question is on which side.
- **Close-as-detach is observable in the guest in two ways.** When the host
  sends `PORT_OPEN 0`, the guest sets `host_connected=0`, wakes the waitqueue,
  `port_fops_poll` returns `EPOLLHUP` (`virtio_console.c:1665-1684`,
  `:1012-1013`) - and, once no data is queued, `read()` returns **0**
  (`:782-792`), because the read path stops waiting when the host is gone.
  `SIGIO` is the third (`:1379-1383`, needs `O_ASYNC`). So a pump reads
  detach as a zero-length read (simplest) or as `POLLHUP`, never as `-ENODEV`,
  which is the guest closing its own fd.
- **The fork sends that `PORT_OPEN 0` only when its host input reaches EOF**
  (`console/process_rx.rs:59-70`, measured in [notes/01](../notes/01-console-port-transport.md) §8).
  A pipe/socketpair that the *client* owns gives exactly that EOF when the client
  dies; a launcher-held writer does not (that is what the FIFO arms did on purpose).
  So the detach signal exists only if the host does not keep its own writer open
  - a constraint on the host half, not on the transport.
- **Today's readiness gate** opens the vsock port, reads `Hello`, closes
  (`crates/cang/src/runtime/session/supervisor/managed_ready.rs:145-201`); with
  host-side accept it becomes one client of the same host listener, and with
  guest-side accept it would have to travel through the port.

**Recommendation (needs bob): option 1, host-side accept**, because the port is
provably single-opener (so a demux is unavoidable), the guest pump then stays
byte-transparent exactly like today's stream (no attach-protocol header change,
no CLI surface change), and close-as-detach survives end to end: the worker
notices its client socket close and turns it into the port's `PORT_OPEN 0`,
which the guest pump sees as `POLLHUP`. `Busy`/`ForceAttach` move to the host
where the sockets already are. Cost: a host listener + per-client state, and
retiring `CANG_ATTACH_PORT`/`DEFAULT_ATTACH_PORT`/`guest_port` in favour of the
task-dir socket path.


## Resolution (bob, 2026-12-02): host-side accept

**Decision: option 1 - the host worker accepts the attach clients.**

- The worker owns the port's fds, so it runs the listener at the task-dir
  `attach.sock` path and demultiplexes clients onto the one port.
- `Busy` / `ForceAttach` (takeover) are answered host-side, where the sockets
  already are; the guest never learns that more than one client exists.
- The guest pump stays byte-transparent: one continuous stream, exactly the
  shape the vsock path has today, so no `cang-attach-protocol` header change.
- **Detach**: a client socket close is noticed by the worker, which turns it
  into the port's close (`PORT_OPEN 0` via the fork's input EOF); the guest pump
  sees `POLLHUP` (`virtio_console.c:1012-1013`). `Frame::Detach` stays as the
  client's deliberate shutdown path.
- **Readiness gate**: keeps `Hello`, answered by the host listener rather than by
  the guest; `managed_ready.rs:145-201` becomes one client of the same listener.
- **Retired**: `CANG_ATTACH_PORT`, `DEFAULT_ATTACH_PORT = 50 426` and
  `ManagedSessionConfig::guest_port` - there is no guest attach port any more.
- Consequence for [05](05-guest-pump-on-a-pipe.md): the pump needs no client
  identity and no in-band header, only the poll set and the `POLLHUP` handling.

**Host half landed, 2026-12-02:** readiness for the port arm is now the guest's
own announcement. The pump writes `pty-port.status`
(`state=ready port=cang-pty device=/dev/vport1p0`) as soon as it opens the port,
and the helper polls that file (`wait_for_console_port_ready`) under the same
worker-exit and deadline checks as the socket gate. The file appears at
`<task>/rootfs-btrfs-snapshot/status/pty-port.status` on a block root (measured),
so the gate tries that share name and `prepared-root/status` for the other root
mode. A launch with the selector set then waits for the helper instead of
attempting the vsock attach, and **`cang` exits 0** (`notes/05` §fourth half).

Still this ticket's work, for the real accept model: a listener the **CLI**
reaches (the worker owns the port fds, so the CLI cannot be the port's host
side), `Busy`/`ForceAttach` at that listener, a client socket close turned into
`PORT_OPEN 0`, and the client's initial size carried at attach
([04](04-frame-delivery-parity.md)).
