---
label: wayfinder:prototype
title: The guide the in-guest agent reads, drafted and proven fetchable
status: open
blocked_by: ["05-record-and-lease-semantics", "06-registry-address-in-guest"]
claimed_by: ""
---

## Question

**Inherit, do not re-decide:** the two JSON bodies, the status codes, the keepalive
loop (`PUT` every 10s, 30s TTL), the `DELETE` shape, `gen`/`ETag` freshness, and
the "no cache, retry with backoff" rule are all settled in
[05](05-record-and-lease-semantics.md). This ticket decides the guide's *content,
versioning and delivery*.

Bob chose a *served* guide ([bob, 2026-12-01](../MAP.md#notes)): `GET /v1/guide`
returns the versioned contract, the guest fetches it once and caches it. Write
the actual artifact and react to it:

- **What it must make possible**: an agent inside a guest writes a `foo` that
  registers itself from the host side and exposes itself to apps in the guest,
  and a `bar` that discovers and calls it - both correct on the first attempt,
  without reading cang's source. Draft the two code snippets verbatim (a `curl`
  registration with its lease renewal; a `bar` that resolves a DNS-SD-shaped name
  and calls it) and check they are the *only* thing a reader needs.
- **The contract half**: the JSON bodies settled in
  [05](05-record-and-lease-semantics.md), the error cases worth naming (unknown
  service, expired lease, registry down, wrong generation), and the scoping story
  as [07](07-label-scoping-and-enforcement.md) settles it - including the honest
  sentence about what the label does not enforce.
- **No URL literals**: [06](06-registry-address-in-guest.md) settled that the
  address is `$CANG_REGISTRY_ADDR` on every launch that has a registry (the
  loopback default always deviates from the compiled constant), so every snippet
  the guide prints must read that variable and say what an absent value means.
- **Versioning and cache**: the guide's version key, where the guest caches it
  (it must survive nothing - the guest filesystem is ephemeral apart from the
  grafts, so name what a second launch costs), and how `bar` notices a version it
  does not understand.
- **Delivery**: served only, or also shipped in the image / grafted through
  `~/.pi` as a pointer for the agent
  (`launch/components/mounts/pi.rs:19`)? The served copy cannot drift; a shipped
  copy is what an *offline* guest reads, so if both exist, say which wins.

Deliverable: the draft guide as a file in this map's `notes/`, plus the live
proof that a guest fetches it, caches it, and that the second fetch is a cache
hit (raw log path recorded). Do not resolve the ticket on the draft alone.

