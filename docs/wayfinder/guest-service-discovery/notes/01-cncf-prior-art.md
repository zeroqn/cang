---
label: wayfinder:note
ticket: 01-cncf-prior-art
---

# CNCF prior art for "a host-side registry that an out-of-guest service registers into, and an in-guest app discovers from": three patterns and two traps are worth copying, no project is worth adopting

Survey done 2026-12-01 for the guest-service-discovery map. CNCF maturity below is read
from CNCF's own landscape data (`github.com/cncf/landscape/blob/master/landscape.yml`, the
source landscape.cncf.io renders, which carries `project:` plus the `accepted:` /
`incubating:` / `graduated:` dates) and cross-checked against each project's own site or
repo. Where a project's site disagrees with the landscape data, the landscape data is
quoted and the disagreement is named. Licences are from the repo `LICENSE` files.

## 0. The problem in cang's own terms, before any prior art

Facts from this worktree (a research note may be wrong about cang; these were read):

| cang fact | where |
|---|---|
| default net: libkrun virtio-net + `passt`/`pasta`; guest env `CANG_USE_PASST=1` | `crates/cang/src/runtime/launch/config/model.rs:61`, `docs/networking.md` |
| **one private network namespace + one pasta per session**; cang "still does not create a shared/global rootless network namespace" | `docs/networking.md` |
| pasta is started with `--map-guest-addr 169.254.1.2` and `--dns-forward 169.254.1.1` | `crates/cang/src/runtime/vm/network/plan.rs:41,43`, `.../network/addresses.rs:3` |
| every guest `/etc/hosts` carries `169.254.1.2 host.containers.internal host.docker.internal` | `crates/cang/src/runtime/vm/prepared_root/etc.rs:153` |
| guest `/etc/resolv.conf` is normalised to `nameserver 169.254.1.1` | `crates/cang-guest-init/src/guest_init/components/net/dns.rs:4` |
| `-p/--publish` is **guest -> host only** (`passt -t/-u`); `--tsi` is a two-hop `HOST_PORT:GUEST_PORT` map and rejects UDP | `docs/networking.md` |
| the documented host-alias smoke test is `python3 -m http.server 18080 --bind 0.0.0.0` on the host, then `curl http://host.containers.internal:18080/` in the guest | `docs/networking.md` |
| `cang ps` / `cang kill` already read one per-task active-task record | `crates/cang/src/runtime/session/workspace_server.rs:47` |

Two consequences decide the whole survey. (a) **The read path already exists**: a host
daemon on a fixed port is reachable from every guest as `host.containers.internal:PORT`, and
we control `/etc/hosts` and `/etc/resolv.conf` in the guest. (b) **The peer-to-peer path does
not exist**: guests do not share an L2 segment, cannot enumerate each other, and nothing is
published host->guest. So "which guest has which service" can only be answered by a
component on the host, and the in-guest side can only *ask* (or be told at boot).

## 1. The CNCF catalogue

