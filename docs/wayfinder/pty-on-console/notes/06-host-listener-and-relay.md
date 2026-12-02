# 06 - the listener the CLI can reach: measured

Ticket [06](../tickets/06-a-host-listener-the-cli-can-reach.md) needed a listener
the **CLI** can reach, because the VM worker owns the console port's fds and the
CLI has no handle on them. The shape implemented and measured:

```
guest pump --virtio-console port--> worker (owns the port fds)
worker  --<task>/pty-port.sock-----> CLI's attach code (unchanged)
```

## What was built

- `crates/cang/src/runtime/vm/libkrun/proto_pty_relay.rs`: the worker binds
  `<task>/pty-port.sock` (0600) and runs one byte-transparent pump
  `client <-> port` in a thread of its own. One bounded buffer per direction
  (`RELAY_BUFFER_LIMIT`), and when a buffer is full the relay **stops reading**
  from that source, so the port's own stall becomes the guest's backpressure
  instead of unbounded memory. A client leaving (HUP/`POLLERR`/zero-length read)
  drops that client and the listener keeps accepting, so `cang attach` can come
  back. Bytes the port produced *before* a client attached are kept: the pump
  greets with `Hello` before any client can connect, and discarding that greeting
  is exactly what makes a client wait forever.
- `launcher.rs`: with `CANG_PROTO_PTY_RELAY` set (and a managed session) the port
  gets the **peers of two socketpairs** and the relay keeps the other ends, so
  both directions are streams (a zero-length read means the far side closed). The
  file shape stays for the transport arms, which drive the port from outside.
- `managed_ready.rs`: once the pump's `pty-port.status` says ready, the helper
  **hands the socket to the caller** (`chown` to the attach socket's uid/gid +
  `chmod 0600`) through the same namespace-root identity scope the vsock attach
  socket uses. Without it the CLI gets `Permission denied`: the worker binds as
  the guest's uid.
- `supervisor/command.rs`: in the port arm the CLI's attach socket *is*
  `<task>/pty-port.sock`.

## Measured (arm `relay-1`, 2026-12-02)

Launch: `CANG_PTY_CONSOLE_PORT=cang-pty CANG_PROTO_PTY_RELAY=1`, guest-init from
`.#cang-musl`, payload `bash -l`, `cang` itself as the client.

| read-out | value |
|---|---|
| worker log | `proto PTY relay ready path=<task>/pty-port.sock`, then `client attached` |
| socket owner | the worker binds as `165536`, then the helper hands it to the caller (`srw------- 1 dev dev`) |
| relay's client | the **CLI** (`cang: client attached` in the worker log) |
| CLI's stdout | `ESC[?2004h bash-5.3# ESC[?2004l`, `\r\n`, `logout\n` (`notes/06-assets/relay-1-cli-stdout.bin`, 35 bytes) |
| exit | `cang_exit=0` |

So one boot proves the chain end to end: the pump's `Hello`, the attach frames,
the PTY output and the child's exit all travelled guest → console port → relay →
socket → the CLI's own stdout. Nothing in the CLI's attach code changed.

VM-free tests (`proto_pty_relay::tests`, 5): bytes both ways, the greeting
produced before a client attaches is delivered, a second client after the first
leaves, the socket is 0600, and a stale socket from a killed launch does not
block binding.

## What this does not establish

- **Interactive input through the CLI** needs a terminal (`cang` attaches with its
  own tty); the arm launched with `stdin=/dev/null`, so the shell saw EOF and
  exited. Input *was* proven on the port itself in [notes/05](05-guest-pump-on-a-pipe.md).
- **`Busy`/`ForceAttach`/takeover**: the relay accepts a new client and takes over
  silently (one client at a time), which is not yet the `Busy` policy ticket 02
  decided.
- **The client's initial size** ([04](../tickets/04-frame-delivery-parity.md)):
  still 24x80.

