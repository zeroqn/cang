---
label: wayfinder:note
ticket: 08-agent-guide
---

# The throwaway reference registry, run for real

2026-12-01. A ~200-line Python registry ([08-stub/registry.py](08-stub/registry.py))
implementing tickets 04-07's contract, a stub service
([08-stub/foo.py](08-stub/foo.py)) and a guest-side client
([08-stub/bar.sh](08-stub/bar.sh)), run against a live cang guest. **Not cang
code**: throwaway, kept only because the findings below are its real output.

Provenance: guest booted with the binary built at `0fda1522`
(`/nix/store/fznp99llngbfpciyf0w8vxfka8is8b07-cang-0.27.0/bin/cang`), image
`ghcr.io/zeroqn/cang:latest` `f0fb381b`; host workdir `/home/dev/disp/probe-08`
(the guest's `/workspace`); raw logs `guest.log`, `registry.log`, `foo.log`,
`watcher.log` there.

## What ran, and what each arm showed

Registry on `127.0.0.1:47311` (06's bind default), secret in `secret` (0600),
token minted as 07 settled. `foo` on `127.0.0.1:18090`, renewing by re-`PUT`
every 10s.

| arm | where | result |
|---|---|---|
| 1. discover at the gateway address | **in guest** | `200`, `etag="5"`, one service `foo -> 10.16.1.17:18090` |
| 2. call the discovered endpoint | **in guest** | `foo:ok` - the round trip closes through `addr`+`port`, not through a name |
| 3. unauthenticated discover | **in guest** | `401 {"error":{"code":"unauthenticated","message":"missing bearer token"}}` |
| 4. `If-None-Match` | **in guest** | `304` |
| 5. SIGKILL `foo`, no `DELETE` | **in guest** | visible at t+0..25s, **gone at t+30s** - the lease expired, observed rather than assumed |
| 6. `auth = "none"` | host | unfiltered catalogue returns both labels; `?guest=cang-alpha` narrows; `?guest=nobody` is `200` + empty list (05 Q9) |
| 7. two endpoints, one name | host | a **set**: `18090` and `18091` both listed for one service |
| 8. token for label A asking `?guest=B` | host | `401 label_mismatch` - the code invented during the prototype, not in 05 |
| 9. `"guest": "*"` | host | visible to a token holder alongside its own services |

**The 03 gateway path holds for the real bind default**: a guest reached a
`127.0.0.1`-bound registry at `http://10.16.1.17:47311` and a
`127.0.0.1`-bound service at `10.16.1.17:18090`. That is the combination 06 chose
and 03 could only test with a throwaway listener.

## Findings - what 05's schema looks like once implemented

These are [09](../tickets/09-ship-and-docs.md)'s real input.

1. **`addr` is wrong for a loopback-bound service, and this is the one blocker.**
   05 says `addr` is "what a client dials" and always present. But with 06's
   loopback default, the dialable address is the host's **gateway**, which the
   registrant does not know and cannot compute (it is a property of the host's
   routing table, not of `foo`). `foo` had to be *told* `--addr 10.16.1.17`;
   a real `foo` would most naturally register `169.254.1.2` or its own bind
   address - both unreachable for a loopback bind. Two candidate repairs:
   (a) the registry substitutes the guest-dialable address when the endpoint
   declares `"addr": "auto"` (or omits it) - one string comparison, and `foo`
   needs no host knowledge; (b) `foo` must bind `0.0.0.0` and register
   `169.254.1.2`, which throws away 06's security default. **(a) is the
   recommendation.**
2. **`txt` is per-service in the JSON but per-endpoint in the registration**, so
   a re-`PUT` of one endpoint rewrote the `txt` seen for the other (observed:
   both endpoints reported `{"v":"2"}` after only `18090` was re-registered).
   Decide: `txt` is service-level (a register updates every endpoint of that
   service - the simple reading, and what the JSON implies), or it nests under
   `endpoints`.
3. **`guest` vs the token's label is undefined in 05/07.** A token for `A`
   asking `?guest=B` had no specified answer; the stub used
   `401 label_mismatch`. That name is now in the schema by accident.
4. **Register's response is ambiguous**: 05 says "record echoed", the stub
   returned the whole catalogue. Pick one; `{"generation": n, "service": {...}}`
   is the smaller answer a client can verify without a second call.
5. **`DELETE` without `port`** had no specified meaning; the stub deletes every
   endpoint of that `(name, guest)`. Say so explicitly, or require `port`.
6. **The `fqdn`'s domain is nowhere defined** - the stub invented
   `svc.cang.internal`. 05 fixes the label/service part but not the suffix;
   the guide prints it, so it needs a decision (and 07's `auth = "none"`
   interacts: `_.foo` names mean nothing to a client that filters by addr).
7. **`ttl_secs` bounds** were never stated. The stub enforces 5..600; say so, or
   the guide's "ask for a longer TTL" advice is unverifiable.
8. **Expiry precision**: with TTL 30 and a 5s reaper, the observed disappearance
   was exactly 30s because the expiry check also runs per request. Worth stating
   in the guide as "gone within TTL + 5s", which is what a client should budget
   for, not "exactly TTL".
9. **`generation` moved on registration, deletion *and* expiry** (3 -> 5 across
   the run). 05 says "monotonic on mutation"; expiry is a mutation, and a client
   polling with `If-None-Match` must not be surprised by a `304` that hides an
   expiry.
