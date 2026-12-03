# 11 - Busy and ForceAttach at the relay

Ticket [02](../tickets/02-who-accepts-the-host-clients.md) decided the accept model
(host-side accept) and left the takeover policy open: the relay is byte-transparent
and the attach protocol has no refusal frame, so "someone else is attached" had
nowhere to travel. This is the channel it travels on.

## The contract

The relay socket takes a **one-byte preamble** before the attach protocol:

| byte | meaning |
|---|---|
| `A` (`RELAY_PREAMBLE_ATTACH`) | want the port; refused if another client holds it |
| `F` (`RELAY_PREAMBLE_FORCE`) | take the port from whoever holds it |
| anything else | treated as `A` |

The relay **strips** it (and any bytes that arrived with it, which are forwarded to
the port), so the guest pump and the attach protocol are unchanged. The vsock
attach socket never sees a preamble: the CLI writes one only when the path it is
connecting to is the relay (`proto_pty_relay::is_relay_socket`).

## Behaviour

- **Busy**: a second `A` client is dropped immediately - the CLI's handshake then
  fails with `closed before handshake`, which it reports as *"cang task already has
  an attached client (the relay refused this one); run 'cang attach --force' to take
  the session over"*.
- **Busy, but the holder already left**: `busy` means *someone is still there*. The
  relay probes the attached client (`client_is_gone`: a zero-timeout `poll` for
  `POLLHUP`/`POLLERR` plus a one-byte `MSG_PEEK` for EOF) and attaches the newcomer,
  clearing the stale queued output. Without that probe the tests failed
  intermittently: a reconnect raced the relay noticing the previous hangup.
- **Force**: the new client takes the port, the old one is dropped, and the old
  output queue is discarded.
- The pump's `Hello`, produced before any client attaches, still survives an idle
  attach (that is why the `to_client` buffer is cleared **only** when replacing a
  client that had gone).

## Pinned by tests

`proto_pty_relay::tests` (8): the older flows now announce themselves; plus
`a_second_client_is_refused_while_one_is_attached`,
`a_forced_client_takes_the_port_from_the_attached_one`, and
`the_preamble_byte_never_reaches_the_port`.

Live: `scripts/smoke-pty-console.sh` 5/5 with the preamble in place - the launch's
own attach announces itself and the guest's `Hello` still arrives.

## Not covered

`cang attach` on a *live* task (two terminals, one forcing the other out) is not
exercised by the smoke; it needs a task launched with `--daemon` and two attach
clients. The mechanism is the same code path the tests drive, but that live pair is
still owed.


## Live, 2026-12-03: three defects between "tests pass" and "it works"

The policy was unit-tested before any live run. Driving it for real - a `--daemon`
task, client A holding the session, B refused, C taking over with `--force` - found
three defects that no unit test could see.

**1. `cang attach` to a daemon task could never work (EACCES).** The active-task
record carried only the managed attach socket, which on the console-port arm is the
guest's vsock port: no listener there, and owned by the guest uid, so the CLI died
`failed to connect ... a-<hash>.sock: Permission denied`. The record now carries
`managed_pty_socket` (written only when the port arm is active) and `attach_to_task`
prefers it. Pinned by `attach_dials_the_console_port_socket_when_the_record_names_one`,
whose vsock path is deliberately unbound.

**2. A client attaching after a detach waited for a `Hello` that never came.** The
pump greets when it is *entered*, and a later client says nothing yet - the worker
relay strips its one-byte preamble - so nothing woke the pump. Two halves:
the pump now parks a greeting while it is idle (`queue_greeting` in
`run_port_event_loop`, re-parked after every `Detached`), and the relay no longer
cleared that greeting: its attach path used to drop queued bytes whenever a new
client replaced one that had gone. Pinned by
`an_idle_pump_keeps_a_greeting_parked_for_the_next_client` and by the relay's
`what_the_port_produced_before_a_client_attached_is_not_dropped`.

**3. `--force` left the taken-over client with a dead session.** A forced-out client
leaves no `Detach` behind (it is dropped, not closed), so the pump kept serving the
client that was gone and never greeted the new one. The relay now sends the pump a
protocol `Detach` when it takes a port over, which is the pump's own "the session
ended" signal; it also clears queued output, since that belonged to the client that
left. Pinned by an assertion in `a_forced_client_takes_the_port_from_the_attached_one`
that the port receives a `Detach` frame on force.

## The measured result

