
## Routes

| route | what it answers |
|---|---|
| `GET /`, `GET /index.html`, `GET /v1/guide` | this contract, byte for byte |
| `GET /v1/health` | `{"generation": N}` and nothing else - a liveness probe, no auth |
| `GET /v1/discover` | the catalogue this guest may see; needs `Authorization: Bearer $CANG_REGISTRY_TOKEN`; a miss is `200` with an empty list, and `If-None-Match` answers `304` |
| `PUT /v1/register` (or `POST`) | register a service, or renew its lease by sending the same body again; host-side and loopback-local, so it needs no token |
| `DELETE /v1/services/<name>?guest=<label>&port=<port>` | withdraw one endpoint, or every endpoint of that service when `port` is omitted; `204` on success |

A registered route asked with another method answers `405`, and any other path
answers `404`. Both, like every refusal, carry
`{"error": {"code": "...", "message": "..."}}`.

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
