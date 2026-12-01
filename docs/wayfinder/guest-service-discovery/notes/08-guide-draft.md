---
label: wayfinder:note
ticket: 08-agent-guide
---

# Guide draft: registering a service and discovering it from a cang guest

**This is the artifact to react to.** It is written from the stub in
[08-stub/](08-stub/), which ran green (see [08-prototype.md](08-prototype.md)),
and it assumes **finding 1** is repaired as recommended: an endpoint may omit
`addr` (or pass `"auto"`) and the registry substitutes the address a guest must
dial. Everything else follows 04-07 verbatim.

---

## For the agent inside a guest: discover and call a service

Your guest has two variables when a registry is available:

```sh
echo "$CANG_REGISTRY_ADDR"    # e.g. http://10.16.1.17:47311 - absent means NO registry
echo "$CANG_REGISTRY_TOKEN"   # an opaque bearer token bound to this guest's label
```

If `CANG_REGISTRY_ADDR` is empty there is no registry: stop, and tell the user to
run `cang registry serve`. Do not guess an address.

List what this guest may see (a catalogue *miss is not an error* - you get
`200` and an empty list):

```sh
curl -fsS -H "Authorization: Bearer $CANG_REGISTRY_TOKEN" \
  "$CANG_REGISTRY_ADDR/v1/discover" | jq .
```

```json
{ "generation": 5,
  "services": [ { "name": "foo", "fqdn": "_foo._tcp.svc.cang.internal",
                  "guest": "cang-myrepo",
                  "endpoints": [ { "addr": "10.16.1.17", "port": 9000,
                                   "proto": "tcp", "priority": 0, "weight": 0 } ],
                  "txt": { "version": "1.4.2", "health": "/healthz" } } ] }
```

**Dial `endpoints[].addr:port`.** Do not try to resolve `fqdn` or `target`: a
guest may have no resolver at all, and the address in the record is the one that
works. Pick the first endpoint in `weight`-then-`priority` order.

Poll cheaply: send `If-None-Match: "<generation>"` and treat `304` as "nothing
changed". Records expire **within TTL + 5s** of their owner dying. If a call to a
discovered endpoint fails, re-discover before concluding the service is gone.

## For the developer of the service (`foo`), running outside any guest

Register once, then renew by re-sending the same request every 10s - **renewal is
the same `PUT`**, there is no separate renew route:

```sh
REG=http://127.0.0.1:47311        # the DAEMON's own bind, on the host
every_10s() {
  curl -fsS -X PUT "$REG/v1/register" -H 'Content-Type: application/json' -d '{
      "name": "foo", "guest": "cang-myrepo", "ttl_secs": 30,
      "endpoints": [ { "port": 9000 } ],
      "txt": { "version": "1.4.2", "health": "/healthz" } }'
}
```

- `guest` is the label of the guest that may see the service: the guest's
  hostname, `cang-<workspace-slug>`. `"*"` makes it visible to every guest.
- **Omit `addr`** (or send `"auto"`) unless the service is reachable at a fixed
  address: the registry fills in the address guests must dial. If you send an
  explicit `addr` you own the consequence - `169.254.1.2` only works for a
  listener bound to `0.0.0.0`/all interfaces.
- `ttl_secs` defaults to 30 and is clamped to 5..600. Stop renewing and the
  registration disappears; that is the intended way to be garbage-collected.
- On a clean shutdown, `DELETE` instead of waiting:
  `curl -X DELETE "$REG/v1/services/foo?guest=cang-myrepo&port=9000"`
- Errors are `{"error": {"code": "...", "message": "..."}}`: `400` bad body,
  `401` unauthenticated, `404` unknown registration on `DELETE`.

## What this does not do

- It is not a proxy and not a load balancer: `bar` dials the endpoint directly.
- The label is **advisory against a determined in-guest process** - a token
  proves which guest *session* asked, not that the process asking is well behaved.
- Two guests started from the same directory share one label.
- Nothing here reaches *into* a guest: a service inside a guest cannot be
  discovered by anything outside it (that would need `cang ... --publish`).

---

## Questions for bob before this is final

1. Does the guide live at `GET /v1/guide` on the daemon (served, versioned, cannot
   drift) with the same text shipped in `docs/service-discovery.md` for humans -
   and if the two ever disagree, which is authoritative?
2. Should the guide be a `~/.pi` skill as well, so an agent picks it up before it
   has discovered anything? (cang already grafts `~/.pi` into every guest.)
3. Is the "no registry means stop and tell the user" line right, or should the
   guide fall back to a documented default address?
