# Workspace-relay pump SIGKILL and vhost-user socket reconnect A/B

Live A/B evidence for branch `feat/workspace-relay-deep-recovery` (`CANG_WORKSPACE_RELAY_RECOVER=1`
extended to pump process death and vhost-user `serve loop ended` socket drops), 2026-12-25.

## Provenance

- Parent worktree commit base `main` (`a2fcdfe5`). Fork `deps/libkrun` commit
  `eb9d3b2933c21bd4526177bb3fb90d8aab7ca6ab` (`v2.0.0-cang.29`, pushed to
  `zeroqn/libkrun` `cang` branch and tag; gitlink and `flake.lock` `libkrun-src`
  rev both equal `eb9d3b29…`).
- Isolated attributed package builds (archives + `--override-input libkrun-src`
  `path:` override) produced `cang` ELF with literal `reconnected vhost-user
  frontend to` (1 hit) and pump ELF with `queued host PORT_OPEN 0 bounce` (1 hit).
  Both `.#cang` and `.#cang-musl` nix checkPhase builds exited 0.
- Same image digest in every arm:
  `sha256:a387f66e0cea00d2ca5e04bfb81ded4815e28e786875d8cac3980100f2c6c5b3`.
  Every arm's running pump `/proc/<pid>/exe` (before and after respawn) matched
  the package `libexec/cang-helpers/relay-pump` path. No `CANG_RELAY_PUMP` override.
- Fault methods:
  - `pumpkill`: host harness sends `SIGKILL` to the exact pump pid; old pump
    verified dead (`Z` or gone). ON requires pump replaced (new pump pid).
  - `sockdrop`: pump test hook `CANG_RELAY_PUMP_TEST_FAULT_SOCKET` (set on BOTH
    OFF and ON arms) calls `ShutdownHandle::shutdown()` on the current vhost-user
    socket when the harness connects to the hook socket. Pump process survives;
    exact log line `the console device's serve loop ended on '…' (the frontend
    hung up)` verified present. ON requires same pump pid and `serve loop ended` log.
  - `relaykill`: root payload agent `kill -9`s guest `cang-guest-relay` (verified
    `killed_<pid>_rc=0`), regression check for Option B behavior.
- Campaign result: `CAMPAIGN_VERDICT=PASS arms=10`, `CAMPAIGN_EXIT=0`. Pre-arm
  gates saw 0 foreign VM workers; contamination sampler recorded only each arm's
  own worker pid pairs and empty intervals between arms.

## Scored results (`deep-scored1`)

| Arm | Verdict | Process identity after fault | Recovery time / control probes | Guest VM identity | Fresh mount & correctness | Cleanup |
|---|---|---|---|---|---|---|
| `pk-off-r1` | PASS | pump `SIGKILL` (pid 250826), no respawn | mount fails `ENOTCONN` in 0.031 s | unchanged | n/a (pump dead, VM alive) | clean |
| `pk-on-r1` | PASS | pump [252823]→[253035], relay [841]→[984] | 2.12 s | same (`252847,252855`) | `epoch_mount_count`=2, `legacy_paths_ok=True` | clean |
| `sd-off-r1` | PASS | `serve loop ended` via fault socket, pump pid 253215 unchanged | 3x prompt `-EIO` (0.031 s), serve-loop-ended log present | unchanged | n/a | clean |
| `sd-on-r1` | PASS | pump [253566]→[253566], relay [843]→[994] | 2.244 s | same (`253592,253600`) | `epoch_mount_count`=2, `legacy_paths_ok=True` | clean |
| `pk-off-r2` | PASS | pump `SIGKILL` (pid 253895), no respawn | mount fails `ENOTCONN` in 0.031 s | unchanged | n/a (pump dead, VM alive) | clean |
| `pk-on-r2` | PASS | pump [254216]→[254386], relay [845]→[1026] | 2.164 s | same (`254241,254249`) | `epoch_mount_count`=2, `legacy_paths_ok=True` | clean |
| `sd-off-r2` | PASS | `serve loop ended` via fault socket, pump pid 254573 unchanged | 3x prompt `-EIO` (0.031 s), serve-loop-ended log present | unchanged | n/a | clean |
| `sd-on-r2` | PASS | pump [254892]→[254892], relay [842]→[1002] | 1.808 s | same (`254917,254925`) | `epoch_mount_count`=2, `legacy_paths_ok=True` | clean |
| `rk-on-r1` | PASS | pump [255242]→[255242], relay [852]→[994] | 1.25 s | same (`255266,255274`) | `epoch_mount_count`=2, `legacy_paths_ok=True` | clean |
| `rk-on-r2` | PASS | pump [255562]→[255562], relay [839]→[978] | 1.066 s | same (`255587,255595`) | `epoch_mount_count`=2, `legacy_paths_ok=True` | clean |

