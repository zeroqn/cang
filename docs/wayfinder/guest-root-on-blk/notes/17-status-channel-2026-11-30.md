# The status channel: /run/cang on the share, 2026-11-30

Step B of the default-on plan, `f12a0825`. The gap notes/16 recorded is closed.

## What it is

`cang-guest-init` creates `/cang-share/status` and **bind-mounts it over
`/run/cang`**, immediately after `/run` becomes its own tmpfs and before anything
writes a status. No status writer changed: they still open
`/run/cang/<name>.status`, and the bytes land on the host at

```
<state>/cang/<workspace>/tasks/<task>/rootfs-btrfs-snapshot/status/
```

- the share's root is the task's own root in this composition, so the host path is
  the task rootfs snapshot, not a `prepared-root` child;
- `--preserve-debug` keeps it (that is what the probe below used), and a plain exit
  deletes it with the rest of the task root, as before;
- a share that cannot carry the bind keeps the local directory and prints why on
  the console. Losing a boot over a diagnostics channel is the wrong trade, and
  silence would be worse: the line says the status files will not survive.

## Proof

One live default launch (`--preserve-debug`, `--mem 4`, shipped confinement), then
the host directory read **after the guest exited**:

```
earlyoom.log        earlyoom 1.9.0 mem total: 3921 MiB, ...
fd-pressure.status  updated_at=1796011698 interval_secs=10 level=ok origin=normal system_fds_allocated=78 ...
nix-prep.status     state=running pid=765 started_at=1796011698 log_path=/run/cang/nix-prep.log
podman-prep.status  state=running pid=766 started_at=1796011698 log_path=/run/cang/podman-prep.log
responsive.status   state=on cpus=26 reserved=2 mask=0-23 cargo_build_jobs=24
scx.status          state=started pid=764 switch_all=1
swap.status         state=ready device=/dev/zram0 size_bytes=4112367616 ...
```

Twelve files in all, including `nix-prep.log`, `podman-prep.log`, `scx.log` and
`swap.log` - the logs a failed prep was always diagnosed from.

`arms/run29` on the same binary: **PASS, 22 checks** (`boot`, `compose`,
`confined`), so the bind did not disturb the composition, the `/run` tmpfs or the
readiness the arms score.

## What this does not fix

The upper is still RAM, so the *workload's* own writes to `/` are still volatile -
that is the design, not a gap. What changed is that cang's diagnostics no longer
share the workload's fate.

One thing remains unproven and is now the only live-untested default path: a
**`--workspace-disk` launch with a block root**. The launcher still lists
`/workspace` among the init's bind targets while the farm carries no `/workspace`
and a workspace-disk launch grafts none either, so the init's "share lacks this
target" refusal is the likeliest failure. It was never booted.
