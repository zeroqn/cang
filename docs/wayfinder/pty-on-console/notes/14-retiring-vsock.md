
# 14 - Retiring the vsock transport

Ticket 07 kept `CANG_PTY_TRANSPORT=vsock` as the A/B control. `bob` retired it once
the numbers were in, and this note records the evidence and what went with it.

## The decision inputs

Time from launching `cang` to the first shell prompt on a pty 40x120, two runs each:

| transport | run 1 | run 2 |
|---|---|---|
| console port (default) | 2.63 s | 3.14 s |
| `CANG_PTY_TRANSPORT=vsock` | 2.78 s | 3.00 s |

A wash - the spread within one transport is larger than the difference. The console port
is also strictly more capable (resize reaches the guest, `--force` takeover, a readiness
fact in `pty-port.status`, and now the joint-tested `cang-console-pty` crate). The flag's
only remaining value was as a control arm, and it cost a second guest code path the live
smoke never exercised.

## What was removed

- `CANG_PTY_TRANSPORT` and `arm_active()`: the console port is the only transport
  (`pty_console_port.rs` is now just the port name and the guest env pair).
- The guest's whole vsock attach path: the pre-start handshake, `handle_pre_start_client`,
  `PreStartClientResult`, `run_event_loop`, `serve_session_clients`, `serve_client`,
  `read_post_start_attach_request`, `serve_attached_client`, the forced-takeover request
  reader and `ClientResult::Takeover`. `cang-guest-init`'s session module went from 3640
  to 2591 lines; eleven tests went with the code they tested (441 remain).
- The host's transport selector: the launch always registers the console port, and the
  attach socket a session dials is always `<task>/pty-port.sock`.

## Verified after

- `cang` 857 tests, `cang-guest-init` 441, `cang-console-pty` 20; clippy `-D warnings`,
  fmt clean; `nix build .#cang` and `.#cang-musl` both green.
- Live smoke **5/5** with the retired-transport build, and the same smoke with
  `CANG_PTY_TRANSPORT=vsock` set in the environment still passes - the variable is now
  inert rather than an error, which is the behaviour a leftover export in a shell should
  have.
- The two-client arm still refuses the second client with the `--force` hint and serves
  the forced one.

## What is deliberately left for a follow-up

The guest no longer binds the vsock attach port, but the launch still *registers* it
(`launcher.rs`, `vsock_device_add_unix_port(vsock, managed.guest_port, ...)`) and the
active-task record still carries `managed_attach_socket` / `managed_guest_port`. That
registration is a wasted listener per launch, not a correctness problem. Removing it
means touching the readiness gate (`managed_ready`'s vsock branch and its attach-socket
handshake probe), the Landlock rule for that socket, the record's compatibility surface,
and `CANG_ATTACH_PORT` / `DEFAULT_ATTACH_PORT` - while keeping
`attach_socket_uid`/`attach_socket_gid`, which the relay socket's hand-over still uses.
That is its own change with its own live verification, not a tail-end edit to this one.
