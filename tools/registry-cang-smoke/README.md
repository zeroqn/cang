# registry-cang-smoke

A live, two-boot smoke for the host-side service registry (`cang registry`, ADR-less
feature docs: `docs/service-discovery.md`).

Run it before a release that touches the registry surface, and from
`scripts/cang-release.sh`, which arms it when those paths move:

```bash
tools/registry-cang-smoke/registry-smoke.sh \
  --container "$(nix build .#container --no-link --print-out-paths)"
```

## What it proves, and why those arms

The unit tests cover the router, the lease table, the token and the config. They
cannot cover the three things that failed on this feature's first live run, so each
gets an arm here:

| arm | why it exists |
|---|---|
| `host-serve-running` | the daemon starts at all - the first live run died compiling its seccomp policy *after* Landlock had closed `/nix/store`, so ordering is a live property |
| `host-serve-owns-port` | the process holding 47311 is the one this run started - a leftover daemon from another state root answers everything while this run still reads `running` |
| `host-token-accepted` | the daemon accepts a token minted from the secret file a launch would mint from. **This arm caught a real defect**: the process that *created* the secret kept the raw bytes while the file held their hex, so the daemon verified with one key and every launch minted with the other - every token 401 until a restart, and no unit test could see it |
| `guest-address-is-advertised` | the guest's `CANG_REGISTRY_ADDR` equals what `cang registry status` prints for "guests use" - the hand-over and the advertisement cannot drift |
| `guest-does-not-see-foreign` | a service registered for another label is invisible, which is the whole point of the token |
| `guest-calls-discovered-endpoint` | the guest dials `endpoints[].addr`, not the DNS-SD name - a guest's non-login shell has no `getent`, and the address is the host's default-route gateway, which only the daemon can compute |
| `guest-unauthenticated-refused` | an unauthenticated ask is `401`, never a silent downgrade to the unfiltered catalogue |
| `guest-conditional-304` | a conditional fetch against the held generation is free, without regressing to a full body |
| `guest-lease-expires` | a lease nobody renews disappears - observed on a real clock, not a fake one |
| `host-stop` / `host-port-closed` | `stop` ends the daemon and leaves nothing listening |
| `off-withholds-address` | `--registry off` hands over nothing, and no default address is guessed at |

Two boots: `boot-contract` with `--registry auto` (the daemon it starts is what the
arms talk to), and `boot-off` with `--registry off`.

A run needs about 20 GB free (a task root image plus cang's shared image store
and btrfs snapshot cache) and checks before starting; on success it reclaims
those and keeps the logs, so evidence survives without leaving 100 GB behind.

## Evidence

Everything lands in `--out-dir` (default `.smoke/registry-cang/<timestamp>`):

- `logs/cang-<label>.console` - the guest console, including the `RESULT` lines scored
- `logs/registry-serve.log`, `logs/status-*.log`, `logs/stop*.log` - the daemon's own record
- `logs/foo-*.log` - each stub service's register/keepalive log
- `logs/<label>.rc` - the VM exit code

One `PASS`/`FAIL` line per arm, and the exit code is 1 if any arm failed. A FAIL
here is cang's own side: the smoke asserts the contract `docs/service-discovery.md`
publishes.

## Prerequisites

`/dev/kvm`, `nix`, a cang binary (or `--cang`), and `python3` (the stub services are python). Each
missing prerequisite is a hard failure naming what is missing - the smoke never
skips an arm silently.
