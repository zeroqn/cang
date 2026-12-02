---
label: wayfinder:prototype
title: The guest pump on a pipe: one poll set, and what replaces the credit signal
status: closed
blocked_by: []
claimed_by: ""
---

## Question

Once [02](02-who-accepts-the-host-clients.md) says who accepts, the guest pump
has to work on a vport rather than an `AF_VSOCK` stream. Today it writes
blocking (`crates/cang-guest-init/src/guest_init/runtime/session.rs:1321,1341`),
is fed by `mpsc::sync_channel(ATTACHED_PTY_READER_QUEUE_DEPTH = 4)` (`:34`,`:898`),
and reads its input on a separate thread under a mutex.

Prototype the smallest honest change and report what it costs:

- **One poll set** over the PTY master, the port fd and the input source
  (`session.rs:863-895` is the thread to fold), keeping the depth-4 channel -
  that backpressure is correct and is how output pressure reaches the app.
- **What replaces the vsock credit signal.** The fork's proxy tells the guest
  "not now" through credits (`RecvPkt::WaitForCredit`); a vport gives the
  blocking write and `outvq_full` backpressure instead, which the guest cannot
  observe. Propose a bounded queue plus an explicit stall counter so a wedged
  pipe becomes a named condition instead of a silent park - and say what the
  app sees (the depth-4 channel is unchanged, so the app still blocks; that is
  the accepted shape).
- **Control frames first.** `Resize` must reach the pump even with output
  backed up; today the same mutex serialises them.
- **Traps**: `O_NONBLOCK` on a tty fd mutates the shared open file description
  (restore on every exit path, as `RawTerminalMode` does for termios); queue
  encoded whole frames, never bytes, or a resumed partial frame desyncs the
  protocol.

Deliverable: a patch in this worktree plus `notes/05-guest-pump-on-a-pipe.md`
recording the stall counter's names, the measured behaviour on
[01](01-console-port-carries-the-pty.md)'s console arm, and what the same code
does on the vsock path (it must not regress it).


**Live arm, 2026-12-02 (arm `pump-1`):** the pump served a real PTY over the
port on one boot - `Data("stty size\r")` reached `bash -l`, its `24 80` came
back as a `Data` frame, a `Resize { rows: 40, cols: 120 }` mid-session made the
next `stty size` print `40 120`, and `exit` produced `Exit { code: 0 }`. Port
side: `port start id=0 dev=cang-pty:in=true:out=true`, no stall episode.

Two findings it produced, both host-side and recorded in
[notes/05](../notes/05-guest-pump-on-a-pipe.md):

1. `cang` still **fails its readiness gate** with
   `vm-worker-exited-before-ready while waiting for libkrun attach socket` after
   the session ran to completion - the gate is the vsock attach port, which is
   [02](02-who-accepts-the-host-clients.md)'s host half.
2. The **initial terminal size no longer reaches the guest**: the pump uses
   `apply_initial_winsize(fd, None)`, so the shell starts at 24x80. The
   product shape must carry the client's initial size over the port
   ([04](04-frame-delivery-parity.md)).

So ticket 05's guest half is measured; what remains is the host half of 02 and
04, not the pump.
