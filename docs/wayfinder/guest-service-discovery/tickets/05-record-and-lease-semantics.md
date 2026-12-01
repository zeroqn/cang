---
label: wayfinder:grilling
title: The record, the lease and what a guest sees when the registry is down
status: open
blocked_by: ["03-reachability-contract"]
claimed_by: ""
---

## Question

Fix the wire format and the state model, so [06](06-registry-address-in-guest.md)
and [08](08-agent-guide.md) have something stable to document.

- **The record.** One row per (service name, guest label, endpoint). Borrow
  DNS-SD's fields so a real DNS front can be added later: name
  (`_foo._tcp.svc.cang.internal`), target, port, proto, TXT-shaped metadata
  (version, health URL), plus the lease's `expires_at` and a catalogue
  `generation`/ETag. Is `target` the name `host.containers.internal`, the IP
  `169.254.1.2`, or both?
- **Multiple endpoints per name.** Two `foo` replicas registered for one guest:
  return all, first-listed, round-robin, or refuse the second registration?
- **The lease.** Who renews - the registrant (`curl` on a timer, the least
  machinery) or something cang supervises? Default TTL, GC interval, and what the
  keepalive call is (`PUT` the same record, a dedicated `/v1/renew`). etcd's
  split is the model: grant, keepalive, delete-on-expiry, and *the expiry is the
  deregistration event*, so `foo` crashing leaves nothing behind.
- **Deregistration.** Is there an explicit `DELETE`, or is expiry the only exit?
  Both is fine; only-expiry is simpler and self-healing.
- **Degraded operation.** Registry down: does `bar` get `503`, an empty
  catalogue, or a cached last-known answer with its generation? xDS's file-at-a-
  well-known-path precedent says a cached answer with a TTL is acceptable - but
  then where is that cache, given the guest filesystem is ephemeral apart from
  the grafts?
- **Versioning.** `/v1/` in the path, a `generation` in the body, or both; and
  what a client does when it sees a generation it cannot parse.

Deliver the chosen schema as a literal JSON example for `/v1/register` and
`/v1/discover` in the ticket's resolution, because
[08](08-agent-guide.md) will publish exactly those two bodies.

