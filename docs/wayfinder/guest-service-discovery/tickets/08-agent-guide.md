---
label: wayfinder:prototype
title: A throwaway reference registry, and the guide derived from it
status: closed
blocked_by: ["04-registry-placement-and-lifecycle", "05-record-and-lease-semantics", "06-registry-address-in-guest", "07-label-scoping-and-enforcement"]
claimed_by: "pi (agent, 2026-12-01)"
---

## Question

The contract is settled on paper ([04](04-registry-placement-and-lifecycle.md),
[05](05-record-and-lease-semantics.md), [06](06-registry-address-in-guest.md),
[07](07-label-scoping-and-enforcement.md)) and no code exists. Raise the fidelity
cheaply: **build a throwaway reference implementation** - a small registry speaking
05's contract exactly, a stub `foo` that registers and renews, a stub `bar` that
discovers and calls - run the whole thing **from inside a cang guest**, and derive
the guide from what survived contact with reality.

Prove, one line each, with the transcript recorded:

1. **The loopback path works for real.** The registry listens on `127.0.0.1` and a
   guest reaches it at the gateway address 06 settled. 03 measured the gateway
   path with a throwaway listener; this proves it for the actual bind default a
   user will get.
2. **Register → discover → call round-trips** through the record's `addr` + `port`
   (not through the DNS-SD name, which a guest may not be able to resolve).
3. **The lease behaves**: keepalive every 10s holds it; SIGKILL `foo` and it is
   gone within TTL + reaper (35s), observed rather than assumed.
4. **The token filters**: a `CANG_REGISTRY_TOKEN` for one label sees that label's
   services and gets `401` without one; `[registry] auth = "none"` shows
   everything.
5. **Freshness**: a second `discover` with `If-None-Match` returns `304` and the
   generation matches.

Deliverables: the stub under this map's `notes/` (throwaway, not cang code), the
draft guide text, the guest transcript and log paths, and - the most valuable
output - **a list of every place 05's schema was ambiguous or awkward once
implemented**. That list is [09](09-ship-and-docs.md)'s real input.

Do not resolve on the draft alone: the guest transcript is the proof. A
prototype ticket resolves with bob reacting to the artifact, so the guide is not
final until he has read it.

## Why this replaced its earlier shape

As first charted, this ticket asked for a guide *served by the registry* and
proven fetchable - which cannot happen before [09](09-ship-and-docs.md) builds the
daemon. Restated as a prototype, it is decisive on its own and de-risks 09: the
schema, the token, the lease and the gateway address are all exercised before a
line of Rust is written.


## Prototype run (2026-12-01) - awaiting bob's read

Built and ran for real: a ~200-line reference registry, a stub `foo` renewing
every 10s, a guest-side `bar`, all kept throwaway in
[08-stub/](../notes/08-stub/). Nine arms passed, five of them **inside a live
guest** at 06's gateway address - including the lease expiring on its own after a
`SIGKILL` (gone at t+30s) and an unauthenticated `401`. Full arms table and raw
log paths: [notes/08-prototype.md](../notes/08-prototype.md).

The artifact to react to is the **guide draft**:
[notes/08-guide-draft.md](../notes/08-guide-draft.md).

Its real output is the findings list in the prototype note, of which **one blocks
09**:

> **`addr` cannot be filled in by a service that binds loopback.** 05 says `addr`
> is "what a client dials", but with 06's loopback default that is the host's
> gateway - a property of the host's routing table that `foo` neither knows nor
> can compute. The stub had to be told `--addr 10.16.1.17` by hand. Recommended
> repair: **`addr` becomes optional; omitted or `"auto"` means the registry
> substitutes the guest-dialable address.** The alternative (services must bind
> `0.0.0.0` and advertise `169.254.1.2`) throws away 06's security default.

The other eight findings are smaller schema decisions the prototype exposed
(`txt` per-service vs per-endpoint, `label_mismatch`'s status code, register's
response shape, `DELETE` without `port`, the `fqdn` suffix nobody defined,
`ttl_secs` bounds, expiry precision, and `generation` moving on expiry). Each is
listed with its evidence in the same note; 09 should not start until they are
settled.

This ticket stays **open** until bob has read the guide and answered the three
questions at its foot (served vs shipped authority, `~/.pi` skill or not, and what
"no registry" means for a client).



## Resolution

Read by bob, 2026-12-01, who accepted the prototype's findings and fixed the
guide's homes. The prototype itself is recorded in
[notes/08-prototype.md](../notes/08-prototype.md) (nine arms, five inside a live
guest) and the artifact he reacted to is
[notes/08-guide-draft.md](../notes/08-guide-draft.md).

**All nine schema findings are settled** and written back as an amendment on
[05](05-record-and-lease-semantics.md) - the blocking one being `addr` optional
with the registry substituting the guest-dialable address. 09 implements the
amended contract, not the original.

**The guide lives in three places, with one authority:**
1. **`GET /v1/guide` on the daemon** - authoritative, versioned, served from the
   same binary that serves `/v1/discover`, so it cannot describe an API the
   daemon does not speak.
2. **`docs/service-discovery.md`** - the human copy, pinned to the served text by
   a `crates/cang-repository-tests` invariant so the two cannot drift silently.
**Two homes, not three.** A `~/.pi` skill was put on the table while this ticket
was worked - cang already grafts `~/.pi` into every guest, so an agent would meet
the contract before it discovers anything - and it was **declined**: cang writing
into the user's own `~/.pi` is a new class of host-side write, and the guide has no
business living in three dialects. `docs/service-discovery.md` is the place a
human or an agent reads it from, and the daemon serves it at `/v1/guide`.

**The three questions at the draft's foot**, answered:
- Served copy authoritative, docs copy test-pinned to it (above).
- **Not** a `~/.pi` skill: proposed while working this ticket, declined for the
  reason above. A `~/.pi` skill entered as my own reintroduction of an option he
  had already passed on in the charter round, and a bundled "go" at this ticket's
  close swept it back in - recorded here so the record stops implying a debt.
- **"No registry" means stop and tell the user**, never a silent fallback to a
  default address - the same ruling [06](06-registry-address-in-guest.md) made for
  an absent `CANG_REGISTRY_ADDR`.

