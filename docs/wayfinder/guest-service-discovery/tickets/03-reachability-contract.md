---
label: wayfinder:task
title: Prove the reachability contract on a live guest
status: open
blocked_by: []
claimed_by: ""
---

## Question

Every design decision below assumes one sentence the tree has never tested: **a
host process bound to `0.0.0.0:PORT` is reachable, from a default-mode cang
guest, at `169.254.1.2:PORT` / `host.containers.internal:PORT`**. Clear it, or
the map's shape changes from "host registry + HTTP" to "per-guest bridge or
sidecar" and tickets [04](04-registry-placement-and-lifecycle.md) through
[08](08-agent-guide.md) must be rewritten rather than resolved.

Run one boot, one host-side listener set, and record what actually connects.
Minimum arms:

1. **`0.0.0.0:PORT`** - the shape `docs/networking.md:80-87` smoke-tests but
   never records a result for. Reachable from the guest at
   `host.containers.internal`, at `169.254.1.2`, or both?
2. **`127.0.0.1:PORT`** - the registry's *safe* bind if it works. Reachable at
   `169.254.1.2`? At the host's default-route gateway (passt's
   `--map-host-loopback` default, which default mode leaves on)? Or not at all?
3. **the host's own LAN address (`IP:PORT`)** - to tell arm 1 apart from "the
   whole host is reachable".
4. **Name resolution**: `getent hosts host.containers.internal` inside the guest,
   plus `/etc/resolv.conf` and `ip route`, so a later ticket knows the name and
   the gateway the guest actually has.
5. **Repeat 1 with `--tsi`** - pasta passes `--no-map-gw` and drops loopback by
   construction, so the answer is expected to differ and the difference must be
   written down rather than assumed.

Deliverable: `notes/03-reachability-contract.md` with the exact commands, the
guest's `ip addr`/`ip route`/`resolv.conf`/`getent` output, one OK/NO line per
URL, and the raw guest log path. Then rewrite the map's "Starting facts" to state
the contract positively, and re-scope the design tickets if any arm fails.

Do not decide the registry's bind address here - only report which binds are
reachable from where, so [06](06-registry-address-in-guest.md) can choose.

