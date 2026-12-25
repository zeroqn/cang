# Relay recovery default-on A/B

Live proof that workspace relay recovery runs with no environment variable set on
the CLI and that `CANG_WORKSPACE_RELAY_RECOVER=0` opts out. Branch
`feat/relay-recovery-default-on` on `origin/main` (`cc5b4546`). Fork pin unchanged
(`libkrun` `eb9d3b29`, `v2.0.0-cang.29`).

Policy resolution is single-sourced in host `cang`: `recover_enabled_from_value`
defaults to true unless value is `0`/`false`/`no`/`off`. Host passes an explicit
`CANG_WORKSPACE_RELAY_RECOVER=1` or `=0` to both the pump process (including
supervisor respawns) and the guest environment pair, so guest-init and pump see
the exact decision.

## Packages

- `C_PKG` and `M_PKG` from un-overridden `nix build .#cang` and `.#cang-musl` (both
  exit 0 with checkPhase) on the branch commit. No `CANG_RELAY_PUMP` override in
  arms; `/proc/<pump_pid>/exe` verified against package pump path.

## Scored campaign (`default-final`, `CAMPAIGN_VERDICT=PASS arms=4`, `CAMPAIGN_EXIT=0`)

| Arm | CLI `CANG_WORKSPACE_RELAY_RECOVER` | Pump `/proc` env value | Guest relay supervised (expected `1` on, `0` off) | Outcome / timing | VM identity & cleanup |
|---|---|---|---|---|---|
| `pk-def-r1` | `unset` | `1` | `1` (relay parent probe raw `supervised`) | recovery 2.083 s, roundtrips=True, legacy_paths_ok=True, new pump pid | same VM=True, clean=True |
| `pk-off-r1` | `0` | `0` | `0` (relay parent probe raw `unsupervised`) | prompt ENOTCONN, no pump respawn | same VM=True, clean=True |
| `sd-def-r1` | `unset` | `1` | `1` (relay parent probe raw `supervised`) | recovery 1.879 s, roundtrips=True, same pump pid | same VM=True, clean=True |
| `sd-off-r1` | `0` | `0` | `0` (relay parent probe raw `unsupervised`) | prompt -EIO, same pump pid | same VM=True, clean=True |

Notes:
- `guest_supervisor_present` is derived from the guest `cang-guest-relay` process's
  `PPid` parent `cmdline` containing `relay-supervise` (cannot self-match a probe
  shell); raw witness string is in the table and in each arm's `result.json`
  (`guest_parent_probe_raw`, `guest_supervisor_present`).
- Default `def` arms omit `CANG_WORKSPACE_RELAY_RECOVER` from the harness launch
  environment entirely (`env_recover_value` reported unset). Both `def` arms
  recover; both explicit `0` opt-out arms keep VM alive with prompt failure and
  no supervisor or pump respawn.
