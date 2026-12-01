# Confinement facts for a host-side `cang registry serve`, 2026-12-02

Evidence for `tickets/04-registry-placement-and-lifecycle.md`, shape 1 (a cang
subcommand daemon). Read-only audit of this tree at `bcaecc2c` + docs-only
commits (HEAD `5b14fea2`). No VM booted, no cargo build. `landlock.rs` =
`crates/cang/src/runtime/landlock.rs`, `seccomp.rs` = `.../runtime/seccomp.rs`.

## 1. Landlock: the modes and what each one actually handles

`LandlockMode` = `landlock.rs:29-36` (`All`, `Relax` = `#[default]`, `BestEffort`, `Off`), config spellings `:39-56`, CLI `--landlock` with `value_enum` `cli/mod.rs:182-190` (its `long_help`: "applied to the VM worker before seccomp and before the VMM is built"). Ruleset assembly is `apply_policy` `landlock.rs:713-764`; per-mode filtering is only four methods — `compatibility` `:58-63`, `is_enabled` `:65-67`, `handles_bind_tcp` `:69-71` (true only for `All`), `requires_full_enforcement` `:73-75`.

| access class | `all` | `relax` (default) | `best-effort` | `off` |
|---|---|---|---|---|
| filesystem `AccessFs::from_all(ABI::V5)` (`:715`) | handled, `HardRequirement` (`:722`) | handled, `HardRequirement` (`:730`) | handled, `BestEffort` | not applied — `apply` returns at `:209-212` |
| device ioctl (`AccessFs::IoctlDev`: in the V5 fs mask, added by the RW arm `:781-784`, stripped for files `:787-791`) | in the fs mask | in the fs mask | in the fs mask | — |
| IPC scope `Scope::{AbstractUnixSocket\|Signal}` (`:716`) | handled (`:724`) | handled (`:731`) | handled, `BestEffort` | — |
| TCP **bind** `AccessNet::BindTcp` | **handled** (`:719`); only `NetPort` rules for `--publish`-derived host ports (`:751-755`, parsed `:567-600`); every other TCP bind denied | **not handled** → unrestricted (`BindTcpPolicy::Unrestricted`, `:143-150`) | not handled → unrestricted | — |
| TCP **connect** `AccessNet::ConnectTcp` | **never handled in any mode** — `ConnectTcpPolicy::UnrestrictedByDesign` hard-coded `:306`, doc `:813-819`, `docs/security.md:38-42` | same | same | — |
| audit flags | `log_same_exec:true`, `log_new_exec:false`, `log_subdomains:true` (`:308-312`, applied `:758-762`) | identical | identical | — |
| enforcement gate | bail unless `FullyEnforced && no_new_privs` (`:867-875`) | same | debug-log only | — |
| unexpected retained fd | bail (`:640-648`) | bail | recorded (`:180-184`) | — |

(a) `all`/`relax` are `HardRequirement`, so a kernel without ABI v5 (`IoctlDev`) / v6 (`Scope`) refuses instead of degrading; `best-effort` is the only mode that applies a subset (`:58-63`).
(b) `relax` handles no TCP class at all: a registry under `relax` binds and connects freely, and Landlock constrains only its filesystem.
(c) The only deny-all-TCP ruleset in the tree is the render server's (`handle_access(BindTcp | ConnectTcp)`, no `NetPort` rule — `:820-827`, text `:813-819`, live probe test `:1568-1644`).

## 2. Is Landlock application worker-only? No — but only in shape

- Entry point `pub(crate) fn apply(config: &LaunchConfig, task_state_dir: &Path, profile_enabled: bool) -> Result<()>` (`:204-224`). It needs a whole `LaunchConfig` — `task_rootfs`, `mounts`, `disks`, `host_nix_overlay`, `guest_init_override`, `managed_session`, `passt_fd`, `gpu_mode`, `zero_copy_shm`, `publish`, `landlock` — plus a task state dir and the profile flag. It needs no fds to keep and no device setup: the retained-fd inventory (`:602-657`) just reads `/proc/self/fd`.
- Build/apply are split: `EffectivePolicy::build` is `pub(crate)` (`:227-241`); `apply_policy(&EffectivePolicy)` is **private** (`:713`). From outside the module the only callable rulesets are `apply` and `apply_render_server_rules`.
- Sole VM-worker call site: `vm_child.rs:690`, then seccomp at `:692`, inside the launcher's pre-enter hook (`:682-701`). The worker is a re-exec'd child `cang internal libkrun-vm-worker-enter <conf> <holder-pid> [passt-fd]` (`vm_child.rs:101-125`, `supervisor/mod.rs:23-25`); the CLI and the supervisor helper stay unconfined.
- A daemon-shaped precedent already ships: `pub(crate) fn apply_render_server_rules() -> Result<()>` (`:820-836`) — zero arguments, `BestEffort`, fixed rules `/nix/store` RO+X, `/dev` RW+`ReadDir`, `/sys` RO, `/proc` RO, `/dev/shm` RW, `/tmp` RW (`:844-865`) — applied by `cang internal render-server-bootstrap` before its seccomp policy and its `execve` (`render_server.rs:361-388`). A registry follows this shape (a new zero-arg `apply_registry_rules()`), not `apply()`.
- Threading: `restrict_self()` covers the calling thread and its future descendants (`docs/security.md:28-31` "confines the VM worker and its future children only"); the sibling seccomp filter has the same calling-thread scope (`docs/wayfinder/guest-root-on-blk/notes/04-confinement-deltas.md:166-172`). Apply on the main thread before the accept loop's threads exist.

