---
label: wayfinder:grilling
title: Who accepts the host clients, and what replaces a closed connection as detach
status: open
blocked_by: ["01-console-port-carries-the-pty"]
claimed_by: ""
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

