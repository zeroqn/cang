---
label: wayfinder:research
title: What the guest/host transport actually is today
status: closed
blocked_by: []
claimed_by: "pi child cang-transport-audit (agent, 2026-12-01)"
---

## Question

Before any design: can a process inside a default-mode cang guest reach a
service listening on the host, and at which address must that service bind? What
can `--publish` express in the other direction? What identity and lifecycle hooks
exist for a registration, and which existing channel could carry one without new
networking?

## Resolution

Resolved read-only against `bcaecc2c` with `path:line` citations; full detail in
[notes/02-cang-transport-reality.md](../notes/02-cang-transport-reality.md).
The findings that constrain every design ticket:

1. **The read path already exists; the inbound path does not.** A host listener
   on `0.0.0.0:PORT` is reachable from every guest as
   `host.containers.internal:PORT` (the name cang writes into `/etc/hosts`,
   `prepared_root/etc.rs:11-12,153`), so a registry needs no `-p` and no sidecar.
   `169.254.1.2` is **not** a generic loopback proxy: `--map-guest-addr` targets
   the host's *assigned/global* address, so a loopback-only listener stays
   unreachable at that address (`plan.rs:41`, `passt(1)` 407-416). A
   host-loopback path exists only through passt's default gateway mapping, which
   cang leaves on in default mode and disables in pasta mode
   (`plan.rs:36-72` vs `:74-92`) - **inference from the manual, untested**.
2. **`--publish` cannot carry this direction**: it maps host->guest, its grammar
   is fixed before launch, and `--tsi` rejects UDP, ranges, bind addresses and
   port 0 (`runtime/publish.rs:36-64`, `launcher.rs:1025-1033`).
3. **The guest has a label, not an id.** Hostname is `cang-<workspace-slug>`
   (`launch/plan.rs:514-516`); the unique task id never leaves the host
   (`session/rootfs/task/mod.rs:451-458`), and no `CANG_*` var carries it
   (`launch/config/model.rs:55-75`). Only allowlisted image env reaches the
   guest (`model.rs:83-112`), and there is no `--env` flag - so an address must
   come from a cang-authored const, an `/etc/hosts` line, or the record itself.
4. **A guide reaches the guest two ways without a cang change**: an image file,
   or `-v SOURCE:TARGET[:ro]` (`cli/mod.rs:385-393`); `~/.pi` is already grafted
   (`mounts/pi.rs:19`).
5. **Existing channels**: exec, attach and the workspace relay all have the
   *guest* listen; the Pulse bridge is the only existing guest->host-loopback
   transport (guest connects out, host dials a fixed `127.0.0.1` port,
   `launcher.rs:922-937`) and is the precedent if the registry must bind
   loopback.
6. **Verdict**: no sidecar is needed for registration/discovery. Its single
   falsifying assumption - that the `0.0.0.0` listener really is reachable at
   `169.254.1.2` from a default-mode guest - is handed to
   [03](03-reachability-contract.md) as a live arm, because the tree records only
   the negative half of the contract.

