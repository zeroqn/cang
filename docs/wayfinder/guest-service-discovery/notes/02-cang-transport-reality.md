---
label: wayfinder:note
ticket: 02-transport-reality
---

# cang transport reality: can a guest reach a host service, and what already carries bytes

Read-only audit of this worktree (`bcaecc2c`); no VM booted. Each claim is a citation, or labelled **inference**
from the pinned `passt`/`pasta` manual (`2026_07_16.090d739`, the store path the devshell resolves). The tree
states only the *negative* half of the reachability contract.

## A. The crux: guest → host service

**The argv cang builds.** pasta (`--tsi`, and the helper's target namespace): `--foreground --config-net
--no-map-gw --map-guest-addr 169.254.1.2 --dns-forward 169.254.1.1 -t <forwards|none> -u none -T none -U none
--quiet --netns /proc/<holder-pid>/ns/net` (`runtime/vm/network/plan.rs:36-72`). passt (default mode):
`--foreground --fd <fd> --map-guest-addr 169.254.1.2 --dns-forward 169.254.1.1 <publish> --quiet` — **no
`--no-map-gw`** (`plan.rs:74-92`, publish args `:94-124`). Constants: `HOST_GATEWAY_ADDR = "169.254.1.2"`
(`network/addresses.rs:3`), DNS forwarder `169.254.1.1` (`plan.rs:13`). Socketpair + `krun_add_net_unixstream`:
`docs/networking.md:63-67`.

**What those options mean** (pinned `passt(1)`): `--map-host-loopback addr` — "Translate *addr* to refer to the
host … packets appear on the host with both source and destination of 127.0.0.1"; default is the guest's default
gateway address, "unless `--no-map-gw` is given, in which case no address is mapped" (man 370-394). *That* is
the host-loopback proxy, and cang never names it. `--map-guest-addr addr` — "Translate *addr* in the guest to be
equal to the guest's assigned address on the host … the address assigned with `-a`, or by default the host's
global address … allows the guest to access services available on the host's global address, even though its own
address shadows that of the host" (man 407-416). `--dns-forward` maps **only** UDP/TCP 53/853 to the host
nameserver (man 276-282); the guest's `/etc/resolv.conf` is `nameserver 169.254.1.1`
(`cang-guest-init/src/guest_init/components/net/dns.rs:4`, `…/fs.rs:154-182`).

So **169.254.1.2 is not a generic proxy to host loopback**: a hosts-file convenience
(`runtime/vm/prepared_root/etc.rs:11-12,153`; `cang-guest-init/…/runtime/cang.rs:762-772`) plus one
`--map-guest-addr` translation to the host's *assigned/global* address.

1. **host 127.0.0.1:PORT — not at 169.254.1.2.** `--tsi`/pasta closes the loopback path by construction
   (`--no-map-gw`, `plan.rs:40`; "packets with loopback addresses are simply dropped", man 386-394, 983-985). In
   default passt the gateway mapping default is *on* (`plan.rs:74-92` omits `--no-map-gw`) and passt's default
   gateway is the host's own default-route gateway (`passt --help`: `-g … default: gateway from interface with
   default route`), so guest→*the host's LAN gateway*:PORT lands on host 127.0.0.1:PORT (man 370-380) —
   **inference**, man semantics, untested here, needs a host default route.
2. **host 0.0.0.0:PORT — yes, at 169.254.1.2:PORT** (`--map-guest-addr` targets the host's assigned address);
   the only path the tree documents, and its smoke test binds `0.0.0.0` on purpose (`docs/networking.md:80-87`).
3. **"the pasta/passt-facing address"** — passt gives the guest the host's default-route addresses (`-a`
   default, above), so 169.254.1.2 and the host's global address are one destination: global-address listeners
   are reachable, loopback-only ones are not (case 1).

The in-tree statement of the contract is negative, in the Pulse design: "`tcp:127.0.0.1:PORT` points at the
guest loopback interface rather than a host service bound to host loopback", and Passt's host-loopback mapping
"is not suitable because it would expose the host loopback address broadly"
(`docs/design/2026-07-30-cang-private-pulse-loopback-bridge-design.md:9-11`); non-goals "Passt
`--map-host-loopback` support" / "General host-loopback access from the guest" (`:25-26`).

**Not settled in-tree:** `docs/networking.md:75-87` is a recipe with no recorded result, and the only tests are
argv-shape assertions (`runtime/vm/network/mod.rs:331-346,401-406`). Smallest experiment (one host, default
mode):

```bash
# host shell 1
python3 -m http.server 18080 --bind 127.0.0.1 &
python3 -m http.server 18081 --bind 0.0.0.0 &
GW=$(ip route show default | awk '{print $3; exit}'); echo "gw=$GW"
# host shell 2
cang -- bash -lc 'cat /etc/resolv.conf; ip -4 addr show; ip route; getent hosts host.containers.internal
  for u in http://host.containers.internal:18080 http://host.containers.internal:18081 \
           http://'"$GW"':18080; do
    curl -fsS -m 2 -o /dev/null "$u" && echo "OK $u" || echo "NO $u"; done'

```

`18081 OK / 18080 NO` ⇒ case 2 holds, case 1 does not; `18080 OK` only at the gateway URL ⇒ the map-gw path is
real; `18080 NO` everywhere ⇒ a host-loopback bridge is required. Repeat once with `--tsi`.

## B. Host → guest: what `--publish` can and cannot express

- clap: `-p/--publish SPEC`, repeatable; the parser only trims and rejects empty (`cli/mod.rs:373-382`,
  `:1443-1449`) — grammar is backend-specific.
- **passt (default)**: payload verbatim to `-t`/`-u` (`plan.rs:94-124`, `runtime/publish.rs:80-120`), so ranges
  (`10000-10010:80-90`), a host bind address/interface (`127.0.0.1/8080:80`, `%eth0`), exclusions
  (`~3000-3010`), comma lists and `all` pass through, validated by passt at proxy start (tests
  `publish.rs:222-236`); unprefixed ⇒ TCP (`:114-117`), a non-tcp/udp alphabetic selector is refused
  (`:107-111,132-137`). Caveat: `publish.rs:233` keeps a `ports/addr` payload the pinned grammar spells
  `addr/ports` (man 454), so that shape is refused at proxy start-up, not by the CLI.
- **random host ports**: no documented form in passt's `-t`/`-u` grammar (man 442-497: only `first[-last][:to]`,
  `~`, `all`, `auto`); `--tsi` rejects 0 (`publish.rs:122-130`).
- **`--tsi`**: only `HOST_PORT:GUEST_PORT` TCP, one `:`; rejects protocol selectors, bind addresses, ranges,
  `all`/`none`, 0, duplicate ports (`publish.rs:36-64`, tests `:166-196`). Two hops: pasta `-t host:host` in the
  helper's host-facing namespace plus `krun_vsock_device_add_port_forward("guest:host")` (`publish.rs:24-34`;
  `runtime/vm/libkrun/launcher.rs:1025-1033`; `docs/networking.md:26-37`).
- **Fixed before launch: yes** — baked into the pasta argv (`plan.rs:46-54`), the passt argv, and the vsock
  forward list added before `start` (`launcher.rs:1025-1033`), bound in the helper's host-facing namespace
  (`docs/networking.md:66-68`). No runtime publish API, no task-control verb for ports.

## C. Identity and lifecycle hooks

- **The guest knows only its hostname**, `cang-<workspace-slug>` (`runtime/launch/plan.rs:514-516` →
  `cang-guest-init/…/runtime/cang.rs:762-765`; host-written copy `prepared_root/etc.rs:11-12,153-164`). Not
  unique per session: the slug is per directory and the MAC is passt's constant default (`-M` is not passed;
  `passt --help`: 9a:55:9a:55:9a:55).
- **The unique id is host-side only**: `<workspace-slug>-<pid>-<nanos>`
  (`runtime/session/rootfs/task/mod.rs:451-458`), directory `<state-root>/tasks/<task-id>`
  (`runtime/session/task_control/mod.rs:681`), holding `launch.conf` (`runtime/session/supervisor/mod.rs:136`).
  No `CANG_*` var carries it — the whole set is `runtime/launch/config/model.rs:55-75`.
- **Status files**: `/run/cang/{nix-prep,swap,fd-pressure,scx}.status`
  (`cang-guest-init/…/components/env.rs:9-12`, `…/components/scx.rs:29`) — guest-local `key=value`; the host
  reads them only via exec/attach.
- **Where a "registry address" can be injected** — two doors, and an arbitrary new `CANG_*` var takes neither:
  (1) image `Env` → guest, only keys in **`IMAGE_CANG_ENV_ALLOWLIST`**
  (`runtime/launch/config/model.rs:83-112`), applied at `runtime/launch/config/guest_env.rs:8-32`
  (`is_allowed_image_env` `:30-32`) — a var the image sets but the list omits is dropped; (2) cang-authored
  guest env — a `const …_ENV` beside `model.rs:55-75` plus one `insert_env` (the `CANG_USE_PASST` pattern,
  `launch/config/components/network.rs:10`) or an `extra_env` entry (`launch/config/mod.rs:150-152`), which cang
  fills only from its own disk/workspace/nix features (`runtime/session/mod.rs:696-729`). A per-launch computed
  address therefore belongs in (2): the allowlist carries *image* env only.
- **The user's shell env is never forwarded**: no `--env` flag and no host-env passthrough in the launch path
  (the only `std::env::var` there is a feature toggle, `launch/config/mod.rs:69`), so `CANG_REGISTRY_ADDR=… cang
  -- …` does not reach the guest.

## D. How guest content is injected

- One virtio-fs export of a **host-composed root**: `fs_device_new(CANG_FS_ROOT_TAG = "/dev/root",
  &config.task_rootfs)` (`launcher.rs:477-484`; `crates/cang-libkrun/src/lib.rs:25`) — everything at the guest's
  `/` is a host path.
- Each `BindMount` is `MS_BIND`-ed into `<task-state-dir>/<prepared-root>/<target>` before VM entry
  (`runtime/vm/prepared_root/mod.rs:114-138` plan, `:160-179` create+bind+ro-remount); the guest's init binds
  the same list into its composed root (`cang-rootfs/src/plan.rs:45-58`; `launcher.rs:1204-1213`).
- Default grafts: `/workspace` (`launch/components/mounts/mod.rs:32`), `~/.pi` (`mounts/pi.rs:19`,
  `model.rs:39-40`), `.cargo`, `.zvec-grep`, cortexkit, dirge (`mounts/mod.rs:30-46`); user grafts via `-v
  SOURCE:TARGET[:ro|:rw]` for **files and directories** (`cli/mod.rs:385-393`; `launch/plan.rs:433-481`,
  `BindMount::file` `:479`). So a doc/skill reaches a guest by (i) shipping it in the image or (ii) `-v
  guide.md:/path:ro` — no cang change for the single-file case; a new *default* graft is one entry in
  `mounts/mod.rs:30-46` (a target outside `KNOWN_TARGETS` still works — that list is appended to, not a
  whitelist, `cang-rootfs/src/plan.rs:45-58`).
- **Fetching at boot** happens nowhere today (guest-init's components are local: `relay.rs`, `pulse.rs`, nix,
  scx), but the guest ships `curl` (`nix/image/layers.nix:485`), so an HTTP fetch is a client-side question —
  one that depends on A.
- Exception: a `--workspace-disk` launch drops the host `/workspace` graft, and the host's view becomes the
  guest's tree over FUSE-on-vsock (`docs/usage.md:206-211`; `cang-guest-init/…/components/relay.rs:1-16`) — host
  writes there do reach the guest, for the life of the launch only.

## E. Existing channels a registry could ride (no new networking)

| channel | direction / listener | "register service foo"? |
|---|---|---|
| exec protocol v3 `Start{argv}` | guest listens (`launcher.rs:956-967`), host connects and runs argv | yes, as plain `cang exec` — a process launcher, not a message bus; needs the task to carry the exec service (`session/mod.rs:808`) |
| managed attach v1 `Hello/Attach/Data` | guest listens (`launcher.rs:969-981`), host connects | no — a PTY: frames are tty bytes/resize (`cang-attach-protocol/src/lib.rs:26-39`) |
| workspace relay | guest listens (`launcher.rs:986-1000`), host pump mounts FUSE | content only (files), both ways while mounted; no request/response |
| pulse bridge | guest connects out; host dials one fixed 127.0.0.1:PORT (`launcher.rs:922-937`; design `:51-75`) | yes as a *pattern*: the only guest→host-loopback transport, one port per task, unframed relay |
| `-p/--publish` | host listens in the helper ns, forwards in | the opposite direction, and fixed at launch (B) |
| `/run/cang/*.status` | guest-local | no; host sees them only via exec/attach |

## F. Verdict

A **sidecar in each guest is not needed** for registration/discovery if the registry is a host-side HTTP service
bound to `0.0.0.0`, addressed from guests as `http://host.containers.internal:<port>`
(`prepared_root/etc.rs:153`) — the shape `docs/networking.md:80-87` already smoke-tests, with DNS routed through
the host at 169.254.1.1 (`plan.rs:43-44`; guest-init `…/fs.rs:154-182`). One host registry plus an outbound HTTP
registration from each guest suffices; nothing in the guest must listen.

A bridge (Pulse pattern, design `:23-26,175-177`) or cang work **is** needed if (a) the registry must bind
127.0.0.1 only — 169.254.1.2 does not reach loopback and pasta drops loopback outright; or (b) a specific guest
must be *reachable* — publishing is launch-fixed (B), so a port chosen after boot can never be published.
**Speculation (labelled):** which route is cheaper depends on whether discovery means outbound registration
(free, HTTP today) or inbound addressing of one guest (publish-only, launch-fixed).

**Falsifying assumption (single):** that a host process bound to `0.0.0.0:PORT` is reachable from a default-mode
cang guest at `169.254.1.2:PORT`. If A's 18081 arm says NO, no HTTP path exists without a cang-side bridge, and
a per-guest sidecar or the Pulse-style vsock relay becomes mandatory.
