---
label: wayfinder:grilling
title: Where the registry lives and who starts it
status: open
blocked_by: ["03-reachability-contract"]
claimed_by: ""
---

## Question

cang owns this feature ([bob, 2026-12-01](../MAP.md#notes)), but "cang owns it"
has at least three shapes and they differ in what `foo` can do before any guest
exists:

1. **A `cang` subcommand**: `cang registry serve` / `status` / `stop`, a daemon
   with a state root, a pid file and a listening port. Pro: a host service can
   register with no guest running, which is the user's actual story ("foo
   launches, then selects which guest"). Con: a second long-lived process cang
   owns, with a lifecycle, a refusal shape for "already running" and "port
   taken", and a supervision story when it dies.
2. **An internal helper** (the `internal libkrun-network-enter` /
   `internal nix prep` pattern): started by a launch, dies with the session.
   Pro: no daemon lifecycle at all. Con: `foo` cannot register until a guest is
   already up, and the catalogue dies whenever the last `cang` process exits -
   which inverts the user's described flow.
3. **A `[registry]` table in `cang.toml` plus the subcommand**, so defaults
   (enabled, port, bind, TTL) are configuration and the CLI is only verbs.

Settle, with the consequences named:

- Which shape, and whether a bare `cang` launch starts the registry implicitly
  (`--no-registry` opt-out, mirroring `--scx on|off`) or requires it to be
  already running.
- **Where the lease table lives**: under the state root
  (`<state-root>/registry/`), a temp dir, or memory only - and whether it
  survives a reboot.
- **Whether a non-cang client can register**: `foo` is an ordinary host process
  with `curl`; the API must not require a cang-side SDK.
- **The wiring sites** this commits cang to, listed so the change lands in one
  pass: `crates/cang/src/cli/mod.rs` (verbs or flags), the launch plan
  (`runtime/launch/plan.rs`), `nix/pkgs` + `nix/image` if the binary ships in the
  image, `docs/` and `README.md`, and the `crates/cang-repository-tests`
  invariants that pin those files.
- **The refusal shape**: registry already running, port already bound, stale pid
  file, state root unwritable - one typed refusal each, cheap and before any
  state is written.

