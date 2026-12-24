# Workspace-relay guest-relay recovery shipped proof (`CANG_WORKSPACE_RELAY_RECOVER`)

Live A/B evidence for branch `feat/workspace-relay-recovery` (merge to `main`),
2026-12-25. Builds on note 75's prototype findings; replaces nodeid reuse on a
shared `/dev/fuse` connection with remounting a fresh FUSE connection per epoch.

## What is under test

1. Default (OFF) behavior on a guest `PORT_OPEN` close: pump answers `-EIO` promptly
   instead of hanging in reply read. Commit `aac497da`.
2. Opt-in `CANG_WORKSPACE_RELAY_RECOVER=1`: guest `cang-guest-init` starts
   `cang-guest-relay` under a detached `internal relay-supervise` process (own
   session via `setsid`, restart backoff 500 ms, ready marker `generation pid`).
   While the relay is down the pump serves `-EIO`; once the new relay reopens its
   console port the pump closes its last `/dev/fuse` fd (aborting the retired
   FUSE connection so old open descriptors get `EIO`), unmounts the retired
   mount (plain `-u`, then `-u -z` fallback, verified via `/proc/self/mountinfo`
   rather than `statfs`, which fails `ENOTCONN` on an aborted FUSE mount), and
   mounts a fresh FUSE connection on the same mountpoint. The pump process itself
   never restarts. Commits `bd148f0f`, `2d6d1278` (mountinfo fix) and `36bdbe5e`
   (`setsid`).

## Scored campaign (`optionb-campaign2`, `CAMPAIGN_VERDICT=PASS arms=4`, `CAMPAIGN_EXIT=0`)

Host `cang` package `s5lrz0282a2lm2m1svqvj6nl5vbfj0rp`, pump ELF sha256
`48b113c327555ffb61356587eafdeeaac42eaa970dbbe3d51f9c393ff1f090a3` (byte-identical
to final branch pump ELF at `36bdbe5e`). Guest-init ELF sha256 in these four arms
`4a7df933f38d882aa66ccf0859af69c92305cc2637535035b0e4d83677732c1a`; final branch
`36bdbe5e` adds `setsid` and changed guest-init ELF sha256 to
`47057ffaa243ebcafb07ece3ae505dc40ab50f98b54b293ad0a4ecd1adc9a1a0`, proven live in
the confirmation arm below. All arms used image digest
`sha256:a387f66e0cea00d2ca5e04bfb81ded4815e28e786875d8cac3980100f2c6c5b3` and resolved
their pump from `/proc/<pump_pid>/exe` matching the package's
`libexec/cang-helpers/relay-pump` (no `CANG_RELAY_PUMP` override in arms).

| Arm | Verdict | Post-kill EIO probes (3) | New relay | Live distinct roundtrips after recovery | Pre-fault path read | Host->guest write | Recovery time | Same VM + same pump pid | Old open fd | Cleanup |
|---|---|---|---|---|---|---|---|---|---|---|
| `off-r1` | PASS | all 3 `Input/output error` in 0.031 s, no timeout | none in 10 s | not expected (EIO) | not expected (EIO) | n/a | never | yes (`122029,122037`; pump `122005`) | n/a | clean |
| `on-r1` | PASS | all 3 EIO in 0.031 s | `846` -> `1012` (`oldstate=gone`) | attempts 2 and 3 exact fresh markers | `guest-pre` (rc 0) | pass | 1.126 s from kill | yes (workers `125542,125550`, pump `125518`) | `OSError errno=5 (EIO)` | clean |
| `off-r2` | PASS | all 3 EIO in 0.032 s, no timeout | none in 10 s | not expected (EIO) | not expected (EIO) | n/a | never | yes (`125870,125878`; pump `125846`) | n/a | clean |
| `on-r2` | PASS | all 3 EIO in 0.031 s | `848` -> `991` (`oldstate=gone`) | attempts 2 and 3 exact fresh markers | `guest-pre` (rc 0) | pass | 1.187 s from kill | yes (workers `126223,126231`, pump `126199`) | `OSError errno=5 (EIO)` | clean |