| project | CNCF status (verified) | what it actually is | the ONE mechanism worth copying | licence |
|---|---|---|---|---|
| **etcd** <https://etcd.io/> | **graduated** 2020-11-24 | Raft KV store; k8s' datastore | **lease**: `LeaseGrant(ttl)` -> id, `Put(key, lease=id)`, client keepalive, keys deleted on expiry and the deletion surfaces as a **watch event**. Registration *is* a lease renewal; deregistration is "stop renewing". <https://etcd.io/docs/v3.5/learning/api/> | Apache-2.0 |
| **CoreDNS** <https://coredns.io/> | **graduated** 2019-01-24 | plugin-chained DNS server; the k8s cluster DNS | **DNS as the discovery interface**: a stub zone answered by our own plugin chain, so `getaddrinfo`, `curl`, glibc and gRPC `dns:` all work with zero client code. Its `etcd` plugin serves **SkyDNS-format keys** (`/skydns/...`) and is explicitly limited — "Only a subset of DNS record types are implemented, and subdomains and delegations are not handled at all" <https://coredns.io/plugins/etcd/> | Apache-2.0 |
| **Envoy** (xDS) <https://www.envoyproxy.io/> | **graduated** 2018-11-28 | L7 proxy; also the origin of the xDS control-plane protocol | **the protocol shape, not the proxy**: SotW vs incremental (Delta), per-type stream vs ADS, a per-resource **TTL** field, and — decisive for us — resources may be delivered **"via the filesystem or by querying one or more management servers"**, with REST-JSON (long) polling as a third variant <https://www.envoyproxy.io/docs/envoy/latest/api-docs/xds_protocol> | Apache-2.0 |
| **xDS spec** <https://github.com/cncf/xds> | CNCF-hosted spec repo (a working group, `xds-wg@lists.cncf.io`; not a `project:` entry) | the proto/typed-struct definitions the xDS family is written against | the "one typed envelope, many resource types" schema discipline | Apache-2.0 |
| **gRPC** <https://grpc.io/> | **incubating** 2017-02-16 | RPC framework | **pluggable name resolution**: a target URI whose scheme picks the resolver — `dns:` (default), `unix:`, **`vsock:cid:port`**, `ipv4:`/`ipv6:` <https://github.com/grpc/grpc/blob/master/doc/naming.md>. Discovery can therefore be "what string do I hand the client", not "which library do I link" | Apache-2.0 |
| **Kubernetes** EndpointSlice <https://kubernetes.io/> | **graduated** 2018-03-06 (project) | the k8s API that tracks *which endpoints back a Service* | **sharded endpoint objects with a stable owner + ready/not-ready conditions**, `discovery.k8s.io/v1`, "Stable since Kubernetes v1.21" <https://kubernetes.io/docs/concepts/services-networking/endpoint-slices/>; the shape to copy is the *record* (service id, per-endpoint addr/port, state, generation) | Apache-2.0 |
| **MCS-API** (ServiceImport/ServiceExport) <https://github.com/kubernetes-sigs/mcs-api> | **not an independent CNCF project** — a `kubernetes-sigs` repo implementing KEP-1645; no landscape entry | the multi-cluster Service API | **export/import as an explicit two-sided handshake** ("this provider consents to be discovered") — the model for a `register` that is opt-in per service, not ambient | Apache-2.0 |
| **Karmada** <https://karmada.io/> | **graduated** 2026-09-03 (incubating 2023-12-12; note karmada.io/docs still says "incubation project") | k8s objects propagated to N member clusters | **push fan-out of one declarative object plus per-member status** — the exact "which member has which service, and is it healthy" question we have, answered without a query protocol | Apache-2.0 |
| **Submariner** <https://submariner.io/> | **sandbox** 2021-04-28 ("Submariner is a Cloud Native Computing Foundation sandbox project", its README) | direct L3 connectivity between pods/services across clusters, plus **Lighthouse** for cross-cluster service discovery | the split: a **data plane that makes the endpoint reachable** and a **discovery plane (Lighthouse) that publishes cluster-local services with their cluster's DNS name** — kept as two components | Apache-2.0 |
| **Skupper** <https://skupper.io/> | **not CNCF**: absent from the landscape, and skupper.io/community only says "open source project ... Apache 2.0 ... hosted at GitHub under the skupperproject" (whether an application ever existed: **unverified**) | L7 "application network": routers carry messages between sites, *service addresses are virtual* | **site-local address + virtual service name**: the consumer always dials the same name, the router resolves it per site. That is the honest model for "inside vs outside the VM" without giving the guest a routable host address | Apache-2.0 |
| **KubeEdge** <https://kubeedge.io/> | **graduated** 2024-09-11 | k8s at the edge: CloudCore <-> EdgeCore | **CloudHub as a websocket server that watches, caches and pushes** to each edge, so one cloud-side writer serves many disconnected-ish nodes <https://kubeedge.io/docs/architecture/cloud/cloudhub> | Apache-2.0 |
| **NATS** <https://nats.io/> | **graduated** 2026-11-02 (nats.io renders "Graduated Project"; accepted 2018-03-15) | messaging: subjects, pub/sub, request/reply, JetStream | **subject-based naming + request/reply without a registry**: `$SRV.*` service-API subjects, wildcards, queue groups — discovery as "publish a ping and collect replies", no catalogue <https://docs.nats.io/nats-concepts/subjects> | Apache-2.0 |
| **Linkerd** <https://linkerd.io/> / **Istio** <https://istio.io/> | both **graduated** (2021-07-28 / 2023-07-12) | service meshes | only one idea we do not otherwise have: **identity-scoped discovery** (who is allowed to resolve/reach a name is part of the name's policy) — SPIRE/SPIFFE (graduated) is where that lives | Apache-2.0 |
| **Open Service Mesh** <https://openservicemesh.io/> | **archived** — "The OSM project has been officially archived by the CNCF", `cncf/toc#1044`, listed at <https://www.cncf.io/archived-projects/> | was a SMI-based mesh | warning only: a mesh that only ships sidecar injection into k8s dies with its host platform | Apache-2.0 |
| **Akri** <https://docs.akri.sh> | **sandbox** 2021-09-14 | "a Kubernetes Resource Interface for the Edge" — discovers leaf devices and publishes them as k8s resources | precedent that "discovery" in CNCF-land always ends as *resources in an API server* — the trap in §4 | Apache-2.0 |

## 2. Non-CNCF prior art that matters more than half the above

