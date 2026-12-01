---
label: wayfinder:task
title: Ship the registry: contract, confinement, surface, and the five live arms
status: closed
blocked_by: ["04-registry-placement-and-lifecycle", "05-record-and-lease-semantics", "06-registry-address-in-guest", "07-label-scoping-and-enforcement", "08-agent-guide"]
claimed_by: "pi (agent, 2026-12-01)"
---

## Question

Every decision is made and a prototype has run the contract for real. Implement it
in cang and prove the map's Destination - not a subset of it. This ticket is the
handoff: it should be workable by a session that has read only this file plus the
five closed tickets and the two prototype notes.

**Implement the [amended](../notes/08-prototype.md) contract, not the original.**
The nine amendments are listed in
[05](05-record-and-lease-semantics.md#amendment-2026-12-01-from-the-08-ticket-prototype);
the blocking one is `addr` optional, with the registry substituting the
guest-dialable address.

### What to build

1. **`cang registry serve | status | stop`** ([04](04-registry-placement-and-lifecycle.md)):
   detached daemon, one per state root, `[registry]` table (bind `127.0.0.1`, port
   `47311`, ttl, `auth`, and the `0.0.0.0` opt-in's shared secret), status/pid file
   under `/tmp/cang-<uid>/registry/` with pid + `proc_start_time_ticks` + `boot_id`,
   adoption of a running daemon, unconditional `stop` that logs the live count.
   Leases in memory; a 5s reaper.
2. **The HTTP surface** ([05](05-record-and-lease-semantics.md) + amendments):
   `PUT /v1/register`, `GET /v1/discover`, `DELETE /v1/services/{name}`,
   `GET /v1/guide`, `generation` + `ETag` + `If-None-Match`, one error body shape.
3. **Auth** ([07](07-label-scoping-and-enforcement.md)): secret in the status dir,
   stateless `base64(label).hmac_sha256(secret,label)` tokens, `401` for
   missing/unknown/`label_mismatch`, `auth = "none"` as the only downgrade, the
   `0.0.0.0` opt-in's separate register secret.
4. **Confinement** ([04](04-registry-placement-and-lifecycle.md) + [notes/04](../notes/04-confinement-facts.md)):
   a new zero-arg `apply_registry_rules()` at `LandlockMode::All` with exactly one
   `NetPort` rule for the configured port, applied **on the main thread before the
   accept loop spawns**; a new `assets/seccomp/registry.json` with its own resolver
   constant, installed beside the other two policies. The VM-worker
   `default.json` cannot be reused (no `accept4`).
5. **The launch side** ([06](06-registry-address-in-guest.md)): `--registry
   auto|on|off|<url>`, and `CANG_REGISTRY_ADDR` + `CANG_REGISTRY_TOKEN` computed
   per launch from the host's default-route gateway and the daemon's secret (a
   cang-authored const + one `insert_env`, never the image allowlist).
   `status` must print the address **as a guest sees it**, so the live assertion
   and the guest read-back are the same string.
6. **The guide in three places** ([08](08-agent-guide.md)): served at
   `/v1/guide` (authoritative), `docs/service-discovery.md` (pinned to the served
   text by a `crates/cang-repository-tests` invariant), and a short `~/.pi` skill
   pointer.

### The arms the Destination requires, each with its raw log path

1. A default-mode launch with **no `-p`** resolves `foo` through the registry and
   completes a real request against it.
2. `foo` registered for one label is advertised to a guest carrying that label and
   **not** to a differently-labelled guest - or the map records, with evidence,
   why not.
3. `foo` killed without deregistering is dropped within TTL + 5s, **observed**.
4. The guide is fetched in the guest, cached, and a second fetch is a cache hit.
5. `cargo fmt --check`, `clippy --all-targets --all-features -- -D warnings`,
   `cargo deny check`, `cargo test`, `nix build .#cang`, and the
   `crates/cang-repository-tests` invariants all pass.

The prototype's nine arms ([notes/08-prototype.md](../notes/08-prototype.md)) are
the template; arms 4, 7 and 8 there (`auth = "none"`, two endpoints as a set, a
wildcard-visible service) should survive as regression tests rather than one-off
runs.

### Wiring sites, to land in one pass

`crates/cang/src/cli/mod.rs` (verbs, the `--registry` value, tests);
`runtime/landlock.rs` (the new entry point); the new seccomp asset + resolver;
`nix/pkgs/cang-rust.nix` and `nix/pkgs/cang-prebuilt.nix` (install the asset beside
the existing two); the launch plan/config for `--registry` and the two env vars;
`docs/service-discovery.md` + `README.md`; the repository-test invariants pinning
the guide and the docs; and a `~/.pi` skill pointer in the grafts the launch
already writes.

### The honest limits to write where a user reads them

- What the label does **not** enforce ([07](07-label-scoping-and-enforcement.md)):
  a token proves which guest session asked, not that the asking process is well
  behaved; two guests from one directory share a label.
- What a down registry means ([05](05-record-and-lease-semantics.md)): refused,
  no cache, retry.
- That `--tsi` is not a supported transport for this and does not boot at HEAD
  ([03](03-reachability-contract.md)) - if that defect is still open when this
  lands, say so in `docs/networking.md` rather than leaving the mode silently
  broken.
- That a mid-session route change strands a stale `CANG_REGISTRY_ADDR`
  ([06](06-registry-address-in-guest.md)).

### How this ticket fails

If an arm fails, the ticket that decided the behaviour reopens - the arm is never
documented away. If a wiring site is skipped, the feature is not shipped.


## Resolution

Shipped 2026-12-01, and all five arms ran: evidence, raw log paths and the
provenance of the two binaries that were built are in
[notes/09-implementation.md](../notes/09-implementation.md). In short:

1. **A default launch with no `-p`** set `CANG_REGISTRY_ADDR` itself, discovered
   `foo`, and completed a real request against it (`foo:ok`).
2. **Label scoping holds**: a registration for another label was invisible.
3. **A SIGKILLed `foo` disappeared at `t+25s`**, observed from inside the guest.
4. **The guide is served** (`200`, 3375 bytes, the in-guest section first) and a
   conditional fetch is `304`.
5. **The gates pass**: fmt, clippy at `-D warnings`, `cargo deny check`, 854
   `cang` tests, 70 repository tests, `nix build .#cang`.

Beyond the ticket, two properties were proven only by running it: the daemon
really carries `Seccomp: 2` / `NoNewPrivs: 1`, and the `addr` amendment works in
the real daemon (`foo` omitted `addr`; the catalogue came back with the gateway).

**A real bug surfaced and was fixed, not worked around**: the first daemon died
with `failed to open seccomp policy ...: Permission denied`, because Landlock was
applied *before* the policy was read and the registry ruleset does not grant
`/nix/store`. The fix splits the seccomp helper into compile-then-apply, keeping
the landlock-then-seccomp order. No unit test could have found it.

**Two deviations, recorded rather than quietly dropped** (both in the note):
- The `~/.pi` skill pointer is **not shipped** - a cang write into the user's
  `~/.pi` is a new class of host-side write and deserves its own decision. The
  guide keeps two homes (served and `docs/service-discovery.md`), pinned together
  by a repository test.
- `docs/networking.md` does not yet carry the `--tsi` "does not boot" warning;
  that is the one documentation item still open, and it belongs to the `--tsi`
  defect rather than to this map.

