---
label: wayfinder:task
title: Prove the reachability contract on a live guest
status: closed
blocked_by: []
claimed_by: "pi arm-03 (child-free, agent, 2026-12-01)"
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


## Resolution

**The assumption holds, in two independent default-mode boots.** A host listener
bound to `0.0.0.0:PORT` answers from inside the guest at `169.254.1.2:PORT`,
`host.containers.internal:PORT` and `host.docker.internal:PORT` (`rc=0`, body
naming the bind); a `127.0.0.1`-only listener does **not** at `169.254.1.2`
(`rc=7`), but **does** at the host's default-route gateway address (`10.16.1.17`
here, `rc=0`) - passt's default `--map-host-loopback`, live because default mode
omits `--no-map-gw`. `169.254.1.1` is a DNS forwarder only (port 18081 timed out,
`rc=28`). The guest's own address *is* the host's LAN address (`10.16.3.63`, read
from `/proc/net/fib_trie`), which is why the host is unreachable from inside by
that address (`rc=7`). Control: the guest's own `127.0.0.1:18081` refuses
(`rc=7`).

Evidence, provenance, the arm table and the reproduce commands:
[notes/03-reachability-contract.md](../notes/03-reachability-contract.md)
(binary built from this worktree at `0fda1522`, image `ghcr.io/zeroqn/cang:latest`
`f0fb381b`, raw logs under `/home/dev/disp/probe-03/`).

**The `--tsi` repeat is unmeasured, not skipped**: `--tsi` does not boot at HEAD.
Both attempts die in `cang-guest-init` with
`failed to open loopback configuration socket: No such device (os error 19)`
after `Warning: dummy interface socket failed`, i.e. in TSI mode the guest has no
network device and the loopback step cannot even open its socket
(`crates/cang-guest-init/src/guest_init/components/net/loopback.rs:26-36`).
That is a separate defect (a mode that cannot boot), recorded in the note and
carried as out of scope on the map; TSI is not a candidate registry transport
today.

Consequences handed on: [06](06-registry-address-in-guest.md) now chooses between
the stable `169.254.1.2` address for a `0.0.0.0` bind and the host- and
network-dependent gateway address for a loopback bind, and
[07](07-label-scoping-and-enforcement.md) inherits the measured fact that a
`0.0.0.0` bind is reachable from the host's own subnet.

## Follow-up (2026-12-01, after the `--tsi` fix)

The `--tsi` arm could not be measured when this ticket closed because the mode
could not boot. It boots now (`bf48f8b5`, commit "tsi: a guest without an IP stack
surface"), so the arm was re-run and its answer is worse than "unmeasured": in
TSI mode the guest has **no IP path outward at all**. Measured from inside a TSI
guest, `connect()` fails `ENODEV` for `127.0.0.1`, the host's LAN address and the
default-route gateway; `lo` is not configured (the step is skipped by design) and
the only working route is a `-p` two-hop mapping in its documented direction.

So the registry's guest side - one outbound HTTP request - works only in the
default network mode. That is now stated in `docs/networking.md` and
`docs/service-discovery.md` rather than left for a user to discover.
