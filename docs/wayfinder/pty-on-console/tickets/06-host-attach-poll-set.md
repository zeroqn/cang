---
label: wayfinder:prototype
title: The host attach path as one poll set, with control frames ahead of data
status: closed
blocked_by: ["01-console-port-carries-the-pty"]
claimed_by: "pty-on-console-01"
---

## Question

The host side shipped a bounded outbound queue and writer thread
(`e4f8bbd9`, `crates/cang/src/runtime/session/attach.rs:717-912`), so the
terminal is drained off the reader's thread - but the input side still writes
under one `Arc<Mutex<UnixStream>>` (`:409-424`, `:661-666`), so a blocked data
write parks the stdin thread and `Resize`/`Detach` queue behind it.

Prototype the follow-through and report the numbers:

- **One `poll` set over stdin, the attach fd and the outbound writer**, which
  also removes the mutex coupling. Precedent in-tree, no new dependency:
  `cang-relay-pump` is a `libc::poll` loop over non-blocking sockets
  (`crates/cang-relay-pump/src/pump.rs:344-364`).
- **Control frames jump the data queue** (`Resize`/`Detach` ahead of a large
  backlog), and the queue's high-water mark, writer-blocked time and
  socket-read park time land beside the existing `stdout_*`/`frame_*` counters.
- **Prove it on both transports**: the same code must serve the console pipe
  ([01](01-console-port-carries-the-pty.md)) and the vsock path, because the
  vsock path is the A/B control until
  [07](07-default-flip-and-retire-the-port.md) flips the default.
- **Traps**: `O_NONBLOCK` on a tty fd mutates the shared open file description,
  so restore it on every exit path; a partial `write_frame` must be resumed
  before any other frame goes out.

Deliverable: a patch in this worktree plus `notes/06-host-attach-poll-set.md`
with the before/after counters on the pressure arm, and an explicit line on
whether this fixes a *slow* terminal freezing input while leaving a *wedged* one
as a named condition.


**Landed (mechanism), 2026-12-02.** One writer thread with two lanes replaces the
input mutex: control frames are drained first on every pass, data parks on a
bounded queue, and the session reports `data_high_water` / `writer_blocked_ms`.
Pinned by `a_control_frame_jumps_a_data_backlog` (a writer parked on its first
write, a `Resize` queued behind four data frames, and the resize arriving next).
See [notes/06](../notes/06-host-attach-poll-set.md).

Deliberately not done here, and named in the note: the single `poll` set over
stdin + attach fd + writer, and the pressure-arm counters, which need a terminal
this harness does not have.
