---
label: wayfinder:map
title: Service discovery across the cang guest boundary
---

## Destination

cang owns the discovery half of the guest boundary: a host-side service registry
that a service launched **outside** any guest (`foo`) registers into, naming which
guest may see it by that guest's `cang-<slug>` label; an app **inside** a guest
(`bar`) discovers `foo` over plain HTTP/JSON with DNS-SD-shaped names, and the
registry serves a versioned guide that the in-guest agent fetches once and caches.
No sidecar runs inside the guest.

Reached when all five hold, on live guests:

- **Reachability**: a default-mode launch with **no `-p`** resolves `foo` through
  the registry and completes a real request against it, with the raw guest log
  path recorded.
- **Scoping**: `foo` registered for one label is advertised to a guest carrying
  that label and not to a differently-labelled guest - or the map records, with
  evidence, that scoping is advisory and why that is the honest answer.
- **Lease**: `foo` is killed without deregistering and the catalogue drops it
  within the stated TTL, on an arm that observes the expiry rather than assuming
  it.
- **Guide**: the guide is fetched in the guest, cached, and a second fetch is a
  cache hit; the register contract and the shipped API cannot disagree.
- **Surface**: the cang entry point that starts and inspects the registry is
  documented in `README.md` and a `docs/` topic, and `cargo fmt --check`,
  `clippy --all-targets --all-features -D warnings`, `cargo deny check`,
  `cargo test` and the repository-invariant tests pass.

"Reached" means live guests and a green gate, never a design document alone.

## Notes

- **Destination decisions (bob, 2026-12-01):**
  - **cang owns it.** This is a cang feature, not a userspace demo: the registry
    is started and inspected through cang, and its wiring lands in the Rust tree
    with the usual one-pass discipline (CLI, config, guest env, docs, tests).
  - **HTTP/JSON now, DNS-SD names always.** One endpoint pair (`/v1/register`,
    `/v1/discover`) serving records shaped like PTR/SRV/TXT
    (`_foo._tcp.svc.cang.internal`, port, target, metadata). A real DNS front can
    be added later without renaming anything; the transport today is HTTP because
    the guest's DNS is the host's resolvers and we do not own them.
  - **Identity is the hostname label.** `foo` names a guest by the
    `cang-<slug>` hostname cang already writes; no new `CANG_*` id is minted.
    Two guests from one directory are therefore indistinguishable - accepted.
  - **The guide is served, not shipped.** `GET /v1/guide` returns the versioned
    contract; the guest fetches and caches it, so the doc cannot drift from the
    API it documents.
