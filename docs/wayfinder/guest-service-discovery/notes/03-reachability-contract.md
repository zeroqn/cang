---
label: wayfinder:note
ticket: 03-reachability-contract
---

# The reachability contract, measured on live guests

2026-12-01, two default-mode boots plus two `--tsi` attempts. The ticket's
question was the map's single falsifying assumption: **is a host listener
reachable from a default-mode guest, and at which address?** Answer: yes at
`169.254.1.2` / `host.containers.internal` for a listener bound to `0.0.0.0`; no
for one bound to `127.0.0.1` *at that address*, but **yes through the host's
default-route gateway**, which is the finding that matters most for ticket 06.

## Provenance

- Tree: worktree `/home/dev/cang/cang-svc-disc` at `0fda1522`
  (branch `wayfinder/guest-service-discovery`). `git diff --stat bcaecc2c..HEAD`
  = 12 files, 932 insertions, **docs only** - the network code this probe
  exercises is byte-identical to `main`.
- Binary: `nix build .#cang` in that worktree ->
  `/nix/store/fznp99llngbfpciyf0w8vxfka8is8b07-cang-0.27.0/bin/cang`
  (`cang 0.27.0`).
- Image: `ghcr.io/zeroqn/cang:latest`, id
  `f0fb381be64185e8afe32f92d96a4b0aa403c92d414f6497acf388cc560bbf24`, digest
  `sha256:2338fbf1bed61005b7525c2d3aa05f720b30c106468f628e31c8bc444ac4c6aa`
  (the only cang image loaded; `localhost/cang:latest` does not exist, so the
  `ghcr.io` fallback is what ran).
- State root `/home/dev/disp`, btrfs graphroot `/home/dev/disp/storage`.
- Raw logs and scripts: `/home/dev/disp/probe-03/` - `default.log`,
  `replicate.log`, `tsi.log`, `tsi-p.log`, `tsi-p2.log`, `srv.log`, plus
  `srv.py`, `probe.sh`, `probe-rep.sh`, `probe-tsi.sh`.
- Host listeners: one process, three distinct binds - `127.0.0.1:18080`
  ("A-loopback"), `0.0.0.0:18081` ("B-wildcard"), `10.16.3.63:18082`
  ("C-lanip"), each answering with a body naming its own bind so a `rc=0` cannot
  be mistaken for a different arm. All three were confirmed answering from the
  host before any boot.

## The address model, read back from the guest

`/proc/net/fib_trie` in the guest (first 40 lines, `replicate.log`):

```text
+-- 10.16.0.0/22 ... /22 link UNICAST
    +-- 10.16.3.0/24 ... |-- 10.16.3.63 /32 host LOCAL
+-- 127.0.0.0/8 ... |-- 127.0.0.1 /32 host LOCAL
```

and `/proc/net/route`: default via `10.16.1.17` on `eth0`; `/etc/hosts`:
`169.254.1.2 host.containers.internal host.docker.internal`; `/etc/resolv.conf`:
`nameserver 169.254.1.1`, `nameserver 10.16.2.4`. Guest hostname
`cang-probe-03`. No `ip(8)`, no `getent(8)` in a non-login `bash`, so the name
arms below are the authoritative name check.

Three facts, all measured rather than inferred:

1. **The guest's own address IS the host's LAN address** (`10.16.3.63`) - the
   "guest's own address shadows that of the host" sentence in `passt(1)`
   (`--map-guest-addr`), now confirmed on this host. That is why the guest cannot
   reach the host *by its LAN address*: the packet never leaves the guest.
2. **`169.254.1.2` is translated to the host's assigned address**, so it reaches
   host listeners bound to `0.0.0.0` or to the LAN address, and never a
   `127.0.0.1`-only listener.
3. **The default-route gateway is remapped to host loopback.** Default mode
   builds passt *without* `--no-map-gw` (`runtime/vm/network/plan.rs:74-92`), so
   passt's default `--map-host-loopback` (the guest's default gateway) is live:
   guest -> `10.16.1.17:18080` landed on host `127.0.0.1:18080`. This confirms
   [02](02-cang-transport-reality.md) §A's labelled inference.

## The arm table

Identical in both default-mode boots (`default.log`, `replicate.log`); `rc=0`
means the host listener answered, and the body names which bind it was.

