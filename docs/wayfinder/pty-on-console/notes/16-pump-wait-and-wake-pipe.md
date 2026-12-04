# 16 - The pump's wait: 103 ms per burst, and the wake pipe that removed it

`notes/15` fixed what the detach got wrong. This one is about throughput of the
same pump, measured the same way: one boot, `CANG_TERMINAL_TRACE=1`, and the
guest's own `pty_burst` timestamps.

## The measurement that started it

A payload printing one 4-byte line every ~10 ms (`for i in $(seq 60); do printf
"T%02d\n" $i; sleep 0.01; done`), on `cang 0.29.1` + the detach/repaint fixes:

```
guest pty_bursts = 42   (for 60 lines)
burst gaps ms    = 169, 103.5, 103.3, 103.3, 127, 106, ... 102.7, 103.0, 102.6, 103.1 ...
chunks/burst     = 1,1,1,1,2,1,1,1,2,1,...
```

Output arrived at 100 Hz and left the pump at 10 Hz, with the gap pinned at
`POLL_TIMEOUT_MS = 100` plus ~3 ms of work. The pump's loop ended every round with

```rust
let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, POLL_TIMEOUT_MS) };   // the port fd only
```

and the PTY reader feeds an `mpsc` channel, which has no fd: a chunk queued while
the pump sat in that `poll` could not wake it, so the bytes waited out whatever
was left of the 100 ms. The same loop had the mirror-image wait on the other side
(`chunk_receiver.recv_timeout(100 ms)`), so on an idle session a keystroke landing
in the port could wait there instead. One defect, two directions, and it predates
the console port - the vsock arm had the same shape.

## The change

- `AttachedPtyReader` gets a second pipe beside its stop pipe: the reader writes
  one byte after every chunk it queues (`wake_pump`), and the pump polls the
  reader's wake fd *together with* the port fd in one `poll`.
- The pump's receive became a non-blocking `try_recv` drain: the wait above has
  already established that there is something to take.
- A round that stopped at the coalescing byte bound
  (`ATTACHED_PTY_COALESCE_MAX_BYTES`) keeps chunks queued, so it sets
  `more_queued` and the next round skips the wait instead of parking.
- Both pipe directions are `O_NONBLOCK | O_CLOEXEC` (`pipe_pair`), so neither the
  reader nor the pump can park on the signal itself, and a full pipe simply means
  a wake is already pending.

`POLL_TIMEOUT_MS` stays: it is no longer a delivery deadline, only the cadence at
which the loop re-checks the payload and the fd watcher.

## Pinned, with the control that makes it a finding

`output_queued_while_the_pump_waits_is_forwarded_without_the_poll_timeout` drives
the real serving path: a forked child writes `first-burst`, waits for a second
go-byte, writes `second-burst`. The test reads the first burst's frame (the pump
has finished that round and is entering its wait), then releases the second write
and measures how long its frame takes, against half of `POLL_TIMEOUT_MS`.

- With the wake pipe: **passes in 0.03 s** (the whole test).
- With the old wait shape restored (poll the port only, `recv_timeout` for
  output): **fails, `the second burst took 96.235868ms`**.

The bound is measured from the same clock on the same host - no guest/host skew -
which is why this is the claim I stand behind. Uses: `KillOnDrop` reaps the forked
child whatever happens, and the child closes its stdio because holding the
harness's pipe open kept `cargo test | tail` from ever seeing EOF (that is how the
first control run "hung" instead of failing).

## Live, after

Same arm, `.#cang` + `.#cang-musl` from this change:

```
guest pty_bursts = 60   (one per line - nothing coalesced behind a timer)
burst gaps ms    = 35.9, 42.2, 89.9, ... 17.8, 17.2, 16.3, 46.4, 37.7, 59.9, 56.5, 18.8, 54.5, 77.0, 45.7, 17.0 ...
```

The 103 ms mode is gone. The 16-30 ms cluster is the payload's own cadence in the
guest (`sleep 0.01` plus a fork/exec per line), and the multi-hundred-ms outliers
appear in the pre-fix run too (1193 ms, 1523 ms there): they are payload-side
stalls under load, not the pump. With tracing off they should shrink; this arm
cannot separate them from its own trace writes.

Live smoke unchanged: 14/14 PASS on the new binaries.

## What this arm could not measure, and why

The end-to-end keystroke number is **not** establishable from these traces, and my
first attempt to quote one was wrong:

- The guest's clock is the RTC-derived `CLOCK_REALTIME`, not the host's; the two
  arms' pairings differ by a constant of order 100-300 ms. Every `send.us` (host)
  to guest-trace join is therefore skewed by an unknown constant, so a 20-keystroke
  arm reported pairs like `-87 ms, +9 ms` alternating - a pairing artefact, not a
  latency.
- The host's own rows in `cang-terminal.trace` are mostly **missing**: both roles
  write the same workspace file and the guest truncates it when its session
  starts (`prepare_terminal_trace_file_from_process_env`), which wipes whatever
  the host had already written. Every run so far has one or two `role=host` rows
  instead of one per frame.

Both are worth their own ticket: a monotonic cross-side anchor (each side writing
its clock offset into the trace) and not truncating a file the other side is
appending to. Until then the honest statements are the skew-free ones: the unit
test above, the guest-internal burst gaps, and the structural fact that input now
waits in the same single `poll` instead of a separate 100 ms `recv_timeout`.

## Next levers, in the order the measurements point

1. Frame-path copies (5 per output byte, `Vec::drain` front-memmove in
   `flush_queued`/`decode_available`); matters at 480x127 colour frames, not at
   4-byte lines.
2. Two full vt100 passes while attached (`normalize_output` + `record_output`);
   the guest profile already splits `normalize_*` from `parser_*`.
3. `ATTACHED_PTY_COALESCE_MAX_BYTES = 256 KiB` against the console tx ring: no
   syscall is saved by coalescing past what one write accepts.
