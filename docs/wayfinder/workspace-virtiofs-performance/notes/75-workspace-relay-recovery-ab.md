# Workspace-relay guest-relay recovery prototype A/B

Raw prototype evidence, 2026-12-24. This note records an experiment, not shipped
behavior. The throwaway branch `exp/relay-recover-ab` carries the prototype code
and, in commit `1fd5915e` (`prototype-ab/`), the exact harness (`run_ab.py`), full
note (`NOTE.md`) and `summary-scored.json`. Base was `b2d6fdf0`; prototype commits
`8e42b8bb` (epoch switch and guest supervisor) and `f0d6613a` (cached `FUSE_INIT`
replay).

## Question

When guest `cang-guest-relay` is killed and restarted while the pump process and
the libkrun vhost-user frontend socket stay alive, can the host FUSE mount recover
without restarting or killing the guest VM?

## Arms and identity

Four arms `off-r5, on-r5, off-r6, on-r6`, one fresh VM each, forced
`--workspace-relay` over an 8 GiB sparse `--workspace-disk`. All four used the
same pump ELF (sha256 `65319cb07660255b3e480acd065ce5dbef51b8205d675daea440b778bcfdee0a`,
via `CANG_RELAY_PUMP`), same host `cang` ELF (`bc314a03…`) and same `cang-guest-init`
override (`ec000050…`, via `--guest-init` file bind). Image `ghcr.io/zeroqn/cang:latest`
digest `sha256:a387f66e0cea00d2ca5e04bfb81ded4815e28e786875d8cac3980100f2c6c5b3`
was verified in every `active-task` record. The image's own `cang-guest-relay`
binary was used unchanged. OFF unset `CANG_WORKSPACE_RELAY_RECOVER`; ON set it to `1`.

Fault injection: non-root `cang exec` could not `kill -9` the root-owned relay
(`EPERM`), so the launch payload (`--root`) ran a small root agent that killed the
exact relay pid handed to it through `/tmp/root-fault-request` and wrote a status
marker (`killed_<pid>_rc=0`). Old relay death was confirmed from `/proc/<pid>/stat`
(`Z` or `gone`).

## Scored result (`CAMPAIGN_VERDICT=PASS on=2 off=2`)

| Arm | Verdict | New relay pid / gen | Post-fault 3 host FUSE read + write roundtrips | Time to first full roundtrip | Same VM | Cleanup |
|---|---|---|---|---|---|---|
| `off-r5` | CONTROL_PASS | none in 12 s (old pid zombie) | fail: all 6 probes timed out at 12 s | never | yes (worker pids `80384,80392`, helper `80363`) | clean, mount gone, 0 unreaped probes |
| `on-r5` | PASS | `836` → `1001`, gen 2 | pass 3/3 both directions | 1.164 s | yes (`80923,80931`, helper `80904`) | clean |
| `off-r6` | CONTROL_PASS | none in 12 s (old pid zombie) | fail: all 6 probes timed out at 12 s | never | yes (`81243,81251`, helper `81224`) | clean |
| `on-r6` | PASS | `842` → `1012`, gen 2 | pass 3/3 both directions | 1.667 s | yes (`81799,81807`, helper `81780`) | clean |

`logs/contamination.log` saw only those four arms' own worker pids (all with the
pinned `cang` argv0). Pump process liveness was true in every arm, including OFF.

OFF mechanism from pump stderr (`off-r5`): `STALL stage=read-reply op=1 unique=28`
with `device_dead=false guest_open=false`. A guest `PORT_OPEN 0` only cleared
`guest_open`, so the pump neither woke nor saw EOF and hung in reply read.
Landed separately as `aac497da` (close read queue + mark transport dead on port
close, leave `idle_transport=false` in EIO mode).

## Intermediate `EBADF` finding (fixed by INIT replay)

Before INIT replay, ON reopened epoch 3 and forwarded `LOOKUP` (`op=1`), receiving
`frame len=16 unique=28 error=-9` (`EBADF`) for every request. Framing and `unique`
numbers were exact. Source cause: `Config::default().do_import` is true,
`PassthroughFs::new` creates an empty `inode_map`, and root `ROOT_ID` is only
inserted by `import()` inside `PassthroughFs::init()`. The host kernel does not
re-send `FUSE_INIT` on an existing FUSE mount, so a restarted `cang-guest-relay`
served requests before `init()` ran. Pump replaying cached `FUSE_INIT` fixed the
fresh-path roundtrips.

## Blocking limitation found by unscored diagnostic: stale nodeid aliasing

`cat` of `pre_guest.txt` (looked up before the fault, so host kernel held its old
nodeid) after ON recovery returned exit 0 and **the wrong file's bytes**:

- `on-r5` returned `post-on-r5-0-1798126031-host\n` instead of `guest-pre\n`.
- `on-r6` returned `post-on-r6-0-1798126186-host\n` instead of `guest-pre\n`.

Source cause: `Config::default().use_host_ino` is false, so `PassthroughFs` assigns
sequential nodeids from `ROOT_ID + 1 = 2` per process. A restarted server reuses
nodeids the host kernel already associates with other inodes; `HandleMap` (`fh`)
and `inode_map` also reset per process. Simple `use_host_ino` alone would not fix
cached-nodeid `GETATTR`/`OPEN` without a new `LOOKUP`, because the new `inode_map`
has no entry for those nodeids.

## Consequence for the follow-up implementation

Remounting a fresh `/dev/fuse` connection on the same mountpoint once the new guest
relay has reopened the port gives each guest server process its own FUSE
superblock and its own real kernel `FUSE_INIT`, with no cross-server nodeid or `fh`
sharing. Old host open descriptors on the retired mount fail cleanly rather than
aliasing new files. This note is the evidence baseline for that implementation.