| arm | URL as the guest dialled it | rc | reading |
|---|---|---|---|
| A | `169.254.1.2:18080` (host `127.0.0.1`) | 7 | refused - mapped addr does not proxy loopback |
| B | `169.254.1.2:18081` (host `0.0.0.0`) | 0 | **the contract the map needs** |
| B2 | `host.containers.internal:18081` | 0 | the name works, no extra setup |
| B3 | `host.docker.internal:18081` | 0 | alias works too |
| C | `169.254.1.2:18082` (host LAN IP bind) | 0 | the LAN address is reachable through the mapped addr |
| C2 | `10.16.3.63:18082` (host LAN IP directly) | 7 | that address is the *guest's own* - shadowed |
| D | `10.16.1.17:18080` (gateway -> host loopback) | 0 | **a `127.0.0.1`-bound service is reachable via the gateway** |
| D2 | `10.16.1.17:18081` | 0 | gateway path also works for a wildcard bind |
| E | `169.254.1.1:18081` | 28 | timeout - `169.254.1.1` is a DNS forwarder only (53/853), not a host alias |
| F | `127.0.0.1:18081` (inside the guest) | 7 | control: nothing listens in the guest |

## Verdict

**The falsifying assumption holds.** A host listener on `0.0.0.0:PORT` is
reachable from a default-mode cang guest at `169.254.1.2:PORT` and
`host.containers.internal:PORT`, in two independent boots. So the map proceeds as
charted: one host-side registry, outbound HTTP from the guest, **no sidecar and
no cang network change**.

Two refinements handed to [06](../tickets/06-registry-address-in-guest.md):

- **A loopback-only bind is also viable, at a cost.** It is reachable, but only
  at the host's *default-route gateway* address (`10.16.1.17` here), which is
  not ours: it changes with DHCP, VPN state, or a different default route, so it
  must be computed on the host per launch and handed to the guest, and the
  registry's URL changes when the host's network does. The `0.0.0.0` bind
  reaches the same place through one stable address (`169.254.1.2`)
  independent of host networking.
- **`0.0.0.0` is a real LAN exposure**, because the host's assigned address
  (`10.16.3.63`) is on the host's own subnet: anything that can route to that
  address can read (and, on `/v1/register`, write) the registry. That is the
  security half of [07](../tickets/07-label-scoping-and-enforcement.md), and the
  reason "bind loopback + gateway address" stays on the table.

## `--tsi` does not boot at HEAD - a finding outside this ticket

Both attempts die identically (`tsi.log`, `tsi-p2.log`):

```text
[2026-12-01T04:47:10Z ERROR init_or_kernel] Warning: dummy interface socket failed
cang-guest-init: failed to open loopback configuration socket: No such device (os error 19)
cang: failed while waiting for managed cang attach readiness: ... vm-worker-exited-before-ready
     while waiting for libkrun attach socket '/tmp/cang-1000/a-....sock' ...: exited with status 0
```

Tried with no publish spec and with `--tsi -p 18090:18081`; the guest dies in
`cang-guest-init`'s loopback step, which opens `socket(AF_INET, SOCK_DGRAM)`
(`crates/cang-guest-init/src/guest_init/components/net/loopback.rs:26-36`) and
gets `ENODEV` - i.e. in TSI mode the guest has **no network device at all**
(libkrun adds none, by design; `docs/networking.md`), so the loopback
configuration path cannot even open its socket. Consequences:

- The map's `--tsi` repeat **cannot be measured at HEAD**; ticket
  [03](../tickets/03-reachability-contract.md) records it as unmeasured rather
  than assumed, and TSI is not a candidate registry transport today.
- This is a defect report for another effort (a mode that cannot boot), not this
  map's destination.
- One incidental confirmation of publish semantics: `--tsi -p 18081:18081` died
  before boot with `Failed to bind port 18081 (Address already in use) for option
  '-t 18081:18081'` - publish ports are bound in the host-facing namespace
  *before* the guest exists, exactly as
  [02](02-cang-transport-reality.md) §B says.

## Reproduce

```bash
cd /home/dev/disp/probe-03
/nix/store/b27pfnr0b9d0xqjfasrh6nr0lwpfp4zl-python3-3.14.10/bin/python3 srv.py &   # three binds, logs LISTEN-OK
CANG=/nix/store/fznp99llngbfpciyf0w8vxfka8is8b07-cang-0.27.0/bin/cang
$CANG -- bash /workspace/probe.sh        # default mode, arms A-F
$CANG -- bash /workspace/probe-rep.sh    # replicate + fib_trie read-back
$CANG --tsi -- bash /workspace/probe-tsi.sh   # does not boot (see above)
```

## Not measured

A second concurrent guest against the same registry; whether the gateway path
survives a host network change (only one network was live); UDP; IPv6 (the guest
has no global IPv6 address); and behaviour under `--publish`, since the registry
direction needs none.
