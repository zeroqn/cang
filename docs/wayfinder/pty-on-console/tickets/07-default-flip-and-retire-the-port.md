---
label: wayfinder:task
title: Flip the default to the console PTY and retire the 50 426 attach port
status: closed
blocked_by: ["01-console-port-carries-the-pty", "02-who-accepts-the-host-clients", "04-frame-delivery-parity", "05-guest-pump-on-a-pipe", "06-host-attach-poll-set"]
claimed_by: ""
---

## Question

Ship the swap in one pass, and only after every arm of the map's Destination has
been observed on a live guest:

- **Unregister the managed attach port** (`launcher.rs:969-984`), and keep exec,
  the workspace relay, waypipe and the Pulse bridge on the one vsock device -
  their ports stay exactly as they are.
- **Decide the fate of the retired surface**: `DEFAULT_ATTACH_PORT = 50 426`
  (`crates/cang-attach-protocol/src/lib.rs:7`), `CANG_ATTACH_PORT`
  (`runtime/launch/config/model.rs:78`) and `ManagedSessionConfig::guest_port`
  - repurposed for the vport, or removed with a typed refusal for anyone who set
  them (`cang-cli-flag-surface-migration` section 7).
- **The vport plumbing** chosen by [03](03-which-vport-does-the-port-become.md)
  and the lifecycle chosen by [02](02-who-accepts-the-host-clients.md), landed
  as one change: launch config, guest env, guest-init, launcher, docs.
- **Docs and invariants**: `README.md`, a `docs/` topic (attach/PTY), and the
  `crates/cang-repository-tests` assertions that pin those files.
- **Arms inherited verbatim** from the map's Destination: transport, pressure,
  frame delivery, lifecycle - each on a live default launch with its raw log
  path. If an arm fails, this ticket reopens rather than the arm being
  documented away.

Deliverable: the change plus `notes/07-default-flip.md` with the green gate
(`cargo fmt --check`, `clippy --all-targets --all-features -D warnings`,
`cargo deny check`, `cargo test`), the live arm table, and a line on what the
vsock attach port's removal means for anyone reading `docs/` afterwards.


**Flipped, 2026-12-03 (bob's call: flip now, keep the vsock path behind a flag).**
The console port is the default transport; `CANG_PTY_TRANSPORT=vsock` keeps the
previous attach path as the A/B control, so the port retirements this ticket lists
(`CANG_ATTACH_PORT`, `DEFAULT_ATTACH_PORT`, `ManagedSessionConfig::guest_port`) are
**deliberately not done yet** - they go with the flag's removal, once the freeze
question is measured. Shipped in v0.29.0 with `scripts/smoke-pty-console.sh` as the
live check.