(Old relay death confirmed `Z` for OFF pids 837/841 and `gone` for ON pids 846/848,
with root agent markers `killed_<pid>_rc=0`. All four arms also had
`guest_exec_alive_after=True` and clean `cang kill` unmount with zero leftover
pump processes. Contamination log saw only the four arms' own worker pids and
empty intervals.)

### Final guest-init `setsid` binary confirmation arm (`final-confirm`, `36bdbe5e`)

Package `cang` at `/nix/store/gh2ky5rywq523dn22fk8q6ckykydsclb-cang-0.32.1` (pump ELF
sha256 `48b113c3…`, identical), guest-init override ELF sha256 `47057ffa…`:
`on-r1` verdict `PASS`, new relay pid `[988]`, `post_mount_ok=True`,
`legacy_path_ok=True`, `host_to_guest_ok=True`, `recovered_s=1.511`,
`same_vm=True`, `pump_same_pid=True`, `cleanup_ok=True`, `CAMPAIGN_EXIT=0`.

## One bug found and fixed during Option B verification

Attempt 1 (`optionb-campaign`, both OFF arms PASS, both ON arms FAIL) failed with
`workspace relay mount point '…/mount' is not a directory` on the remount and pump
exit (`failed to mount the workspace relay`). Cause: recovery closed `fuse_fd`
before checking `fusermount::is_fuse_mount`, and `is_fuse_mount` calls `statfs(2)`.
On an aborted FUSE connection `statfs` returns `ENOTCONN`/`EIO`, so
`is_fuse_mount` wrongly returned false, recovery skipped unmounting the still-
attached mount and `mount::mount` failed its `is_dir()` check (which also got
`EIO`) and bailed. Fixed in `2d6d1278` by gating retirement on `/proc/self/mountinfo`
membership and running plain unmount, lazy detach fallback and an 8 s bounded
settle loop checking mountinfo and directory metadata.

## Scope of what was proven vs not proven

- Proven live: guest `cang-guest-relay` process killed with `SIGKILL` (`kill -9`
  confirmed rc=0 by a root payload agent, old pid `Z` or `gone`), pump process and
  vhost-user frontend socket stayed alive. Default answers `-EIO` in ~31 ms with
  no hang and keeps VM alive; opt-in recovery restores clean roundtrips in
  1.126–1.187 s (1.511 s on final `setsid` guest-init), reads pre-fault paths
  correctly (no stale nodeid aliasing) and retires pre-kill open descriptors with
  `EIO` rather than aliasing them to new files.
- NOT proven here: vhost-user `serve loop ended (the frontend hung up)` recovery
  (requires libkrun frontend reconnect), pump process `SIGKILL`/OOM recovery (new
  `/dev/fuse` cannot be opened by a dead pump), and full file-lock or in-progress
  write replay. Open host handles from before remount always fail `EIO` and must
  be re-opened.

## Artifacts

- Raw harness and summaries archived on branch `exp/relay-recover-ab` in commit
  `8ede2678` under `prototype-ab-optionb/` (`run_ab_optb.py`,
  `summary-campaign2.json`, `summary-final-confirm.json`,
  `summary-attempt1-statfs-bug.json`). Full raw per-arm logs/results remain in
  `/home/dev/disp/cang-relay-ab/optionb-campaign2/runs/` and `final-confirm/runs/`
  (large `disk/` image allocations reclaimed via `podman unshare rm -rf`).
- Offline gates on branch `36bdbe5e`: full workspace `cargo fmt --all -- --check`,
  `cargo clippy --all-targets --all-features -- -D warnings`, `cargo deny check`
  and `cargo test` all exit 0. Nix `.#cang` and `.#cang-musl` builds with checkPhase
  exit 0.

