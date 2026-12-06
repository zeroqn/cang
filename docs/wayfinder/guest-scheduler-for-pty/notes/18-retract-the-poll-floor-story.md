---
label: wayfinder:note
ticket: 08-input-lane-latency-for-a-raw-mode-reader
---

# Retraction: the pump has no per-burst poll floor any more, and neither does the device - so the guest's 1.4 s is unexplained by structure

Read of the pty input path and the wait structure, 2026-12-06, no boots. This corrects
[note 14](14-sparse-output-latency-lead.md)'s attribution, which was made from a constant
and its comment rather than from the code's actual control flow.

## The retraction

[Note 14](14-sparse-output-latency-lead.md) said three 100 ms wait floors account for ~300 ms
of the latency: the pump's session loop, the reader thread's per-burst floor, and the CLI's
stdin tick. **Two of those three are not in the current code.**

- The reader thread polls with **`PollTimeout::NONE`** - it blocks until the pty is readable
  or the stop pipe fires (`session.rs:1254`, `poll(..., -1)`), and every chunk it queues is
  announced on a wake pipe (`:1264`, `wake_pump(&wake)`).
- The session loop polls **both** the port and that wake fd (`session.rs:854-870`), so a
  queued chunk wakes it immediately. The `POLL_TIMEOUT_MS = 100` on that poll is a *safety*
  timeout, not a per-burst floor - and the comment at `:850` describing a "100 ms floor
  under every burst ... measured at ~103 ms" documents the **behaviour that the wake pipe
  removed**, which is why it reads like a current claim and is not one.
- On the host side, libkrun's virtio-console port waits are also infinite
  (`deps/libkrun/src/devices/src/virtio/console/port_io/unix.rs:100-122`,
  `PollTimeout::NONE`), and the relay is event-driven too.

So of the ~300 ms previously attributed, what actually remains is the CLI's stdin tick
(up to 100 ms for a partial escape, and irrelevant to a 4-digit id that arrives in one
frame) - i.e. **most of it does not exist**, and the ~1.4 s is further from accounted for
than note 14 suggested.

## What that leaves

Every wait on the path is event-driven: relay, device rx thread, guest pump, reader, input
thread. Every measured stage is cheap (frame writes 449 us average, `frame_write_total_us`
57 ms over 128 frames). The guest is idle (1.1 % CPU, `run_delay` 0.00). And yet the echo
arrives 1431 ms after the relay wrote the bytes ([note 16](16-downstream-of-the-relay.md)).

Nothing in cang's own code or in the device's structure explains that, so the next
candidates are structural and outside both:

- **the guest kernel's virtio_console input path** (port inbuf -> `/dev/vport*p*`
  readability, and any workqueue involvement). It is in the pinned firmware and has never
  been timed from inside.
- **the pty line discipline**: the app's `read` and the master's write meet there, and the
  guest's `tty_buffer` work per byte is a plausible but unmeasured cost.
- **the measurement's own assumption**: the tap is a perl filter on the CLI's stdout; if the
  CLI's stdout flushing cadence is coarser than its frame writes, the tap would report a
  delay the path did not have. `stdout_batches=10048 / stdout_write_total_us=80861` argues
  against it, but it has not been excluded by a control.

## What a next session should do first

A **control for the tap**: make the workload echo its id *without* touching the pty (e.g.
write the marker straight to the port from a second thread), and compare. If that is also
~1.4 s, the cost is in the port/kernel path and the tap is honest; if it is milliseconds,
the pty/ldisc/app leg owns it.

That is one boot and it is the only way to tell those two apart. Until it runs, the honest
statement is: **host side 4 ms; 1.43 s downstream of the relay; every stage and every wait
on the inspected path is cheap and event-driven, so the cost is somewhere that has not been
inspected - and my earlier "poll floor" explanation was wrong.**
