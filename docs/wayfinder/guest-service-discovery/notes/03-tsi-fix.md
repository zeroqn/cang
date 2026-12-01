---
label: wayfinder:note
ticket: 03-reachability-contract
---

# `--tsi` boots again, and what a TSI guest can reach: nothing but `-p`

2026-12-01, commit `bf48f8b5`. Guest binary: `nix build .#cang-musl` in the
worktree, `/nix/store/nqzcqjrsajqmzysc7nzmjbl14fc0pgi7-cang-static-…/bin/cang-guest-init`,
driven into the guest with `--guest-init` (the image's own baked copy predates
this change). Raw logs under `/home/dev/disp/probe-tsi/`.

## The defect, precisely

`cang-guest-init` configured `lo` unconditionally. In TSI mode
`socket(AF_INET, SOCK_DGRAM)` itself fails `ENODEV` - libkrun's hijack translates
`AF_INET` **streams** to `AF_VSOCK` and refuses every other family/type - so the
`?` on that step killed every `--tsi` launch before `exec`. libkrun's own init
prints `Warning: dummy interface socket failed` for the same reason, in the same
boot; that line was a symptom, not the cause.

An `AF_UNIX` socket was tried first and rejected by measurement, not by reasoning:
`SIOCSIFADDR`/`SIOCSIFFLAGS` answer `ENOTTY` on `AF_UNIX`, because only families
whose `ioctl` reaches `dev_ioctl` forward interface ioctls.

## The fix

Skip the step in TSI mode, detected exactly as libkrun's init detects it: the
`tsi_hijack` token on `/proc/cmdline` before any `--`. The default mode keeps the
old strict behaviour (fatal on failure), because there a missing `lo` silently
costs localhost TCP.

## Proofs

| arm | result |
|---|---|
| `--tsi -- bash -lc 'echo EXIT-CODE-PROOF'` | **exit 0**, prints the marker - the mode that could not boot |
| default mode, same binary | `lo` flags `0x9` (`IFF_UP \| IFF_LOOPBACK`) - unchanged behaviour |
| TSI guest `connect()` to `127.0.0.1:18080`, `10.16.3.63:18080`, `10.16.1.17:18080` (a host listener on `0.0.0.0`) | all three **`ENODEV`** |

That last row is the finding that matters beyond this ticket: a TSI guest has no
outbound IP path, so the service registry's guest side cannot work there. Both
`docs/networking.md` and `docs/service-discovery.md` now say so.

## Not claimed

- `-p` mappings were not re-measured here; the mode's documented two-hop direction
  is what remains available.
- The image's baked `cang-guest-init` was not rebuilt for these runs (the run used
  `--guest-init` with the freshly built package); `nix build .#container` is
  green, and the image consumes that package, but the embedded bytes were not
  read back.
