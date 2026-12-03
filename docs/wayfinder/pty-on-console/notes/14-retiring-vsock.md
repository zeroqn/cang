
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

### Second pass, same day: the readiness module itself

`managed_ready` is now the console-port readiness and nothing else: 1327 -> 721 lines
(834 deletions, 228 insertions), with the unreachable vsock half removed -
`ReadyProbeState`, `ReadyProbeError`, `prepare_attach_socket`,
`repair_attach_socket_with_namespace_root`, `verify_repaired_socket`, the
`HandshakeProbe` trait and its two probe types, `is_transient_*`, `socket_path_bytes`,
`HANDSHAKE_PROBE_READ_TIMEOUT`, and `ReadyOptions`' transport selector. What it keeps is
what a console-port session needs: the pump's status file, the relay socket's hand-over,
the exec socket's repair, the timeouts, and the namespace-root scope the hand-overs have
to run inside.

Eleven tests stay, each a subject that still exists (status-file readiness, the exec
hand-over, the dead-worker report, the partial status file, the timeout arithmetic). The
eight that went tested the probe and the attach-socket preparation that no longer exist.

**What the deletion exposed.** The vsock socket carried a path-length check at
allocation; the relay socket - which lives in the caller-chosen *task directory*, and is
now the session's only terminal transport - carried none. `bind` would have failed with a
message naming neither the limit nor the path's length. `cang-console-pty`'s `bind` now
checks the 107-byte `sun_path` limit and names the path, its length and the limit
(`a_socket_path_past_the_platform_limit_is_refused_by_name`).

Gates: `cang` 846, `cang-guest-init` 441, `cang-console-pty` 21 (17 unit + 4 joint),
clippy `-D warnings` workspace-wide, fmt, `nix build .#cang`, live smoke 5/5, the
two-client arm (refused second client, forced takeover).

### What is still not done

The active-task record still carries `managed_attach_socket` and `managed_guest_port`, and
`CANG_ATTACH_PORT` / `DEFAULT_ATTACH_PORT` still feed the guest's session config and the
record's compatibility surface. They are dead values now (the guest's session reads the
console-port name instead), but removing them changes what an older record parses as, and
`attach_socket_uid`/`gid` must stay because the relay socket's hand-over uses them. That
is a record-format change with its own tolerance tests, not a rename.

### Third pass: the dead values themselves (record + guest env)

The active-task record no longer carries the guest vsock attach port:

- `ManagedTaskRecord` / `ManagedTaskSpec` lost `attach_socket` and `guest_port`; the
  serialized keys `managed_attach_socket` and `managed_guest_port` are no longer written.
- Parsing still *accepts* them: a record written before the retirement is detected by
  those keys and read for what it has (`managed_pty_socket`, `managed_protocol_version`),
  which is what makes an in-flight older launch still listable. `cang attach` on such a
  record now names the reason instead of dialling a path with no listener: *"has no
  console-port socket to attach to; it was launched before the console port became the
  session transport"*.
- `ManagedSessionConfig` lost `guest_port`, and the guest is no longer handed
  `CANG_ATTACH_PORT`; the guest's session config lost its `port` field with it, and its
  `parse_required_u32` helper went with the last caller.

Two things deliberately stayed:

- `ManagedSessionConfig.attach_socket`. It is no longer a socket anything binds, but its
  **parent directory** is what the Landlock policy grants the worker, and the worker still
  binds the *exec* socket there. The field is documented as the socket directory now, so
  the sandbox rule keeps a truthful source rather than a dangling one.
- `attach_socket_uid` / `attach_socket_gid`: the relay socket's hand-over chowns to them.
- `DEFAULT_ATTACH_PORT` (50_426): the number stays *reserved* in the workspace relay's port
  allocation, so a relay never lands where an older guest or tool expects the session's
  attach port.

Gates: `cang` 846, `cang-guest-init` 441, `cang-console-pty` 21, clippy `-D warnings`
workspace-wide, fmt, both Nix builds, live smoke 5/5, two-client arm green.

### The path-length check fired on a real launch (found by the release smoke)

The block-lower release smoke failed with cang's own refusal:

```
console-port relay socket '…/tasks/workspace-2121548-…/pty-port.sock' is 121 bytes,
exceeding the Linux Unix socket pathname limit of 107 bytes
```

The relay socket lived in the **task directory**, whose depth is the caller's choice
(that state root put it at 121 bytes), while every other worker socket had always been
allocated in the short runtime dir (`/tmp/cang-<uid>/a-<hash>.sock`) for exactly this
reason. Moving the socket to the runtime dir as `pty-<hash>.sock` fixes the class, not
the instance:

- `managed_attach_socket::allocate_pty_relay` allocates it beside `a-*`/`e-*`/`wr-*`,
  with the same budget check and stale-socket cleanup;
- `ManagedSessionConfig.pty_socket` carries it to the worker (bind), the readiness gate
  (hand-over) and the record (what `cang attach` dials);
- the name-based preamble detection went with it: every session socket is a relay now, so
  `attach_to_socket` says so explicitly instead of sniffing `pty-port.sock`, and
  `PTY_PORT_SOCKET_NAME` / `is_relay_socket` / `relay::socket_path` are deleted;
- the smoke finds the socket where the worker logs it (`helper.stderr.log`), since the
  task record is gone by the time a foreground launch returns.

The 107-byte check itself stays, as a guard that now never fires.