## 3. Filesystem paths: what a worker gets, what a registry would need

`EffectivePolicy::build` (`:249-297`) grants: prepared root RO (`:250-254`); one rule per `config.mounts` bind, RW/RO per flag (`:255-257`, `:386-398`) — that is `/workspace` (`mounts/mod.rs:31-33`) plus the `~/.pi`, `~/.cache/*` dev mounts (`:34-39`); guest-init override (`:258-268`); disks RO/RW (`:269-271`, `:400-412`); host `/nix` overlay lower RO / upper RW / work RW / merged RO (`:272-274`, `:414-445`); managed-session state dir RW (`:275-280`, managed launches only) and attach-socket parent RW (`:281`, `:447-462`); profile output = the same task state dir RW (`:283-289`); `/dev/kvm` RW if present (`:290`, `:464-466`, `:505-519`); `--gpu=drm` adds `/dev/dri` RW and `/sys` + `/proc` RO (`:291-294`, `:472-503`); `--zero-copy-shm` adds `/dev/udmabuf` RW (`:295-297`). **Not** granted to a worker: `/nix/store` (only the render-server ruleset has it, `:852`), `/tmp`, `/dev/shm`, `/dev/null`.

A registry that only reads/writes its state root and listens on one TCP port needs, under the same builder: (i) one RW rule on the state root — and that directory must exist before applying, because `PathFd::new` fails otherwise (`:736-739`); (ii) in `all` mode one `NetPort::new(port, AccessNet::BindTcp)` rule (`:751-755`), or `relax`/`best-effort` and no net rule; (iii) `/nix/store` RO+Execute only if it `dlopen`s after applying (the worker needs no such rule; the render server does, `:852`); (iv) nothing else — no prepared root, bind mounts, disks, `/dev/kvm`, `/sys`.

Two frictions: `all`/`relax` **bail** on an unexpected retained regular-file fd (`:640-648`), so a state file opened before applying must be closed or classified in `classify_fd` (`:669-711`); and `ConnectTcp` stays unrestricted unless a rule is written — the model has no outbound allowlist (`:133-135`, `docs/security.md:38-42`).

## 4. Seccomp: definition, packaging, and whether the default policy breaks a server

Definition `crates/cang/assets/seccomp/default.json`: one `main_thread` filter, `"mismatch_action": "trap"`, `"match_action": "allow"`, 105 syscalls (`default.json:2-5`). Enforcement: `compile_enforce_policy` (`seccomp.rs:657-679`) → `apply_compiled_enforce_policy` (`:681-689`) = `PR_SET_NO_NEW_PRIVS` (`:691-700`) + `seccompiler::apply_filter`, which filters the **calling thread** only (TSYNC variant unused; later threads inherit — `docs/wayfinder/guest-root-on-blk/notes/04-confinement-deltas.md:166-172`).

Grammar: `--seccomp MODE[:POLICY]:PATH` (`cli/mod.rs:175-182`), `parse_seccomp_arg` (`:1372-1413`): `off`, `audit|trace:TRACE`, `audit|trace:POLICY:TRACE`, `audit-default|trace-default:TRACE`, `enforce:POLICY_JSON`. Omitted on a normal launch = `Enforce` on the packaged default, fail-closed (`plan.rs:397-427`), resolved package-relatively as `<exe>/../share/cang/seccomp/default.json` (`host_tools.rs:12-13`, `:101-124`). Both policies install there (`nix/pkgs/cang-rust.nix:139-140`, `nix/pkgs/cang-prebuilt.nix:144-145`). `nix/image/checks.nix` asserts nothing about them — its only seccomp reference is the guest **podman** profile (`checks.nix:18,47` → `container.nix:129`, `container-lib-policy-seccomp-json.nix`, pin `nix/pins.nix:263`); validity is asserted in Rust instead (`seccomp.rs:1178-1195`, per-syscall `:1196-1300`).

A second named policy already coexists and needs no code: `assets/seccomp/render-server.json`, selected by `render_server_policy_path()` (`render_server.rs:344-359`, override `CANG_RENDER_SERVER_POLICY`), and `enforce:PATH` takes any path (`cli/mod.rs:1397-1399`). A registry policy = one new asset + one resolver constant, the shape of `host_tools.rs:13`.