All ON arms also had: 2 consecutive verified bidirectional roundtrips on fresh
distinct markers, pre-fault paths `pre_guest.txt` == `guest-pre` and
`pre_host.txt` == its exact host-written token (`legacy_paths_ok=True`), old
pre-kill open fd never serving another file's bytes (returned its own cached
`old-hold\n` page or an error; in campaign 1 all returned its own cached
`old-hold\n`, distinct from any new-epoch file content), `guest_exec_alive_after=True`,
`cleanup_ok=True`. `st_dev` values also changed on all six ON arms
(`1048810` → `1048811`) though PASS criteria used `epoch_mount_count >= 2` and
content checks rather than dev-number non-reuse. Recovery times above are from
fault injection to first verified full bidirectional roundtrip.

## Bugs found and fixed during live debugging (each reproduced first)

1. Fork `handle_frontend_socket_event` originally treated `recv(MSG_PEEK) > 0`
   (readable bytes on vhost-user socket) as a disconnect. Fixed to treat only
   `peeked == 0` (EOF), `HANG_UP`, `ERROR` or fatal recv error (not EAGAIN/EINTR)
   as socket close. (`sd-off-r1` in smoke 1 caught this.)
2. Pump host `PORT_OPEN 0` bounce kicked `BACKEND_RX_EVENT` before `SET_MEM_TABLE`
   installed guest memory in `ConsoleBackend`: `vring_worker` panicked
   `memory before activation` (`vhu_console.rs`), poisoning `ConsoleBackend`
   (`PoisonError` at `backend.rs:589`) and killing each epoch daemon. Fixed by
   returning early from `step()` when `self.mem.is_none()` and only kicking
   bounce when `b.mem.is_some()`. (Smoke 1 ON arms.)
3. Fork `complete_frontend_reconnect` looked up its `EventManager` subscriber via
   `self.activate_evt.as_raw_fd()`, which is unregistered after initial activation
   -> `no event subscriber for reconnected socket ... 155` (`helper.stderr.log`).
   Fixed by looking up subscriber via `reconnect_evt`, which is registered and
   firing that very callback. (Smoke 2 `pk-on-r1`.)
4. Ring `avail` cursor on reconnect was initialized to guest `avail.idx` via
   `set_vring_base`, skipping all unconsumed guest-posted RX buffers so host
   `PORT_OPEN 0` bounce had no descriptor and guest relay never saw EOF. For
   `ConsoleBackend` queues (every popped chain immediately `add_used`ed in order),
   old backend's `next_avail` read cursor equals guest `used.idx`. Fixed to read
   `used.idx` (`used_ring` byte offset 2) and also pass real `queue_sizes` (128,
   not default 256) into reconnect `negotiate_frontend`. (Smoke 3/4.)
5. `ConsoleBackend` never overrode `VhostUserBackend::exit_event`, so its default
   `None` meant `VhostUserDaemon` drop/`send_exit_event` could not stop vring
   worker threads and `drop(daemon)` hung forever joining them in `futex_wait`
   (`relay-vhu-conso` futex-waiting with `vring_worker` in `epoll_wait`). Fixed by
   storing an `EventConsumer`/`EventNotifier` pair (`NONBLOCK|CLOEXEC`) per
   `ConsoleBackend` and returning `try_clone`s from `exit_event`. Pinned by VM-free
   test `an_epoch_daemon_drops_and_joins_its_workers_when_the_frontend_closes`.
6. Multi-handoff from one daemon queued a stale second transport after guest
   relay reopen and caused a redundant relay generation bounce. Tightened to
   one handoff per daemon: guest `PORT_OPEN 0` in recover mode shuts down the
   current daemon socket, so every new session comes from a fresh socket epoch,
   fresh daemon and one fresh FUSE mount. After this fix ON arms had
   `epoch_mount_count == 2` (initial + one clean recovery mount) and recovered
   cleanly.

## Artifacts and limits

- Harness and exact summary archived on branch `exp/relay-recover-ab` commit
  `bc895f0d` under `prototype-ab-deep/` (`run_deep_ab.py`,
  `summary-deep-scored1.json`). Small per-arm `result.json`, logs and witness
  excerpts remain under `/home/dev/disp/cang-relay-ab/deep-scored1/runs/`.
- Test fault socket env `CANG_RELAY_PUMP_TEST_FAULT_SOCKET` creates a hook socket
  only when explicitly set; unset in normal launches it creates nothing.
- Not covered: guest VM crash, dead host `cang` CLI, pump supervisor crash loop
  past 5 restarts / 60 s. In-flight FUSE requests at fault time are failed rather
  than replayed, and pre-fault open host descriptors do not point into the new
  mount (must be re-opened by path).
