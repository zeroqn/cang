---
label: wayfinder:note
ticket: 09-ship-and-docs
---

# The registry, implemented and run: five arms, one real bug caught by running it

2026-12-01. The Rust implementation of tickets 04-08, and the five arms the map's
Destination names. Binary: `nix build .#cang` in the worktree at the commit that
lands this note - `/nix/store/vv21jgic68m2igq9nyv45fp1r7vmkllg-cang-0.27.0` (first
build) and `/nix/store/4dmvj18hx1rqbq6fzlh21i1a5w42c4qh-cang-0.27.0` (after the
seccomp-ordering fix below, which is the binary the arms ran on). Image
`ghcr.io/zeroqn/cang:latest` `f0fb381b`. Host work `probe-09/`; guest logs
`guest.log` and `guest-expiry.log` there.

## What shipped

- `crates/cang/src/runtime/registry/` - `store` (lease table, generation, expiry),
  `auth` (stateless HMAC tokens), `server` (a pure router + one accept loop),
  `guide` (the served asset), `mod` (config, status file, adoption, daemon start).
- `crates/cang/src/runtime/digest.rs` - SHA-256 + HMAC-SHA-256, promoted out of
  `persistent_disks/nix_lower.rs` (which now reuses it) because cang carries no
  digest crate and adding one would move `Cargo.lock` and every vendor hash. The
  RFC 4231 vectors live beside it.
- `cang registry serve|status|stop`, `--registry auto|on|off|<url>`.
- `apply_registry_rules()` (Landlock `All` + one `NetPort`) and
  `assets/seccomp/registry.json` + its resolver, installed by both package
  recipes.
- `docs/service-discovery.md` (the human copy) + `README.md`, with a repository
  test that pins the docs copy to the guide asset byte for byte, and another that
  pins the two `CANG_REGISTRY_*` names across `model.rs` and the guide.

## The arms

| arm | evidence |
|---|---|
| 1. default launch, **no `-p`**, resolves and calls `foo` | `guest.log`: cang set `CANG_REGISTRY_ADDR=http://10.16.1.17:47311` itself, discover `200`, service `foo -> 10.16.1.17:18090`, call returned `foo:ok` |
| 2. one label sees its service, another label does not | same boot: only `foo` visible; a second registration for `cang-someone-else` was invisible |
| 3. killed `foo` drops out within TTL + 5s, **observed** | `guest-expiry.log`: SIGKILL (no `DELETE`) → `t+0s services=1` ... `t+25s services=0`, observed from inside the guest |
| 4. the guide is fetched in the guest and a conditional fetch is free | `200`, 3375 bytes, first line the in-guest section; `If-None-Match` → `304` |
| 5. gates | `cargo fmt --check`, `clippy --all-targets --all-features -D warnings`, `cargo deny check`, 854 `cang` tests, 70 repository tests, `nix build .#cang` |

Two more proofs that only a live run gives:

- **The daemon really is confined**: `/proc/<pid>/status` reads `Seccomp: 2`,
  `Seccomp_filters: 1`, `NoNewPrivs: 1` on the serving process.
- **The `addr` amendment works in the real daemon**: `foo` omitted `addr`
  entirely and the catalogue came back with `"addr": "10.16.1.17"` - the gateway
  the guest must dial, which the registrant could not have known.

## The bug running it caught

The first build's daemon died with
`failed to open seccomp policy '.../share/cang/seccomp/registry.json': Permission
denied` - **Landlock was applied before the policy was read, and the registry
ruleset deliberately does not grant `/nix/store`**. Fixed by splitting
`apply_registry_policy` into `compile_registry_policy()` (before Landlock) and
`apply_registry_policy(&compiled)` (after), keeping the VM worker's
landlock-then-seccomp order while reading outside the ruleset. No test would have
found this: it is an ordering property of a real process under a real ruleset.

## Deviations from ticket 08, recorded rather than quietly dropped

- **The `~/.pi` skill pointer is not shipped, and it is not owed either.** It was
  a proposal of mine at 08's close, not a requirement of the charter round (which
  chose the served guide over the skill). It is declined on its merits: writing
  into the user's own `~/.pi` is a new class of host-side write for cang, and the
  guide already has two homes.
- **`--tsi` remains unproven** - see the defect note in
  [03](03-reachability-contract.md); `docs/networking.md` does not yet carry the
  warning, which is 09's remaining documentation item.

## Not claimed

- No IPv6, no TLS, no auth on `register` beyond the loopback bind and the
  `0.0.0.0` opt-in's shared secret.
- The daemon's own logging is `tracing` at info; there is no request log.
- `--registry on`'s "verify before boot" path ran only in its success case.
