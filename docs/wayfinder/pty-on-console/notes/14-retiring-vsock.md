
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

## Follow-up landed: the dead vsock registration is gone (2026-12-03)

The launch no longer registers a vsock unix port for the managed attach socket:

```
- vsock_device_add_unix_port(vsock, managed.guest_port, &managed.attach_socket, true)
```

The guest never listens on it after the retirement, so it was a listener per launch
that nothing dialled. Three tests changed with it, because they asserted the retired
channel:

- `managed_session_adds_vsock_listener_and_starts_before_host_socket_exists` became
  `a_managed_launch_adds_the_console_port_and_no_attach_vsock_port`, which asserts the
  console port device is built, that *no* vsock port is registered for the attach
  socket's path, and that the launch does not need a host-side socket before start.
- `waypipe_and_managed_session_register_independent_vsock_channels` now expects one
  vsock channel (waypipe's) instead of two, with the absence asserted by path so a
  reintroduced registration fails the test rather than merely changing a count.
- `managed_session_vsock_registration_failure_is_setup_failure_and_frees_context`
  became `managed_session_console_port_failure_is_setup_failure_and_frees_context`: the
  console port is the session's only terminal channel now, so *its* setup failure is the
  one whose cleanup and no-start guarantee must hold.

Gates: `cang` 857, `cang-guest-init` 441, `cang-console-pty` 20, clippy `-D warnings`,
fmt, `nix build .#cang`, live smoke 5/5, two-client arm green.

## Still open, and why it is not a tail-end edit

`managed_ready` keeps the vsock readiness branch behind a probe trait: the attach-socket
`prepare_attach_socket` / `repair_attach_socket_with_namespace_root` / handshake-probe
code is now unreachable, but deleting it also deletes the exec-socket hand-over's tests
and the namespace-scope tests that share that module's scaffolding. Two attempts at an
automated removal in that file left it uncompilable mid-way (a `const` with no braces
swallows the next block; an `impl` block outlives its type), so it is reverted and left as
one focused change with the file read end to end. The same applies to the record's
`managed_attach_socket` / `managed_guest_port` keys and `CANG_ATTACH_PORT` /
`DEFAULT_ATTACH_PORT`: they are dead but harmless, and their removal has to keep old
records parsing while `attach_socket_uid`/`gid` stay (the relay socket's hand-over uses
them).
