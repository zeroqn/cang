# 13 - `cang-console-pty`: the transport as its own crate

Asked whether the PTY should be a standalone crate, measured the seam, and did it.
The answer was yes for the **two data-plane halves**, not for "the PTY".

## Why the seam was already real

| piece | lines | non-std deps | in-crate coupling |
|---|---|---|---|
| worker relay (now `relay.rs`) | 635 | `anyhow`, `tracing` (+ protocol) | none - its `crate::` hits were `pub(in ...)` markers |
| guest port transport (now `port.rs`) | 502 | `anyhow`, protocol | none - same |
| `cang-attach-protocol` | 559 | - | already its own crate |
| CLI client (`attach.rs`) | 3150 | - | 18 refs: profiler, `task_control`, input policy |
| guest pump (`session.rs`) | 3649 | - | 26 refs: identity, permissions, status files |

Two files that move bytes and depend on nothing but the protocol crate, a crate boundary
that cost only visibility changes, ~10 call sites each.

## What the crate is

```
crates/cang-console-pty/
  src/relay.rs   the worker's listener, the preamble, bus/force, the buffers
  src/port.rs    the guest's PortTransport: framing, the ring, flush semantics
  tests/joint.rs the two halves driven against each other, over a bridge that
                 reproduces the console device's shape (two one-directional fds to
                 the relay, one bidirectional port to the pump)
```

The CLI client and the guest pump stayed where they are: one is session policy
(raw mode, filtering, detach), the other guest policy (identity, permissions,
status files). The one-byte preamble and the socket name moved into
`cang-attach-protocol`, next to the frames, because the CLI that writes the byte and
the relay that strips it must agree on it - that needed no new crate at all.

## The bug the joint test found on its first run

A client that bundles its preamble with its first frames had those frames forwarded
to the port **before** the `Detach` that announces the previous session ended:

```
relay->port 7 bytes:  [3,0,0,0,2,'a','a']            Data "aa"
relay->port 18 bytes: [3,0,0,0,8,'t','a','k'...]     Data "takeover"   <- wrong order
relay->port 5 bytes:  [5,0,0,0,0]                    Detach
```

`read_client_preamble` appended the trailing bytes straight into `to_port` while it
decided what the preamble meant, so the queue for a takeover was built in the wrong
order. On a live force the pump would have applied the new client's input to a session
it was about to end. It now returns the trailing bytes, and each arm queues the
`Detach` first (`the preamble is stripped` + `a forced client is announced to the pump
as a detach`, which asserts the *order*, not just presence).

No unit test on either side could see this: the relay's own tests assert the detach
when the client writes nothing with its preamble, and the port never knew the relay
buffered. That is exactly the argument for the crate.

## Wiring, and the two traps

Five sites: `members`, `default-members`, `[workspace.dependencies]`, the workflow's
`cargo test --package` list, and `nix/pkgs/cang-rust.nix`'s `cargoDeps` hash. The two
that bit: an untracked crate is invisible to `nix build` (the flake source is git), and
the vendor hash must be re-derived by emptying it and reading `got:` from the failure.

## Measured after

`cang` 859 + `cang-guest-init` 452 + `cang-console-pty` 20 (16 unit, 4 joint) = 1331,
clippy `-D warnings` across the workspace, `nix build .#cang` and `.#cang-musl` both
green, live smoke 5/5, and the two-client arm still refuses the second client and
serves the forced one.
