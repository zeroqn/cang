---
label: wayfinder:grilling
title: How bar learns the registry's address, and how the registry stays safely bound
status: closed
blocked_by: ["03-reachability-contract", "05-record-and-lease-semantics"]
claimed_by: ""
---

## Question

**Already settled elsewhere, do not re-open:** the launch flag is
`--registry auto|on|off|<url>` with `auto` as the default, and the address the
launch hands over is read from the daemon's status file at
`/tmp/cang-<uid>/registry/` ([04](04-registry-placement-and-lifecycle.md)). This
ticket decides only *which channel carries that address into the guest* and
*what the daemon binds to*.

`bar` has to be handed *where* to ask. There is no `--env` flag, the user's shell
never reaches the guest, and only allowlisted image env survives
(`model.rs:83-112`), so the address must arrive through one of these - pick one,
with its wiring sites named:

1. **A cang-authored env const** beside the existing ones
   (`launch/config/model.rs:55-75`, inserted like `CANG_USE_PASST` at
   `launch/config/components/network.rs:10`) - e.g. `CANG_REGISTRY_ADDR`. Costs
   one const, one insert, and it is the pattern the tree already uses for every
   per-launch endpoint (exec, attach, relay, pulse ports). Does the value carry a
   port, or is the port fixed?
2. **An `/etc/hosts` line** - `169.254.1.2 registry.svc.cang.internal` next to
   the existing `host.containers.internal` line
   (`prepared_root/etc.rs:11-12,153`). Costs no env at all and works for every
   language and every client, but it is static: fine for a fixed port, useless
   for a dynamic one.
3. **Nothing at all** - a documented fixed default (`host.containers.internal`
   plus a constant port), so `bar` needs no handoff. Cheapest; collides with
   anything else that wants that port.
4. **The Pulse-bridge shape**, if a loopback bind is required for security: a
   per-task guest->host hop where the host dials `127.0.0.1`
   (`launcher.rs:922-937`). Most secure, most new machinery, and it makes the
   registry unreachable from anything but a launch cang knows about.
5. **A loopback-only bind reached through the host's default-route gateway** -
   measured in [03](03-reachability-contract.md): `127.0.0.1:PORT` is refused at
   `169.254.1.2` but answers at the host's gateway address (`10.16.1.17:PORT` on
   the probe host). The safest bind of all, at the cost of a URL that changes
   with the host's network, so cang must compute it per launch and hand it to the
   guest - and no constant can carry it.

Settle in the same breath:

- **Bind address versus exposure.** Binding `0.0.0.0` makes the registry (and,
  worse, `/v1/register`) reachable from the host's LAN. If [03](03-reachability-contract.md)
  says `127.0.0.1` works via the gateway mapping, prefer it; if not, decide
  whether the LAN exposure is acceptable for v1 with what compensating control
  (a token - [07](07-label-scoping-and-enforcement.md) - or loopback-only via
  option 4).
- **Port choice**: fixed, configurable in `cang.toml`, or allocated per session
  (the exec/attach ports are allocated per session and passed by env - that
  precedent exists, but it means the address cannot be a static hosts line).
- **The disabled case**: what a guest sees when the registry is not enabled -
  no env var at all, an env var pointing at nothing, or a hosts line with no
  listener - and which of those gives the clearest error to `bar`.



## Resolution

Decided with bob, 2026-12-01, on top of 03's measured contract and 04's settled
flag. Three decisions, and one consequence that changes the earlier wording.

**1. The bind default is `127.0.0.1`.** The daemon listens on loopback only, so it
is unreachable from the host's LAN and cannot leak a catalogue or accept a
registration from off-box. `[registry] bind = "0.0.0.0"` stays an explicit opt-in
for anyone who prefers 03's stable `169.254.1.2` address constant; that opt-in
inherits [07](07-label-scoping-and-enforcement.md)'s token requirement.

**2. The address reaches the guest as `CANG_REGISTRY_ADDR`,** a cang-authored env
const beside the existing ones (`launch/config/model.rs:55-75`, inserted like
`CANG_USE_PASST`, never through the image allowlist and never from the user's
shell). cang reads the host's default-route gateway at launch
(`/proc/net/route`) and sets `CANG_REGISTRY_ADDR=http://<gateway>:47311` - the
path 03 measured. With the loopback default the value therefore **always deviates
from the compiled constant**, so in practice the var is set on every launch that
has a registry; the compiled `http://host.containers.internal:47311` survives only
as the documented `bind = "0.0.0.0"` fallback. `--registry <url>` (settled in
[04](04-registry-placement-and-lifecycle.md)) is what overrides it per launch.

**3. Absent means "no registry", loudly.** A guest without `CANG_REGISTRY_ADDR`
fails fast with one line naming the fix (`no registry configured; start one with
cang registry serve`); there is **no silent fallback to a compiled default**,
because a stale address on someone else's port would be indistinguishable from a
working registry.

**Consequences carried to other tickets:**
- [08](08-agent-guide.md): the guide's snippet reads `$CANG_REGISTRY_ADDR` and
  must not contain a URL literal; the recipe's own examples use the variable.
- A host with **no default route** has no guest-reachable address: `--registry
  auto` logs it and withholds the var, `on` fails the launch, `off` is unaffected.
  `cang registry status` should print the address *as a guest will see it* (the
  gateway form) so the read-back a live test asserts is the string the guest gets.
- The address is a **host-network property read once at launch**: a mid-session
  route change (VPN up, DHCP renew) leaves a guest holding a stale address. That
  is accepted - 03 measured one network, and the failure is a refused connection
  the guide's retry text already covers - and it is the price of keeping the
  daemon off every interface.

