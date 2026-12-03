# 12 - Compared with `rust-vmm/vhost-device-console`

Read from `main` on 2026-12-03: `vhost-device-console/{README.md,Cargo.toml,src/backend.rs,src/console.rs,src/vhu_console.rs,src/virtio_console.rs}`,
against this repo's in-process device (`deps/libkrun/src/devices/src/virtio/console/`) and the
transport built by this map.

## Side by side

| | `vhost-device-console` (upstream, WIP) | cang's transport (this map) |
|---|---|---|
| where the device runs | a **separate daemon**, vhost-user backend (`VhostUserDaemon::serve`) | **in-process** in the VM worker (libkrun's console device) |
| frontend needed | QEMU with `vhost-user-console-pci` (VOS fork) or QEMU 10.2 `vhost-user-test-device-pci virtio-id=3` | libkrun's own `ConsoleBuilder` |
| guest RAM | **memfd**, shared with the backend | untouched |
| ports | `max_nr_ports = 1`; README: MULTIPORT is negotiated but only one console | N ports; port 0 is `hvc0`, named data ports for the session |
| features offered | `VERSION_1`, `NOTIFY_ON_EMPTY`, `RING_EVENT_IDX`, `RING_INDIRECT_DESC`, `CONSOLE_F_MULTIPORT` | `F_SIZE | F_MULTIPORT | VERSION_1` |
| `VIRTIO_CONSOLE_F_SIZE` | **not offered** (config is fixed `cols=rows=20`) | offered; the guest's size is tracked |
| `VIRTIO_CONSOLE_RESIZE` | **not implemented** (`#[allow(dead_code)]`) | handled: host resize reaches the guest PTY |
| I/O target | `nested`: the daemon's **own stdin** (raw mode, epoll); `network`: a **TCP listener** on 127.0.0.1 | **any host fd**: file, FIFO, tty, or the two peers of a socketpair |
| PTY | none: no `openpty`/`termios`/`/dev/ptmx` anywhere in the crate | yes: the guest pump serves the session PTY; measured 40x120 + resize + keys |
| host reachability | the daemon's terminal, or TCP | `<task>/pty-port.sock`, a unix socket with the attach protocol |
| multi-client | one console per socket | `Busy` / `ForceAttach` via a one-byte preamble (notes/11) |
| readiness | none (a login prompt appears when the guest boots) | the guest's `pty-port.status` (`state=ready|failed`, notes/08-10) |
| maturity | the crate says WIP; tested with a single port | shipped as the default transport in v0.29.0 |

## Why it is not the way to get a PTY here

1. **It has no PTY.** Its two backends bind the console to the daemon's own stdio or to a TCP
   socket. A PTY needs a slave fd, and this crate has no fd/pty abstraction to hang one on -
   adopting it would mean *adding* the PTY path there, not reusing one.
2. **The two control messages a PTY needs are missing.** A session needs the initial window
   (`F_SIZE`) and live resizes (`CONSOLE_RESIZE`); the crate offers neither (fixed 20x20 config,
   resize marked dead code), and `max_nr_ports = 1` leaves no room to keep the console and the
   session apart.
3. **It wants a vhost-user console frontend, which the fork does not have.** `deps/libkrun`'s
   `virtio/vhost_user` frontend exports `VIRTIO_ID_GPU` and `VIRTIO_ID_MEDIA` only, so adding
   virtio-console (ID 3) is fork work; vhost-user also flips **all guest RAM to memfd**, which is
   a launch-shape change with its own memory story.
4. **It is a second daemon to supervise.** A process to spawn, a socket lifecycle, seccomp
   entries - to replace a device that already runs in the worker with no added trust boundary
   (the worker is already the sandboxed child).

## Where it *is* interesting

- Serving the guest's **kernel console** (`hvc0`) from an out-of-process daemon is exactly its
  shape: `nested` for a local human, `network` for a fleet. If cang ever wants many guests'
  consoles on TCP, this is the ready-made backend.
- `VhostUserProtocolFeatures::CONFIG` + its `get_config` show the config-space contract a
  vhost-user console frontend must satisfy - useful if the fork ever grows one.
- Its `nested` backend is the same idea as binding port 0 to the caller's terminal, and its
  `network` backend is the same idea as this map's relay - one layer lower and one port wider
  here, which is what makes PTY, resize and multi-session possible.

## Verdict

For the PTY: **no**. The in-process device plus the guest pump, the worker relay and the
attach-protocol parity already carry a real PTY with size, resize, backpressure and takeover; the
upstream crate would need a frontend device in the fork, memfd RAM, pty support, `F_SIZE`,
`RESIZE` and multiport before it could match that. For the *console*, or for a fleet of consoles
over TCP, it is a reasonable building block.