* **RFC 2782 SRV** (Feb 2000) — `_Service._Proto.Name TTL Class SRV Priority Weight Port
  Target`; underscore prevents collisions with natural DNS labels.
  <https://www.rfc-editor.org/rfc/rfc2782.txt> Gives us, free: **port + target + priority +
  weight in one record**, so "where is foo and which of the N foos should I prefer" is one
  lookup, not two.
* **RFC 6763 DNS-SD** (Feb 2013) — three record types, three questions: **PTR** on
  `_foo._tcp.<domain>` = "list the instances" (the doc's own analogy: the PTR lookup is
  "akin to performing a listing of that directory"), **SRV** = host+port, **TXT** = key/value
  metadata (§6; one TXT string is "0-255 bytes", the whole record is limited to 255 bytes so
  long keys cost you). Enumerating *service types* is a PTR on `_services._dns-sd._udp.<Domain>`.
  Registration into unicast DNS is **DNS Update, RFC 2136 with RFC 3007 keys** — i.e. DNS-SD
  already specifies a *registration* path, not just a browse path.
  <https://www.rfc-editor.org/rfc/rfc6763.txt>
* **RFC 6762 mDNS** — the multicast transport for the zero-configuration case. **Not usable
  here** (see §4); worth reading only for the "unique name + probe/defend" collision rules.
* **xDS** — see the Envoy row. The transferable half is the *liveness* vocabulary: SotW
  (whole resource set each time, last value wins) vs incremental (added/modified/removed),
  plus a per-resource TTL so a client that loses its control plane degrades to "stale after
  N seconds" instead of "wrong forever" (the doc's own words for the alternative: "the last
  known configuration received by Envoy will persist").
