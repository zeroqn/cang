---
label: wayfinder:grilling
title: Where the registry lives and who starts it
status: closed
blocked_by: ["03-reachability-contract"]
claimed_by: "pi (agent, 2026-12-01)"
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



## Resolution

Decided with bob in a four-round grilling, 2026-12-01, after the tree was read
for the confinement facts ([notes/04](../notes/04-confinement-facts.md)).

**Shape.** `cang registry serve | status | stop`, plus a `[registry]` table in
`cang.toml` for `bind`, `port` and `ttl`. One registry **per state root**
(`[state] location`, so one per user), **host-only**: nothing ships into the
image and the guest needs no client beyond a plain TCP/JSON tool, because the
advertised address is the measured `169.254.1.2` / `host.containers.internal`
([03](03-reachability-contract.md)). Default port **47311** (IANA user range,
outside the ephemeral range cang's own listeners draw from); overridable in
config and by `--registry <url>`.

**Lifecycle.** The daemon is re-exec'd **detached into its own session** and
outlives its launcher: no idle timeout, ended only by `cang registry stop` or a
reboot. Single instance by **adoption**: a second start adopts the running one
through its status file instead of failing; a status file whose pid is dead
(checked with the same pid + `proc_start_time_ticks` + `boot_id` identity fields
`active-task` uses) is reclaimed with one logged line. `stop` is
**unconditional** and logs the live count (`stopping with 3 live
registrations`); `status` is where you look before stopping.

**Launch surface.** `--registry auto | on | off | <url>`:
- `auto` (**default**): if no registry runs, start one detached; if that fails
  (port held by a foreign process, directory unwritable), **carry on without a
  registry** and log one line - never blocks an ordinary `cang -- bash`.
- `on`: start it if needed, then **verify it answers before the guest boots**;
  fail the launch otherwise (the CI / demo value).
- `off`: never hand the guest a registry address.
- `<url>`: overrides the address handed to the guest. The flag is **plumbing
  only** - it never reconfigures or stops a running daemon.

**State.** Leases are **memory only**; `cang registry status` prints the live
table. A restart is a clean slate, which is semantically right: every lease
belongs to a live guest and every guest is ephemeral. That is also why the
status/pid file lives **outside the state root**, at
`/tmp/cang-<uid>/registry/` (0700, one file per state-root hash) - the shape the
one existing daemon precedent uses (`cang workspace serve`,
`session/workspace_server.rs:222-257`), and it cannot mislead a rebooted host the
way a stale state-root file would. It also keeps `cang ps`'s scan free of a
third exception (`task_control/mod.rs:748-750`).

**Clients.** `foo` registers with plain JSON over TCP from any language: no SDK,
no cang on the client side, no shared library.

**Confinement** (bob's ruling on this ticket's first round: apply Landlock and
seccomp to the daemon). Both are **new artifacts, not reuse**:
- a zero-argument `apply_registry_rules()` in `runtime/landlock.rs` modelled on
  `apply_render_server_rules` (`:820-836`), at `LandlockMode::All` with
  **exactly one `NetPort` rule for the configured port** - so an accidental
  second listener is a refusal - running as a hard requirement (a kernel without
  ABI v6 makes the daemon refuse to start rather than degrade). Filesystem: the
  state root it writes, plus `/nix/store` RO+X if it ever dlopens.
- a new `crates/cang/assets/seccomp/registry.json` with its own resolver
  constant, installed beside the other two policies. The VM-worker
  `default.json` **cannot** be reused: it lists 105 syscalls with
  `mismatch_action: "trap"` and has no `accept4` (nor `mremap`, `pipe2`,
  `prlimit64`, `getsockname`, `readv`/`writev`, `epoll_pwait`, `ppoll`), so the
  first `accept` would be `SIGSYS`; `render-server.json` is closer but lacks
  `accept4`, `listen` and `shutdown`.
- two constraints that shape the code: Landlock and seccomp filter the **calling
  thread only**, so both are applied on the main thread before the accept loop
  spawns anything; and `all`/`relax` **bail on an unexpected retained fd**, so no
  state file may be open when the ruleset is applied.
- `ConnectTcp` is unrestricted in every mode by design
  (`landlock.rs:306,813-819`), so "the registry makes no outbound connection" is
  a code fact, not an enforced one - recorded here, not fixed here.

**Wiring sites, to land in one pass.** `cli/mod.rs` (three verbs, the
`--registry` value and its tests); `runtime/landlock.rs` (the new entry point);
the new seccomp asset + resolver constant; `nix/pkgs/cang-rust.nix` and
`nix/pkgs/cang-prebuilt.nix` (install the asset beside the existing two); the
launch plan/config for `--registry`; `docs/networking.md` or a new
`docs/service-discovery.md` plus `README.md`; and the
`crates/cang-repository-tests` invariants that pin those files.

**Typed refusals**, all cheap and before any state is written: port held by a
foreign process (named, from `/proc`), registry directory unwritable, a stale
status file (reclaimed with a log, not an error), and `stop` with nothing
running (informational, exit 0).

**Deliberately left to other tickets:** which channel carries the address to
`bar` and which bind is chosen ([06](06-registry-address-in-guest.md)); whether a
registration needs a token and what label scoping can enforce
([07](07-label-scoping-and-enforcement.md)); the wire format and lease fields
([05](05-record-and-lease-semantics.md)); and `auto_start` as a config
convenience rather than a flag (not scheduled).

