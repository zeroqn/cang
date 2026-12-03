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