- **Standing facts that shape every ticket:**
  - **No sidecar.** The guest needs no daemon: it asks, over an outbound HTTP
    request, which needs nothing new from the network layer.
  - **`--tsi` has no outbound IP path** (measured after the boot fix `bf48f8b5`):
    `connect()` fails `ENODEV` for every host address, `lo` is not configured, and
    only `-p` two-hop mappings work - so the registry needs the default mode
    ([03](tickets/03-reachability-contract.md), [notes/03-tsi-fix.md](notes/03-tsi-fix.md)).
  - **Rebuild the reachability contract before trusting it.** The guest reaches
    host services at `169.254.1.2` (the host's assigned address), *not* at host
    loopback, and the tree records only the negative half of that contract
    ([02](tickets/02-transport-reality.md)). Every design ticket below assumes
    [03](tickets/03-reachability-contract.md)'s live answer; if it fails, the
    shape changes (per-guest bridge or sidecar) and they must be rewritten rather
    than resolved.
  - **Label scoping is policy, not addressing.** All guests on one host see the
    same host address, so a catalogue entry can be *withheld* from a guest but
    `foo` cannot be made unreachable by addressing. What "foo selects which
    guest" can mean is bounded by [07](tickets/07-label-scoping-and-enforcement.md)
    and must be documented as what it is.
  - **Nothing in the guest may listen.** `-p/--publish` is launch-fixed and maps
    host->guest; no runtime publish exists, so a port chosen after boot can never
    be published. The design direction is guest-initiated, always.
- **Tracker: local markdown**, this directory. Land through `main`.
- **One ticket per session**, except research tickets, which may run in parallel.
  A session claims a ticket by filling `claimed_by` before any work.
- **Skills every session should consult**: `cang-live-guest-evidence-harness`
  (boot, delegate an arm, fresh-log check, kill strays),
  `evidence-capture-reliability` (arm discipline, counters vs causes),
  `cang-feature-question-source-verdicts` (source verdicts without launching),
  `cang-cli-flag-surface-migration` (a new CLI surface and its five wiring
  layers), `cang-wayfinder-corpus-work` (this corpus).
- **Starting facts (verified 2026-12-01, `bcaecc2c`, this worktree):**
  - **The address contract is measured, not inferred**
    ([03](tickets/03-reachability-contract.md), two boots 2026-12-01). A host
    listener on `0.0.0.0:PORT` answers from a default-mode guest at
    `169.254.1.2:PORT` and `host.containers.internal:PORT`. A `127.0.0.1`-only
    listener does **not** answer at `169.254.1.2`, but **does** answer at the
    host's default-route gateway address: passt's `--map-host-loopback` default,
    live because default mode omits `--no-map-gw`
    (`runtime/vm/network/plan.rs:74-92`; `network/addresses.rs:3`). `169.254.1.1`
    is a DNS forwarder and nothing else (port 18081 timed out), and the guest's
    own address *is* the host's LAN address, so the host cannot be reached from
    inside by that address at all.
  - **The guest's DNS is not ours.** `--dns-forward 169.254.1.1` forwards 53/853
    to the *host's* nameservers, and the guest's `/etc/resolv.conf` is normalized
    to that address (`plan.rs:13`; `cang-guest-init/.../components/net/dns.rs:4`).
    There is no hook for a registry-served zone.
  - **`/etc/hosts` is cang-composed** and always carries
    `169.254.1.2 host.containers.internal host.docker.internal`
    (`runtime/vm/prepared_root/etc.rs:11-12,153`; guest-init
    `runtime/cang.rs:762-772`), which is the name `bar` can dial without knowing
    an IP.
  - **`-p/--publish` is launch-fixed**: baked into the pasta argv, the passt
    argv, and the vsock forward list added before `krun_start`
    (`plan.rs:46-54`, `launcher.rs:1025-1033`). TSI accepts only
    `HOST_PORT:GUEST_PORT` TCP (`runtime/publish.rs:36-64`). No runtime publish
    API exists.
  - **Guest identity is a label, not an id**: hostname `cang-<workspace-slug>`
    (`runtime/launch/plan.rs:514-516`); the unique `<slug>-<pid>-<nanos>` task id
    stays host-side (`runtime/session/rootfs/task/mod.rs:451-458`) and no
    `CANG_*` var carries it (`launch/config/model.rs:55-75`).
  - **Only allowlisted image env reaches the guest** (`IMAGE_CANG_ENV_ALLOWLIST`,
    `model.rs:83-112`, applied at `launch/config/guest_env.rs:8-32`), and there is
    no `--env` flag, so a registry address reaches `bar` through a cang-authored
    env const, an `/etc/hosts` line, or the record itself - never through the
    user's shell.
  - **`-v SOURCE:TARGET[:ro]` grafts one file or directory**
    (`cli/mod.rs:385-393`, `launch/plan.rs:433-481`), and `~/.pi` is already a
    default graft (`launch/components/mounts/pi.rs:19`), so a guide *could* be
    shipped - bob chose to serve it instead.
  - **The daemon's confinement is a new pair of artifacts.** The packaged
    seccomp `default.json` traps unknown syscalls and lists 105 of them with
    **no `accept4`** (nor `mremap`/`pipe2`/`prlimit64`/`getsockname`/`readv`/
    `writev`/`epoll_pwait`/`ppoll`), so a TCP server under it dies on its first
    accept; `render-server.json` is closer but lacks `accept4`, `listen` and
    `shutdown`. Both Landlock and seccomp filter the **calling thread only**, and
    `all`/`relax` bail on an unexpected retained fd
    ([04](tickets/04-registry-placement-and-lifecycle.md),
    [notes/04](notes/04-confinement-facts.md) §1-§4).
  - **Existing channels a registry could ride** ([02](notes/02-cang-transport-reality.md)
    §E): exec, attach and the workspace relay all have the **guest** listen; the
    Pulse bridge is the one existing guest->host-loopback transport (guest
    connects out, the host dials a fixed `127.0.0.1` port -
    `launcher.rs:922-937`), which is the precedent if the registry must not bind
    `0.0.0.0`.

## Decisions so far

<!-- the index: one line per closed ticket, enough to judge relevance, then zoom the link for the detail the ticket holds -->

- [Ship the registry: contract, confinement, surface, and the five live arms](tickets/09-ship-and-docs.md):
  **closed, shipped and run.** `cang registry serve|status|stop`, `--registry
  auto|on|off|<url>`, the amended wire contract, `apply_registry_rules()` (Landlock
  `All` + one `NetPort`) with its own `assets/seccomp/registry.json`, the served
  guide plus `docs/service-discovery.md` pinned to it by a repository test, and
  `README`. All five arms: a default launch with **no `-p`** discovered and called
  `foo`; a second label stayed invisible; a SIGKILLed `foo` **disappeared at
  t+25s** as observed from inside the guest; the guide served `200`/3375 bytes and
  answered `304` when asked again; fmt, clippy `-D warnings`, `cargo deny`, 854
  `cang` tests, 70 repository tests and `nix build .#cang` all pass. Running it
  caught one real defect no unit test could: the daemon applied Landlock **before**
  reading its seccomp policy and died `EACCES` on `/nix/store`, fixed by splitting
  compile from apply. Detail: [notes/09](notes/09-implementation.md).
- [A throwaway reference registry, and the guide derived from it](tickets/08-agent-guide.md):
  **closed, nine arms green - five inside a live guest.** A ~200-line reference
  registry + stub `foo` + guest-side `bar` ran the whole contract: discover at
  06's gateway address (`200`, ETag), calling the discovered endpoint, `401`
  unauthenticated, `304` on `If-None-Match`, and a `SIGKILL`ed `foo` **gone at
  t+30s** on lease expiry - so 03's gateway path holds for the bind default 06
  actually chose. Its real output is **nine schema findings**, now written back as
  an amendment on [05](tickets/05-record-and-lease-semantics.md); the blocking one:
  **`addr` becomes optional**, omitted/`"auto"` meaning the registry substitutes
  the guest-dialable address, because a loopback-bound service cannot know the
  host's gateway. The guide lives in three places with one authority: served at
  `GET /v1/guide`, mirrored in `docs/service-discovery.md` and pinned to it by a
  repository test, and pointed at by a short `~/.pi` skill. Detail:
  [notes/08-prototype.md](notes/08-prototype.md),
  [notes/08-guide-draft.md](notes/08-guide-draft.md), stub in `notes/08-stub/`.
- [What "foo selects which guest" can actually enforce](tickets/07-label-scoping-and-enforcement.md):
  **closed, the label becomes a boundary for the cost of one more env var.** The
  daemon keeps one HMAC secret in `/tmp/cang-<uid>/registry/`; cang reads it at
  launch and mints `base64(label).hmac_sha256(secret,label)` locally, handed over
  as `CANG_REGISTRY_TOKEN` beside `CANG_REGISTRY_ADDR` - **no round-trip, no daemon
  token table, and a daemon restart does not 401 every live guest**. The token
  gates `discover` only: `register` stays loopback-local and unauthenticated,
  while the `bind = "0.0.0.0"` opt-in requires a separate shared secret from
  `cang.toml`. A missing, unknown or rotated-out token is `401`
  (`{"error":{"code":"unauthenticated"}}`), never a silent downgrade; advisory
  behaviour exists only as an explicit `[registry] auth = "none"`. Honest limit
  kept on the record: two guests from one directory still share a label, so the
  token distinguishes valid sessions, not guests from each other.
- [How bar learns the registry's address, and how the registry stays safely bound](tickets/06-registry-address-in-guest.md):
  **closed, loopback by default, and the address always comes from the
  environment.** The daemon binds **`127.0.0.1`** - off every interface, so no LAN
  peer can read the catalogue or write a registration - and cang reads the host's
  default-route gateway at launch (`/proc/net/route`) to set
  `CANG_REGISTRY_ADDR=http://<gateway>:47311`, a cang-authored const + one
  `insert_env` that neither the image allowlist nor the user's shell can touch.
  Because the loopback default always deviates from the compiled
  `host.containers.internal:47311`, the var is set on every launch that has a
  registry and the constant survives only as the `bind = "0.0.0.0"` opt-in's
  fallback (that opt-in inherits 07's token). Absent var = **no registry, said
  loudly** (`no registry configured; start one with cang registry serve`), never a
  silent fallback. Accepted costs: a host with no default route has no
  guest-reachable address, and a mid-session route change strands a stale address.
- [The record, the lease and what a guest sees when the registry is down](tickets/05-record-and-lease-semantics.md):
  **closed, nine decisions and a published schema.** A DNS-SD-shaped record
  (`_foo._tcp.svc.cang.internal`, `txt`, `priority`/`weight`) where **`addr` is
  authoritative and always present** because 03 measured no `getent` in a guest's
  non-login shell; the table is a **set upserted idempotently** on
  `(name, guest, addr, port)`, so a restart is just a re-register; lease **30s TTL
  / 10s keepalive where renewal *is* a re-`PUT`** (no separate renew route) plus a
  5s reaper; `DELETE` for a clean exit with expiry as the backstop; `/v1/` +
  monotonic `generation` + `ETag`/`304` as the freshness and drift detector; a
  down registry is **refused plainly**: no cache, no snapshot file - ruled out of
  scope; the label is a `guest` query parameter, optional on
  discover (absent = unfiltered) and required on register with `"*"` reserved and
  documented as **advisory**; **no health probing** - the lease is the health
  signal, which keeps the daemon to its one `NetPort` bind; and one error body
  shape with a catalogue miss returning `200` + an empty list, not `404`.
- [Where the registry lives and who starts it](tickets/04-registry-placement-and-lifecycle.md):
  **closed, a cang-owned daemon with a flag that may start it.** `cang registry
  serve|status|stop` plus a `[registry]` table (bind, port 47311, ttl), one
  registry **per state root**, host-only (nothing ships into the image, nothing
  changes in the guest). Detached into its own session, no idle timeout, ended by
  `stop` or reboot; a second start **adopts** the running one through a
  `/tmp/cang-<uid>/registry/` status file (pid + `proc_start_time_ticks` +
  `boot_id`), a dead-pid file is reclaimed with one log line, `stop` is
  unconditional and logs the live count. Leases are **memory only** - a restart is
  a clean slate. Launch surface `--registry auto|on|off|<url>`: `auto` (default)
  starts the daemon best-effort and carries on without one if that fails, `on`
  starts it and verifies it answers before the guest boots, `off` withholds the
  address, a bare URL only overrides it - the flag never reconfigures the daemon.
  Confinement is **two new artifacts, not reuse**: `apply_registry_rules()`
  modelled on the render server's, at `LandlockMode::All` with exactly one
  `NetPort` rule for the configured port, plus a new
  `assets/seccomp/registry.json` - because the VM-worker policy has no `accept4`
  (nor `mremap`/`pipe2`/`prlimit64`/`getsockname`/`readv`/`writev`/`epoll_pwait`/
  `ppoll`) and traps unknown syscalls, so its first `accept` would be `SIGSYS`.
  Detail: [notes/04](notes/04-confinement-facts.md).
- [Prove the reachability contract on a live guest](tickets/03-reachability-contract.md):
  **closed, the assumption holds on two boots.** A `0.0.0.0` host listener is
  reachable from a default-mode guest at `169.254.1.2:PORT` and
  `host.containers.internal:PORT` (`rc=0`, body naming the bind); a
  `127.0.0.1`-only listener is refused at `169.254.1.2` (`rc=7`) yet **reachable
  at the host's default-route gateway** (`10.16.1.17:PORT`, `rc=0`), which
  confirms passt's `--map-host-loopback` default is live in default mode. The
  guest's own address is the host's LAN address (`/proc/net/fib_trie`), so the
  host is unreachable from inside by that address; `169.254.1.1` is DNS-only
  (`rc=28` on port 18081). Consequence for the map: the host-registry design
  stands with no sidecar and no cang network change, and
  [06](tickets/06-registry-address-in-guest.md) must choose between a stable
  `169.254.1.2` address and a network-dependent gateway address. **`--tsi` could
  not be measured: it does not boot at HEAD** (`failed to open loopback
  configuration socket: No such device`), recorded as a separate defect. Detail:
  [notes/03](notes/03-reachability-contract.md).

- [What CNCF already solved here, and what not to adopt](tickets/01-cncf-prior-art.md):
  **copy three patterns, adopt no project.** etcd's three-way lease (grant /
  keepalive / delete-on-expiry, deletion is the deregistration event); DNS-SD's
  PTR/SRV/TXT vocabulary as the record shape (RFC 6763/2782); xDS's "the control
  plane may be a file at a well-known path" plus per-resource TTL, so a dead
  registry leaves a guest stale-not-wrong. Rejected: Karmada, EndpointSlice
  controllers, k8s ServiceImport (an API server per member, which we do not
  have); Submariner/Skupper as components (they route across a boundary that
  does not exist here - one host); NATS (a second daemon); Serf/mDNS/Avahi
  (no shared datagram segment: every guest is behind its own user-mode NAT);
  NATS-as-broker; Open Service Mesh (archived 2023-06-30); Consul (BUSL-1.1
  since 1.17, unvendorable, though its HTTP-plus-DNS two-surface shape is the
  right model). Statuses were verified against CNCF's own `landscape.yml`;
  Skupper is genuinely absent from it. Detail: [notes/01](notes/01-cncf-prior-art.md).
- [What the guest/host transport actually is today](tickets/02-transport-reality.md):
  no sidecar is needed and the read path already exists - a host listener on
  `0.0.0.0:PORT` is reachable from every guest as
  `host.containers.internal:PORT` - while the *inbound* path does not exist at
  all. `169.254.1.2` is not a generic loopback proxy (`--map-guest-addr` targets
  the host's assigned address); pasta (`--tsi`) drops loopback by construction;
  a port chosen after boot can never be published; and the guest has no unique
  id, only the `cang-<slug>` hostname. The single falsifying assumption - that
  the `0.0.0.0` listener really is reachable at `169.254.1.2` - is handed to
  [03](tickets/03-reachability-contract.md). Detail:
  [notes/02](notes/02-cang-transport-reality.md).

## Not yet specified

<!-- in-scope fog that cannot be pinned to a question yet; graduates as the frontier advances -->

- **What the registry logs**, and whether anything can be asked of it after the
  fact (a call log, a per-label census). Today the map only requires that
  registrations and expiries are observable while the arm runs.

## Out of scope

- **Guest-to-guest discovery.** Two guests cannot see each other at all; making
  that true is a bridge or a switched segment, i.e. a different destination.
- **Host-to-guest inbound calls.** `-p/--publish` is launch-fixed; a registry
  that lets `foo` dial a service *inside* a guest after boot is a dynamic-publish
  effort, not this one.
- **Replacing or extending `-p/--publish`.** The registry must not become a
  second publish mechanism.
- **k8s/CNCF control planes as components.** etcd, CoreDNS, Envoy, Karmada and
  the ServiceImport/EndpointSlice object graph are reference material only; no
  API server, no controller manager, no CRDs on a single host.
- **Consul.** BUSL-1.1 since 1.17 (IBM); unvendorable regardless of fit.
- **mDNS/avahi/gossip discovery.** No shared datagram segment across the VM
  boundary.
- **`--tsi` as a registry transport.** It cannot be evaluated: the mode does not
  boot at HEAD (`failed to open loopback configuration socket: No such device`,
  [03](tickets/03-reachability-contract.md)), and pasta passes `--no-map-gw`
  there anyway. A mode that cannot boot is a defect for another effort.
- **A catalogue snapshot file beside the daemon** (the xDS file-delivery trick),
  so a client could answer lookups with the registry down. Ruled out by bob
  (2026-12-01), not deferred: a file outlives the process, so it turns "no
  registry, said plainly" into "a confident stale answer", and it needs a second
  source of truth kept in step with the socket. A down registry stays a missing
  catalogue ([05](tickets/05-record-and-lease-semantics.md) Q6).
- **Writing a guide or skill into the user's `~/.pi`.** Declined at
  [08](tickets/08-agent-guide.md): the guide has a served home and a docs home, and
  cang does not write into the user's own grafted directory.
- **Windows or macOS hosts.** cang's runtime here is Linux/libkrun.

