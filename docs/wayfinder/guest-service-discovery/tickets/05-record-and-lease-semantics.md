---
label: wayfinder:grilling
title: The record, the lease and what a guest sees when the registry is down
status: closed
blocked_by: ["03-reachability-contract"]
claimed_by: "pi (agent, 2026-12-01)"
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



## Resolution

Decided with bob over two grilling rounds, 2026-12-01. Nine decisions, and the
schema below is the one [08](08-agent-guide.md) will publish verbatim.

**1. The record** - DNS-SD vocabulary, with the address authoritative because a
guest cannot be trusted to resolve a name (03 measured no `getent` in a guest's
non-login shell):

```json
{ "generation": 42,
  "services": [ { "name": "foo",
                  "fqdn": "_foo._tcp.svc.cang.internal",
                  "guest": "cang-myrepo",
                  "endpoints": [ { "target": "host.containers.internal",
                                   "addr": "169.254.1.2",
                                   "port": 9000, "proto": "tcp",
                                   "priority": 0, "weight": 0 } ],
                  "txt": { "version": "1.4.2", "health": "/healthz" },
                  "registered_at_unix_secs": 1764000000,
                  "expires_at_unix_secs": 1764000030 } ] }
```

`addr` + `port` are what a client dials; `target` is the DNS-SD-compatible name
(and what an `/etc/hosts` line would carry, [06](06-registry-address-in-guest.md));
`txt` is free-form string→string with the guide pinning the conventional keys;
`priority`/`weight` are carried for SRV compatibility.

**2. The table is a set, upserted idempotently.** Key `(name, guest, addr, port)`.
Re-registering a key updates `txt` and renews the lease; a new key adds an
endpoint; the response lists endpoints by `weight` then `priority`. Nothing is
refused as "already registered", because a re-register is what a restart looks
like.

**3. The lease: 30s TTL, 10s keepalive, renewal is a re-`PUT`** - no separate
`/v1/renew` route, so the whole client is `curl` in a `sleep 10` loop. `ttl_secs`
is per-record overridable (bounded) and `[registry] ttl` sets the default. Expiry
is evaluated on every request *and* by a 5s reaper, so a killed `foo` is gone
within TTL + 5s.

**4. Deregistration is explicit *and* implicit**:
`DELETE /v1/services/{name}?guest=<label>&port=<port>` for a clean exit, with
expiry as the backstop. The guide leads with `DELETE`.

**5. Versioning and freshness**: `/v1/` in the path, a monotonic `generation` in
the body, and a strong `ETag` equal to it, honoured with `If-None-Match` → `304`.
A guest holding generation 41 that receives 41 knows it is current; one that
receives a number it cannot parse knows the registry is newer than its guide.

**6. A down registry is a missing catalogue, said plainly**: connection refused,
and the guide's snippet retries with backoff. **No cache at all** - with `auto`
start and a 30s TTL a cache would mostly serve staleness, and a snapshot file at a
well-known path (the xDS file-delivery trick) is **ruled out of scope** on the
map: a file outlives the process, so it would turn a missing catalogue into a
confident stale answer.

**7. The label travels as a query parameter**: `guest` is required on
`/v1/register` and optional on `/v1/discover`, where absent means **unfiltered**
(so `foo` can see its neighbours and a human can debug with one `curl`).
`"guest": "*"` is reserved for "visible to every guest" and is documented as
**advisory** - [07](07-label-scoping-and-enforcement.md) owns what anything can
enforce.

**8. No health probing.** The lease *is* the health signal: alive is renewing,
dead is expiry. The registry never connects out, which keeps its network use to
exactly the one bind its Landlock `NetPort` rule permits
([04](04-registry-placement-and-lifecycle.md)). Richer health is `bar`'s business.

**9. Status codes**: `200` discover (an empty `services` list when nothing
matches - a catalogue miss is not an error), `200` register (idempotent upsert,
record echoed), `204` delete, `304` on a matching `If-None-Match`, `400`
malformed body or `ttl_secs` out of range, `404` only for `DELETE` of an unknown
key, and one error body shape: `{"error": {"code": "...", "message": "..."}}`.



## Amendment (2026-12-01, from the [08](../tickets/08-agent-guide.md) prototype)

The reference implementation ran the contract for real and forced nine choices
this ticket left open. All nine are now settled; the first is the one that
mattered.

1. **`addr` becomes optional.** Omitted or `"auto"` means the **registry**
   substitutes the address a guest must dial. Reason: with
   [06](06-registry-address-in-guest.md)'s loopback bind default, the dialable
   address is the host's default-route gateway, a routing-table property the
   registering service neither knows nor can compute (the prototype had to be
   hand-fed `--addr 10.16.1.17`). An explicit `addr` is still honoured for a
   service that really is reachable at a fixed address - and it is then the
   registrant's problem, which the guide says out loud.
2. **`txt` is service-level.** A registration replaces the `txt` for *every*
   endpoint of that `(name, guest)` - which is what the JSON implies and what the
   prototype observed when a re-`PUT` of one endpoint rewrote the other's view.
3. **The token's label is authoritative on `discover`.** A token for `A` asking
   `?guest=B` is `401` with code **`label_mismatch`** (named here so it stops
   being an accident), while a missing/unknown token stays `unauthenticated`.
4. **Register responds `{"generation": n, "service": {...}}`** - the record
   echoed, not the whole catalogue, so a client verifies without a second call.
5. **`DELETE` requires `guest` and `port`**; without them it is `400`
   `bad_request` rather than an ambiguous bulk delete.
6. **The `fqdn` suffix is `svc.cang.internal`**, fixed here because the guide
   prints it.
7. **`ttl_secs` is clamped to 5..600**; outside that is `400` `bad_request`.
8. **Expiry is documented as "gone within TTL + 5s"** (TTL plus the reaper
   interval), never "at TTL", even though the prototype observed exactly 30s
   because expiry is also evaluated per request.
9. **Expiry increments `generation`**, so a polling client's `If-None-Match`
   cannot hide a service disappearing.

