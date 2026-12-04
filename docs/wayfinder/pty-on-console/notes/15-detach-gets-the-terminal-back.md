# 15 - `ctrl-\ ctrl-\` gets the terminal back

Reported from another host, on a default launch:

```
REPRO-READY
bash-5.3# ...
cang: failed to attach to managed cang guest session: unexpected cang attach frame from guest: Hello { version: 1 }
```

The user pressed `ctrl-\ ctrl-\`. The launch failed, exited 1, and tore the VM
down, so the detach both errored and lost the session it was supposed to leave
running. Reproduced on 0.29.1 (`result/bin/cang`, one boot, the payload a
`bash -lc 'echo REPRO-READY; exec bash -l'` under `script`'s pty, two `0x1c`
bytes sent 1 s after the marker): same line, same exit 1.

## Why it happened - two halves, one shared greeting

The console port has no per-client connection, so the guest pump parks a `Hello`
in the port whenever it is idle: a client says nothing before it has read one
(the worker relay strips its one-byte preamble). That greeting is a *one-shot*
that outlives the client it was meant for, and both ends mis-read it.

1. **The leaving client read the greeting parked for the next one.** `proxy_stdin`
   sent `Frame::Detach` and returned; nothing told the *reader* the session was
   over, so it kept reading. The pump ended the session and immediately parked a
   fresh greeting (`run_port_event_loop`'s `ClientResult::Detached`), the relay
   forwarded it to the client that was still connected, and
   `handle_remote_control_frame` treated `Frame::Hello` as an unexpected frame -
   `unexpected cang attach frame from guest: Hello { version: 1 }` - which failed
   the attach and made the launcher `terminate_spawned_child_group`.
2. **The pump believed its greeting had survived.** After the client's socket
   closed, the relay cleared the queued output as belonging to that client and
   sent its own stray `Detach`; the pump's `ClientResult::Idle` path then kept the
   "one greeting is parked" bookkeeping on the strength of a greeting that was
   either read by the leaving client or dropped by the relay. So even without
   (1), the next `cang attach` waited for a `Hello` that would never come.

Both are the same defect in the same frame: a greeting is not a session event, and
"parked once" is not a fact the pump can keep.

## What changed

- **The client owns its detach** (`crates/cang/src/runtime/session/attach.rs`).
  `proxy_stdin` sets a shared flag when it sends `Frame::Detach` (both the
  `ctrl-\ ctrl-\` key and the stdin-EOF policy); `proxy_remote_loop` checks it at
  the top of every wait and returns `AttachOutcome::Detached`. The wait is bounded
  (`DETACH_POLL`, 50 ms) through a new `RemoteFrameSource::wait_readable`, so a
  pump that is busy - or wedged on its PTY - can no longer hold the host terminal
  hostage. Pinned by
  `a_client_detach_ends_the_attach_without_a_frame_from_the_guest`.
- **A greeting is not a session end.** `handle_remote_control_frame` returns
  `Option<AttachOutcome>`; `Frame::Hello` traces and says nothing about the
  session (a duplicate greeting must stay harmless), in both the attached loop and
  the `--daemon` bootstrap loop. Pinned by
  `a_greeting_in_the_middle_of_a_session_is_not_a_session_end`.
- **The idle pump re-parks per return to idle**
  (`crates/cang-guest-init/src/guest_init/runtime/session.rs`). `ClientResult`'s
  `Detached`/`Idle` pair and the `greeting_pending` flag are gone: the pump parks a
  greeting before its first handshake and again after *every* return from
  `serve_attached_client_over_port`, because the greeting that client could have
  read is spent either way. `port_post_start_handshake` no longer parks at all -
  it must not add a second `Hello` to the same client. Pinned by
  `the_handshake_never_parks_a_greeting_of_its_own` and
  `a_stray_detach_ends_the_handshake_without_serving_it` (which replaces
  `a_stray_detach_does_not_park_a_second_greeting`: after a client departure
  nothing is parked any more, so re-parking is the fix, not the bug).

The cost of re-parking blindly is a possible duplicate `Hello`; a client ignores
one it receives after `Attach`, so that is inert. What it buys is that the pump
never depends on knowing whether the *other* end consumed a frame.

`AttachProxyOptions` carries the detach flag through the `--daemon` chain, which
keeps those functions inside clippy's argument bound.

## The live arm

`scripts/smoke-pty-console.sh` grew a detach section, because nothing in the unit
tests drives the escape sequence on a real terminal: it launches a long-lived
payload (`bash -lc 'echo PTY-DETACH-SMOKE-OK; exec bash -l'`) inside `script`'s
pty, waits for the marker, sends `0x1c 0x1c`, and scores

- the launch exits 0,
- the output has no `unexpected cang attach frame from guest`,
- the payload's marker arrived before the detach,
- `cang ps` still reports the task `running`,
- `cang attach <task>` reaches it again, runs a command the *guest* assembles
  (`echo PTY-REATTACH-$((6 * 7 + 13))-OK`), so the host pty's echo of the typed
  line cannot satisfy the check on its own,
- the reattached client is **repainted** from the detached screen (its first frame
  carries the screen text the earlier launch printed - see the repaint section),
- it detaches cleanly (`cang: detached`), and
- `cang kill <task>` reaps it.

The reattach arm offers its command until the session answers (15 attempts, 2 s
apart) rather than once after a fixed wait: on a busy host a single early write is
a flake, not a finding.

Measured 2026-12-04, `.#cang` + `.#cang-musl` from this change: **14/14 PASS**, in
three separate runs. The same script against the previous prebuilt
(`result/bin/cang` 0.29.1) fails exactly the new section - 7 checks, `ctrl-\ ctrl-\`
exit 1 and `a detach is not an attach-protocol error` reporting "the parked
greeting was read as a session end" - so the arm is the bug, not a green stamp.

The guest's own trace (`CANG_TERMINAL_TRACE=1`) of a detach and a reattach:

```
detach  direction=host-to-guest          <- the client's ctrl-\ ctrl-\
hello   direction=guest-to-host-port     <- the pump parks for the next client
detach  direction=host-to-guest-port     <- the relay's stray detach: client gone
hello   direction=guest-to-host-port     <- ... so the pump parks again
data    direction=host-to-guest-pty-input bytes=16 hex=6563686f2054...  "echo TRACE-B-OK\r"
data    direction=pty-to-host-normalized-output bytes=26
```

## The repaint on reattach (the arm's second finding)

`docs/usage.md` promises that a reattach "repaints the current visible terminal
screen from bounded in-memory guest PTY state before forwarding new output, so a
detached shell or TUI should be usable without pressing `Enter`". The retired
vsock arm did exactly that in `serve_client`: drain the pending PTY output into
`terminal_state`, send `Data(terminal_state.render_restore())` to the client, then
`SIGWINCH` the PTY's foreground process group so a full-screen program draws
itself. `serve_attached_client_over_port` did none of the three - it only
*recorded* the screen while detached - so a reattached client got a live session
behind a blank terminal.

Fixed with `repaint_attached_client` (`crates/cang-guest-init/src/guest_init/runtime/session.rs`),
called between the handshake and the PTY reader thread, so the restore cannot be
overtaken by live output. Its flush goes through the same `flush_port` helper the
greeting uses, so a stalled port is traced with its phase (`restore`) instead of
silently holding bytes.

Pinned by `an_attach_repaints_the_detached_screen_and_wakes_the_foreground_group`:
a forked child takes the PTY as its controlling terminal, prints
`detached-visible` and a set of mouse modes, and answers `SIGWINCH` with
`redraw-visible`. The test drives the real serving path and asserts the restore is
the first frame (mouse modes present, the detached screen present, the redraw
*absent*), that `redraw-visible` then arrives, and that the payload is still
running. The bounded `read_data_frame` helper makes a regression fail with
`no restore frame after Attach within 30 s` instead of parking the test.

Controls, both run:

- **Unit**: with the `repaint_attached_client` call removed the test fails with
  that message (30 s); restored, it passes in 0.13 s.
- **Live**: the smoke against the pre-repaint binaries (`result-fix`) scores
  13/14 - only *"the re-attached client is repainted from the detached screen"*
  fails, with `no PTY-DETACH-SMOKE-OK in the reattached client's output`. The same
  script on this change passes 14/14.

The reattached client's own transcript, with the restore in the middle of it:

```
echo PTY-REATTACH-$((6 * 7 + 13))-OK                     <- the host pty echoing the typing
ESC[?1049l ESC[m ESC[H ESC[J ESC[?25h ESC[m ESC[H ESC[J
PTY-DETACH-SMOKE-OK                                      <- the restored screen
bash-5.3# ESC[?25h ESC[2;11H ...                         <- restored cursor + input modes
echo PTY-REATTACH-$((6 * 7 + 13))-OK                     <- the guest's own echo
PTY-REATTACH-55-OK                                       <- the session really ran it
cang: detached
```

## Consequences worth knowing

A detach is now decided by the client, so a client whose stdin is already at EOF
detaches immediately instead of waiting for the guest to say something. For
`cang attach <task> < /dev/null` that is the documented reading ("closing the host
terminal ... behaves as detach"); a launcher invocation is unaffected because its
policy keeps the session and hands the guest PTY the end-of-input byte. One host
test had been relying on the old wait-for-the-guest behaviour
(`post_ready_attach_retries_socket_close_before_handshake`, whose own stdin is the
harness's EOF) and now runs the launcher policy, with a comment saying why.
