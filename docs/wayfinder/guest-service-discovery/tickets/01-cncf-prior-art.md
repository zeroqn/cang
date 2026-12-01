---
label: wayfinder:research
title: What CNCF already solved here, and what not to adopt
status: closed
blocked_by: []
claimed_by: "pi child cncf-prior-art (agent, 2026-12-01)"
---

## Question

Does CNCF have a project this effort can reference? For each candidate: what it
actually is, its maturity, and the one mechanism worth copying for a single-host
microVM runtime whose guests share no L2 segment. Separate the *patterns* from
the *products*, and be explicit about what is licence-blocked or
platform-blocked.

## Resolution

Resolved by a research subagent against CNCF's own `landscape.yml` (maturity
dates) plus each project's repo/licence file; full table, URLs and the
"unverified" list in [notes/01-cncf-prior-art.md](../notes/01-cncf-prior-art.md).
Headlines:

1. **Copy three patterns, adopt no project.** (a) etcd's three-way lease -
   `LeaseGrant(ttl)` / keepalive / delete-on-expiry, where *the deletion is the
   deregistration event*; (b) DNS-SD's PTR/SRV/TXT vocabulary as the record
   shape, so names outlive the transport; (c) xDS's "the control plane may be
   delivered as a file at a well-known path", plus a per-resource TTL, so a guest
   holding a stale catalogue can *detect* it instead of guessing.
2. **Rejected as components**: Karmada, EndpointSlice controllers and MCS-API
   ServiceImport (each presupposes an API server per member we do not have);
   Submariner and Skupper (they route across a boundary that does not exist on
   one host - keep only their "data plane vs discovery plane" split); NATS (a
   second daemon with its own persistence story); Serf/memberlist/mDNS/avahi (no
   shared datagram segment: every guest sits behind its own user-mode NAT);
   Open Service Mesh (archived 2023-06-30).
3. **Consul is the closest product and is unvendorable**: BUSL-1.1 since 1.17,
   IBM-held. Its *shape* - one catalogue with an HTTP **and** a DNS read surface
   - is worth copying; its code is not.
4. **Maturity corrections that matter**: Skupper is genuinely absent from CNCF's
   landscape (treated as not-CNCF); `external-dns` is `kubernetes-sigs`, not an
   independent CNCF project; Karmada graduated 2026-09-03 and NATS 2026-11-02
   even though project sites still say "incubation".
5. **Two traps, both structural rather than implementational**: gossip and
   multicast cannot cross the VM boundary, so anything peer-to-peer or
   "the registry pushes into the guest" is a design error before it is a bug; and
   a k8s-shaped API needs a control plane, so copy the *record* and the
   *lifecycle*, never the object graph.