* **HashiCorp Consul** — <https://developer.hashicorp.com/consul> — **not CNCF**. It is the
  closest single product to what the user asked for: a catalogue (`PUT /v1/catalog/register`
  <https://developer.hashicorp.com/consul/api-docs/catalog>, TTL health checks, sessions) with
  **two read surfaces**: HTTP and a DNS interface under `*.service.consul` serving SRV
  <https://developer.hashicorp.com/consul/docs/services/discovery/dns-static-lookups>.
  Copy the *two-surface* shape. Do not copy the code: **BUSL-1.1**, "Licensor: International
  Business Machines Corporation (IBM), Licensed Work: Consul Version 1.17.0 or later"
  (<https://github.com/hashicorp/consul/blob/main/LICENSE>) — not open source in the OSI sense,
  so it cannot be vendored into cang whatever its technical fit.
* **Serf / memberlist** — <https://github.com/hashicorp/serf>, **MPL-2.0**, not CNCF. SWIM
  gossip: the canonical "no registry, nodes find each other" design, and the canonical
  demonstration of why it needs a shared datagram segment.

## 3. Verdict for one host, N ephemeral guests, no cluster, no k8s, no shared L2

| candidate | verdict | one line |
|---|---|---|
| etcd **lease semantics** | **reuse the model** | TTL + keepalive + delete-on-expiry is exactly a guest's lifetime; implement it in a file/JSON store, do not run etcd (a Raft cluster for one host is 100x the moving parts). |
| DNS-SD **SRV/TXT/PTR shape** | **reuse the vocabulary** | gives a name, a port and free metadata with a 20-year-old, client-free interface; the transport need not be multicast DNS. |
| CoreDNS itself (run a DNS server in the guest) | **adapt** | only worth it if we want `getaddrinfo` to just work; a PTR/SRV stub zone served from the host registry is a lot of machinery for one name — `/etc/hosts` (which cang already writes) plus one registry name covers v1. |
| **xDS file-delivery + resource TTL** | **adapt the TTL, decline the file** | "the control plane may be a file at a well-known path" is the most useful sentence in the xDS doc for a single-host runtime, and a per-resource TTL was adopted; the file itself was **ruled out of scope** (bob, 2026-12-01) because a file outlives the daemon and turns a missing catalogue into a confident stale answer. |
| xDS push (SotW/incremental stream, ADS) | **reference-only, optional flag** | a bidirectional stream per guest buys sub-second convergence we do not need; polling a JSON endpoint with an `If-None-Match`/generation counter is one order of magnitude less code. |
| EndpointSlice record shape | **adapt the record** | service id + per-endpoint addr/port + ready/not-ready + generation is the right row for "which guest has which service"; drop `topology`/`hints`/`zone`. |
| MCS-API ServiceExport/ServiceImport | **reference-only** | the "export is an explicit consent step" idea is good and free to copy; the CRD machinery is not. |
| Karmada | **reject** | propagation across clusters presumes an API server on each side; our "members" are processes on one host we can just write a row for. |
| Kubernetes EndpointSlice/Service controllers | **reject** | needs kube-apiserver + controllers + watch fan-out; adopting the schema without the controller is a schema with no writer. |
| Submariner / Skupper | **reject as components, reference the split** | both exist to make *routing* cross a boundary that does not exist here (one host, guests already reach `169.254.1.2`); we need the discovery plane only, and the "data plane vs discovery plane" split is the lesson. |
| KubeEdge | **reference-only** | CloudHub's "watch, cache, push over one websocket per node" is the shape if we ever need host->guest push; today it is a websocket we would have to write inside the guest. |
| NATS | **reject** (reference the naming) | a broker is a second daemon with its own persistence/first-boot story; subject naming + request/reply is a good model for the *guidance* channel (ask, don't fetch). |
| Linkerd / Istio / SPIRE | **reference-only** | policy-scoped discovery is real but there is only one tenant on one host; note it when the registry grows an ACL. |
| Open Service Mesh | **reject (archived)** | dead; its shape (mesh bolted to a platform's injection) is the failure mode to avoid — our registry must not depend on cang, or on k8s. |
| Serf / memberlist / mDNS / avahi | **reject** | gossip and multicast need a shared datagram segment; cang guests have private netns and a user-mode NAT each. |
| Consul | **reject (licence)** | BUSL-1.1 since 1.17, IBM-held; technical fit is close but unvendorable. |

## 4. Copy these three patterns

1. **TTL lease keyed by guest id, renewed by the agent we already run.** One row per
   (guest-id, service-name, port, proto) with `expires_at`; the guest agent renews while the
   service is alive; the host reaper deletes on expiry and *the deletion is the deregistration
   event*. Borrow etcd's three-way separation (grant / keepalive / delete-on-expiry) and
   `cang ps`'s per-task record as the identity source (`guest id` must be a thing the host
   already knows, not something the guest asserts).
2. **DNS-SD naming as the interface, one stub zone, SRV-shaped answers.** `_foo._tcp.svc.cang.internal`
   for browse, the SRV triple for locate, TXT for the metadata the app needs (version, path,
   health URL) — and *serve it over the channel that already works*: plain JSON over
   `host.containers.internal:PORT`, plus the same data materialised into the guest's
   `/etc/hosts` (cang writes that file at boot; `crates/cang-guest-init/.../runtime/cang.rs:770`)
   when the client cannot be told a port. Keep the record format DNS-SD-compatible so a real
   CoreDNS/DNS server can front it later without changing names.
3. **Guidance as a fetched, versioned document, with a file fallback.** The registry publishes
   `/v1/register` (contract) and `/v1/discover` (catalogue), each with an explicit schema
   version, and the agent fetches the register contract at boot and caches it — xDS's
   filesystem-delivery variant is the precedent that a *file at a well-known path* is an
   acceptable control plane, so a daemon restart never strands a guest. Optionally add an
   xDS-style `generation` + resource TTL so "the agent is holding a stale catalogue" is a
   self-detecting condition rather than a mystery.

## 5. Two traps, both fatal if ignored

1. **Gossip and multicast do not cross the VM boundary — and neither does an unsolicited
   packet.** Each guest is its own network namespace behind its own user-mode NAT
   (`docs/networking.md`), so there is no segment on which two guests can see each other, no
   broadcast/multicast reachability, and no host->guest inbound path at all (`-p/--publish`
   maps guest->host). Anything peer-to-peer, mDNS-ish, or "the registry pushes to the guest"
   is a design error before it is an implementation problem; the guest must **ask**
   (`host.containers.internal:PORT`) or be **handed** state at boot.
2. **A k8s-shaped API needs a control plane we do not have.** ServiceImport/EndpointSlice/
   Karmada all read as "just a resource", but each presupposes an API server, a controller
   manager, RBAC and a watch fan-out. Copy the *record* and the *lifecycle*, never the object
   graph; a single host wants one append-only lease table and one GC pass.

## 6. Unverified, and what would settle it

* **Skupper's foundation status**: absent from `landscape.yml`, and skupper.io/community
  names no foundation. Treated as not-CNCF; whether it was ever proposed is unverified.
* **external-dns**: it is a `kubernetes-sigs` repo (`github.com/kubernetes-sigs/external-dns`),
  i.e. Kubernetes-org, not an independent CNCF project, and has no landscape entry — so
  "CNCF incubating" (a claim one meets in blog posts) is **unverified/likely wrong**. Its
  mechanism (watch platform objects, reconcile a DNS provider's records) is the same
  "catalogue -> DNS" reconcile loop we would write, and is reference-only.
* **Whether a 127.0.0.1-only host listener is reachable from a guest** at
  `host.containers.internal`: the documented smoke test binds `0.0.0.0`
  (`docs/networking.md`). Needs one live probe before the registry's default bind is chosen.
* **pasta's multicast/broadcast behaviour** is not measured here; the design above does not
  depend on it either way.
* **Karmada's own docs lag its maturity** (`karmada.io/docs` says "incubation project" while
  the landscape records `graduated: 2026-09-03`) — a reminder to trust the dated field.
