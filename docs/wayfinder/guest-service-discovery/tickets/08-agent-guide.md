---
label: wayfinder:prototype
title: A throwaway reference registry, and the guide derived from it
status: open
blocked_by: ["04-registry-placement-and-lifecycle", "05-record-and-lease-semantics", "06-registry-address-in-guest", "07-label-scoping-and-enforcement"]
claimed_by: ""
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