One boot, `CANG_TERMINAL_TRACE=1`, three clients:

```
=== A transcript (holder):
echo HOLDER-OK
HOLDER-OK
bash-5.3# cang: detached                 <- dropped by the takeover, told cleanly
=== B transcript (refused):
cang: cang task already has an attached client (the relay refused this one);
      run 'cang attach --force' to take the session over     (exit 1)
=== C transcript (after --force):
echo AFTER-FORCE-OK
AFTER-FORCE-OK
bash-5.3#
=== relay timeline:
client attached / client left / client attached
refusing a second client (busy)
client took the port (force)
=== guest pump trace after the force:
detach direction=host-to-guest
hello  direction=guest-to-host-port      <- the pump parked a greeting, as designed
resize direction=host-to-guest-post-start rows=40 cols=120
attach direction=host-to-guest-port      <- C's Attach, after its Hello
data   direction=host-to-guest-pty-input bytes=20  (echo AFTER-FORCE-OK\r)
pty_burst -> data direction=pty-to-host-normalized-output bytes=64
```

Both halves are now measured, not inferred: a second client is refused with a
message that names the escape hatch, `--force` takes the session over, the holder
is told it was detached, and the client that took over gets a working shell.

Gates: `cang` 863 tests, `cang-guest-init` 457, clippy `-D warnings` on both, fmt
clean, live smoke 5/5.

## What is still not covered

- The pump's parked greeting is one frame; a client that reads it and never sends
  `Attach` leaves it spent (the next client waits again).


## The vanished-client case, fixed the same way (2026-12-03, later that day)

A client that is *killed* sends no `Detach`, so the pump kept serving a client that
was gone and every later attach waited for a greeting. Two halves, both measured:

**Relay** - `queue_pump_detach` runs on every path that drops a client (hangup,
EOF, and the `--force` replacement), so the pump always hears the session ended.
A client that *did* detach is followed by a second one.

**Pump** - a stray detach lands in the idle handshake, so `ClientResult::Idle`
now distinguishes "the handshake ended, nothing was served" from
`Detached` ("a session ended, the greeting is spent"). Only `Detached` parks a
fresh greeting; `Idle` leaves the parked one alone, because parking another would
put a stray `Hello` in the next client's stream. Pinned by
`a_stray_detach_does_not_park_a_second_greeting`.

Live arm: A attaches and proves itself, then `kill -9` on the client (no detach,
relay logs `client left`), then B attaches -

```
B exit=0
AFTER-VANISH-OK
bash-5.3#
```

Gates: `cang` 864, `cang-guest-init` 458, clippy `-D warnings` both, fmt clean.

## Re-measured after the ordering fix (`be4cd3e6`)

The forced takeover was re-run end to end with `CANG_TERMINAL_TRACE=1`, so the guest's
own pump reports the order it *received* things in. One boot, three clients:

```
A (holder):  echo HOLDER-OK  -> HOLDER-OK  -> bash-5.3# -> "cang: detached"
B:           "already has an attached client (the relay refused this one);
              run 'cang attach --force' to take the session over"   (exit 1)
C (--force):  echo AFTER-FORCE-OK -> AFTER-FORCE-OK -> bash-5.3#    (exit 0)
```

The guest trace across the takeover window:

```
ts=...496487621  detach  direction=host-to-guest        <- the takeover announces it
ts=...496488518  hello   direction=guest-to-host-port   <- the pump re-greets (1 ms later)
ts=...496510973  attach  direction=host-to-guest-port   <- C's Attach, 23 ms later
ts=...502462706  data    host-to-guest-pty-input bytes=20
                 hex=6563686f2041465445522d464f5243452d4f4b0d  = "echo AFTER-FORCE-OK\r"
ts=...514506067  data    bytes=1 hex=04                 <- the end-of-input
```

and, earlier in the same trace, A's own session with
`bytes=15 hex=6563686f20484f4c4445522d4f4b0d` = `"echo HOLDER-OK\r"`.

So the order the pump sees is **detach, greeting, attach, that client's input**: the fix
holds live, not just in the joint test, and C's command is applied to the session it
actually owns. Before the fix the same window would have carried C's input *ahead* of the
detach, i.e. written into the session being ended.

Relay-side log lines for this run were not in the task directory by the time it was
inspected (the task had ended and its directory cleaned), so the relay's own account here
is the guest trace plus the CLI transcripts above; the relay's timeline was recorded in
`notes/11` from the earlier run.
