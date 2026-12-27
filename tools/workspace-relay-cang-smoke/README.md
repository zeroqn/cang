# Workspace Relay Cang Live Smoke

A live smoke for the **workspace relay's virtio-console FUSE handshake** on a
`--workspace-disk --workspace-relay` launch. It proves that:

- the host launch directory becomes a FUSE mount;
- the host can read a guest-created file through the reverse share;
- the host can write a file into the mount and the guest sees it;
- the guest's reply comes back through the host mount;
- the pump logs no `STALL`; and
- the guest kernel log has no `Oops:`, `kernel BUG`, or invalid guest address.

This is the regression smoke for the `virtio-console` TX double-free that
stalled the workspace relay at `FUSE_INIT` (`STALL stage=read-reply op=26`).

> **Not part of the release driver.** This smoke boots a real VM and needs the
> user's explicit approval to run live. It is a manual verification tool.

## What one boot does

The smoke starts one cang guest with a fresh `--workspace-disk` image and
`--workspace-relay`. The guest probe writes `/workspace/guest-sentinel.txt`,
then waits for `/workspace/host-request.txt`. While it waits, the host reads the
sentinel through the mounted launch directory, writes the request there, and
reads `/workspace/guest-reply.txt` back. A stall at `FUSE_INIT`, a broken
reverse share, or a guest `virtio-console` fault fails the smoke.

## Run

The output directory must be on btrfs because cang's task rootfs backend uses
btrfs snapshots:

```sh
nix develop --command tools/workspace-relay-cang-smoke/workspace-relay-smoke.sh \
  --cang ./result/bin/cang \
  --container localhost/cang:latest \
  --out-dir /home/dev/disp/workspace-relay-smoke
```

With no `--cang`, the smoke builds `.#cang` and roots it under `--out-dir`.
With no `--container`, it uses `localhost/cang:latest`, which must already be
imported:

```sh
cang images import "$(nix build .#container --no-link --print-out-paths)" --name localhost/cang:latest
```

Options:

- `--cang PATH` — cang binary, wrapper, or package prefix (`CANG_BIN`).
- `--container PATH_OR_REF` — OCI archive to import or imported image reference
  (`CANG_IMAGE`).
- `--out-dir PATH` — fresh output root on btrfs.
- `--mem GIB` — guest memory, default `4`.
- `--timeout SECS` — whole cang launch timeout, default `120`.
- `--wait SECS` — time to wait for the FUSE mount, default `90`.

Prerequisites: `/dev/kvm`, `findmnt` from util-linux, `base64`, `nix`, a cang
binary (or `--cang`), and a btrfs `--out-dir`. Each missing prerequisite fails
with a message; nothing is silently skipped.

## Scoring

The script writes `summary.txt` and ends with `VERDICT: PASS` or
`VERDICT: FAIL`. A PASS requires every check:

- `relay-mounted` — the launch directory is a FUSE mount;
- `host-read-sentinel` — the host reads `guest-sentinel`;
- `host-write-request` — the host writes `host-request.txt`;
- `host-read-reply` — the host reads `guest-reply:host-token`;
- `cang-exit` — the launch exits 0;
- `no-relay-stall` — no `relay-pump: STALL` in the cang log;
- `no-guest-kernel-fault` — the task's `helper.stderr.log` has no `Oops:`,
  `kernel BUG`, or invalid guest address.

Evidence stays under `--out-dir`: `logs/cang.console`, `logs/host-*`, `summary.txt`,
and the task's `helper.stderr.log`. The workspace image is owned by the subuid
mapping and is removed with `cang unshare -- rm -rf --out-dir/workspace-disk`.
