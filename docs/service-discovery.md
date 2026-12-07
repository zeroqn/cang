# Service discovery across the guest boundary

A service running **outside** any cang guest (say `foo`) registers itself with a
host-side registry and names the guest that may see it. An app **inside** a guest
(say `bar`) asks that registry what is available and dials what it finds. No
sidecar runs in the guest: `bar` makes one outbound request and then talks to
`foo` directly.

```text
  host                                guest (cang-<slug>)
  ┌──────────────┐   register         ┌───────────────┐
  │ foo (process)│ ───────────────▶   │  bar          │
  └──────┬───────┘   PUT /v1/register │   │           │
         │  serves 127.0.0.1:9000     │   │ discover  │
         │                            │   ▼           │
  ┌──────▼───────────────┐   dial     │ ┌───────────┐ │
  │ cang registry serve  │◀───────────┼─│ 169.254. │ │
  │ 127.0.0.1:47311      │  discover  │ │   1.2 /  │ │
  └──────────────────────┘            │ │ gateway  │ │
                                      │ └───────────┘ │
                                      └───────────────┘
```

The registry binds **loopback only** by default, so it cannot be read or written
from the host's network. A guest reaches it at the host's default-route gateway,
which cang computes per launch and hands over as `CANG_REGISTRY_ADDR` (with
`CANG_REGISTRY_TOKEN` beside it). Both are absent when no registry is running, and
absent means *no registry* - never a default address to guess at.

## Commands

```bash
cang registry serve     # run the daemon in the foreground
cang registry status    # pid, bind, and the address guests use
cang registry stop      # stop it (unconditional; logs what was live)
```

`cang --registry auto|on|off|<url> -- ...` decides what a launch does about it:
`auto` (the default) starts a daemon if none is running and carries on without one
if it cannot, `on` starts it and verifies it answers before the guest boots, `off`
never hands over an address, and a URL overrides the address handed over.

## Configuration

`~/.config/cang/cang.toml`:

```toml
[registry]
port = 47311          # default; the daemon refuses to start if another process holds it
ttl = 30              # default registration lifetime in seconds (5..600)
auth = "token"        # "none" serves the unfiltered catalogue to anyone who asks
# bind = "0.0.0.0"    # opt-in: reachable from the LAN, and then `secret` is required
# secret = "..."      # the register secret for that opt-in
```

## Network mode

The guest side is one outbound HTTP request, so discovery needs the **default**
network mode. Under `--tsi` a guest cannot open arbitrary outbound TCP at all
(`connect()` fails with `ENODEV`, see [networking.md](networking.md)), so the
registry is unusable there: register and discover from a default-mode guest.

## What the registry is, and is not

- Leases are **in memory**: a registration lives while something renews it and
  disappears within TTL + 5s of the renewals stopping. A daemon restart is a
  clean slate - every guest that had a registration is ephemeral too.
- The catalogue is filtered by an **HMAC token** minted per guest from a secret in
  `/tmp/cang-<uid>/registry/`. It proves which guest *session* asked; it does not
  make a hostile process inside that guest behave, and two guests started from one
  directory share a label.
- It never **proxies or load-balances**: `bar` dials `foo` itself. It never reaches
  *into* a guest - a service inside a guest cannot be discovered from outside
  (that would need `--publish`, which is fixed at launch).

## The guide the daemon serves

`GET /v1/guide` returns the contract below, from the same binary that answers
`/v1/discover`, so the two cannot disagree. This file is that copy: a repository
test compares the two byte for byte. `GET /` and `GET /index.html` serve the same
bytes, so a client that knows only the daemon's address lands on the contract
instead of a `404`.

---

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