Default policy vs a plain TCP server — present: `accept`, `bind`, `listen`, `socket`, `connect`, `epoll_create1/ctl/wait`, `poll`, `read`/`write`, `pread64`/`pwrite64`, `sendto`/`recvfrom`/`sendmsg`/`recvmsg`, `shutdown`, `getsockopt`/`setsockopt`/`getpeername`, `clock_gettime`/`clock_getres`/`clock_nanosleep`, `mmap`/`mprotect`/`munmap`, `futex`, `clone3`, `exit`/`exit_group`, `getrandom`, `ioctl`, `fcntl`, `openat`, `close`, `fstat`/`newfstatat`/`statx`, `prctl`, `rt_sigaction`/`rt_sigprocmask`/`rt_sigreturn`, `tgkill`, `sigaltstack`, `sched_yield`/`sched_getaffinity`. **Absent**: `accept4`, `clone`, `mremap`, `socketpair`, `epoll_pwait`, `ppoll`, `pipe2`, `dup2`, `dup3`, `prlimit64`, `set_tid_address`, `nanosleep`, `wait4`, `waitid`, `signalfd4`, `faccessat2`, `membarrier`, `restart_syscall`, `getsockname`, `readv`, `writev`.

Verdict: **yes, it would obviously break a server.** With `mismatch_action: "trap"` an unlisted syscall is an immediate `SIGSYS`, and `accept4` — what std's `TcpListener::accept` and the mio/tokio accept paths issue — is not among the 105; `mremap` (large-buffer growth), `pipe2`/`socketpair` (wakeup/signal plumbing) and `prlimit64` are gone too. `render-server.json` is the closer template (`clone`, `epoll_pwait`, `ppoll`, `mremap`, `pipe2`, `dup2/dup3`, `waitid`, `signalfd4`, `nanosleep`, `execve`, `kill`, `socketpair`) but it also lacks `accept4`, lacks `listen`/`shutdown`, and is TCP-deny-all under its own Landlock ruleset. A registry policy is a new file, not a reuse of either.

## 5. The `cang workspace` precedent — the closest existing daemon

`cang workspace serve <disk>` starts a long-lived **workspace server VM** (`cli/mod.rs:661-687`, action `:918-946`; module doc `session/workspace_server.rs:1-38`): it sets `workspace_serve`, `workspace_relay` and a `sleep infinity` guest command, and refuses `--daemon` (`cli/mod.rs:924-928`).
The **server process is the cang CLI process itself**: it holds an exclusive `flock` lease keyed on the canonical disk path (`workspace_server.rs:125-127`, `:190-215`, `:259-269`), writes its state record before the VM starts so a concurrent stop can find it (`session/mod.rs:855-870`), and hands the host mount to a monitor thread enforcing flush-guest → unmount → stop-VM (`:775-845`; `ShutdownSignals` `:403-520` handle SIGINT/SIGTERM/SIGHUP). Readiness is bounded at 120 s (`:74`) and a mount that never appears stops the server by name rather than leaving an invisible VM.
It **does not confine itself**: the only `landlock::apply`/seccomp call sites are the re-exec'd VM worker (`vm_child.rs:690-692`), so the server and its `relay-pump` mount owner run unconfined — the pump deliberately, because `fusermount3` is setuid and `no_new_privs` breaks it (`cang-relay-pump/src/lib.rs:9-19`). A registry needs no setuid helper, so that exemption does not transfer to it.

## 6. Where a daemon's status file would go

`cang ps` → `render_ps(app_dir)` → `list_records(app_dir)` (`task_control/mod.rs:363-373`, `:709-746`), scanning `<app_dir>/<workspace-slug>/tasks/<task_id>/active-task` (`:679-707`; builder `active_record_path` = `task_dir.join("active-task")` `:799-801`, constant `:10`). `<app_dir>` = `$XDG_STATE_HOME/cang`, per-workspace root `app_dir.join(derive_workspace_slug(cwd))` (`state/mod.rs:32-46`). The record is flat `key=value` with a `version` field: `task_id`, `workspace_slug`, `workspace_dir`, `task_dir`, `image_reference`, `image_digest`, `started_at_unix_secs`, `pid`, `pgid`, `sid`, `proc_start_time_ticks`, `boot_id`, plus socket/port pairs (`:817-880`) — the identity fields are what stop a reused pid being signalled (`:660-677`).

There is **no** state-root-level status-file convention. The one state-root-level directory is `<app_dir>/microvm/` (image cache, `state/mod.rs:23-25`), and `list_records` skips it by name (`is_non_workspace_state_dir`, `task_control/mod.rs:748-750`, test `:1226-1237`). The daemon-shaped precedent, the workspace server record, lives **outside** the state root: `/tmp/cang-<uid>/workspace-server/<hash>.server` (`workspace_server.rs:250-257`, `:222-225`), beside `<hash>.lease` and the 0700 per-user attach sockets (`managed_attach_socket.rs:37-58`). So a registry status file has two available shapes and precedent for neither: `<app_dir>/registry/…` (a new state-root-level dir that must be excluded from the `ps` scan like `microvm`) or `/tmp/cang-<uid>/registry/…` (the workspace server's shape, lost on reboot).
