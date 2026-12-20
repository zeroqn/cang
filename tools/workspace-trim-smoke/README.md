# Workspace Trim Cang Live Smoke

A live smoke for **`cang disk trim --workspace-disk PATH [--dry-run]`** that
proves the trim is non-destructive and free-space-only: kept file bytes survive
the trim unchanged, the image's logical size never changes, `--dry-run` reports
what it would trim without reclaiming any host blocks, and the real trim
reclaims only the blocks freed by a deleted file.

> **Not part of the release driver.** This smoke boots real VMs and needs the
> user's explicit approval to run live. It is a manual verification tool.

## The claim, and how it is checked

`trim` runs `fstrim` in a maintenance VM against the workspace image. The smoke
builds one fresh temporary workspace image (`16G`, created by the seed launch)
and measures it from the host at every stage. It creates only its own temporary
disk and never deletes user data.

Three real cang boots on that image:

| boot | guest phase | what it does |
|---|---|---|
| 1 | `seed` | creates `/workspace/trim-smoke/keep/sentinel.txt` with fixed content, `keep/random.bin` (1 MiB from `/dev/urandom`), and `large.bin` (64 MiB from `/dev/urandom`); prints the `/workspace` filesystem type, both kept-file sha256 values, and `large_bytes` |
| 2 | `free` | remounts `/workspace` with `mount -o remount,nodiscard /workspace` and verifies the mount options no longer carry a discard option, deletes **only** `/workspace/trim-smoke/large.bin`, syncs, and prints `large_exists=no`, the kept sha256 values, and the mount line |
| 3 | `verify` | verifies the kept files still exist with the same sha256 values, `large.bin` is still absent, writes and reads back `/workspace/trim-smoke/post-trim.txt`, and prints the sha256 values and `dmesg_csum` |

Between the boots the host:

1. measures `workspace-disk/workspace.raw` logical size (`stat` `%s`) and
   allocated bytes (`stat` `%b` * 512) after seed, after free, after dry-run,
   and after real trim;
2. runs `cang disk trim --workspace-disk <out>/workspace-disk --dry-run` and
   requires exit 0, `workspace-disk-would-trim` in the log, and allocated bytes
   no lower than the after-free measurement minus 4 MiB;
3. runs `cang disk trim --workspace-disk <out>/workspace-disk` and requires exit
   0, `workspace-disk-trimmed` in the log, at least 16 MiB reclaimed (override
   with `CANG_SMOKE_TRIM_MIN_RECLAIM_MIB`), and the logical size unchanged.

The guest prints only `RESULT key=value` lines on stdout, which the host scores
from each boot's console: a `--workspace-disk` launch's `/workspace` is the disk
image, so a file written there is invisible to the host.

## Safety

- The smoke owns only its `--out-dir` and `<out-dir>/workspace-disk/workspace.raw`.
- It **refuses to run** when `<out-dir>/workspace-disk` already exists instead
  of deleting or reusing it, so it can never touch an existing user workspace
  image or delete user data.
- It uses isolated `XDG_CONFIG_HOME` / `XDG_STATE_HOME` under `--out-dir` and
  passes `--seccomp=off --landlock=off --alloc hardened --registry off` on the
  launches, like the other live smokes.
- Artifacts are kept after the run (nothing is cleaned up); passing results
  still leave the temporary workspace image in place.

## Recreate

```bash
# cang's only implemented task-rootfs backend is btrfs-snapshot, so --out-dir
# must be on btrfs, and the out-dir must not already contain workspace-disk/.
nix develop --command tools/workspace-trim-smoke/workspace-trim-smoke.sh \
  --out-dir /home/dev/disp/workspace-trim-smoke/run1

# reuse an image that is already loaded (the load is the slow part):
CONTAINERS_STORAGE_CONF=/path/to/store/storage.conf \
nix develop --command tools/workspace-trim-smoke/workspace-trim-smoke.sh \
  --container localhost/cang:latest --out-dir /home/dev/disp/workspace-trim-smoke/run2
```

Options: `--cang <path>`, `--guest-init <path>`, `--container <path>` (default
`localhost/cang:latest`), `--out-dir <path>`, `--mem <gib>`, `--timeout <secs>`.
Everything else is resolved from the flake (`.#cang`, `.#cang-musl`'s
guest-init).

Prerequisites: `/dev/kvm`, `podman`/`buildah`, `script(1)` (util-linux),
`base64`, `nix`, an image loaded as `localhost/cang:latest` (or passed with
`--container`), and a btrfs `--out-dir`. Each missing prerequisite is a hard
failure.

The default threshold for the real trim's reclaim is 16 MiB; override it with
`CANG_SMOKE_TRIM_MIN_RECLAIM_MIB=<MiB>`.

## Artifacts

Everything stays under `--out-dir` and the script prints its paths:

| path | contents |
|---|---|
| `summary.txt` | header facts (guest/trim exits, sizes, allocated bytes, reclaimed bytes, hashes, mount line, `dmesg_csum`) plus one `PASS`/`FAIL` line per check and the verdict |
| `measurements.txt` | logical size and allocated bytes after seed, free, dry-run, and real trim |
| `logs/cang-seed.console`, `logs/cang-free.console`, `logs/cang-verify.console` | guest console for each boot |
| `logs/seed.rc`, `logs/free.rc`, `logs/verify.rc` | guest exit codes |
| `logs/trim-dry.log`, `logs/trim-real.log` | `cang disk trim` logs, with `logs/trim-dry.rc` and `logs/trim-real.rc` |
| `workspace-disk/workspace.raw` | the smoke's own temporary workspace image (kept; remove with `podman unshare rm -rf <out-dir>/workspace-disk`) |
| `config/`, `state/`, `roots/`, `logs/resolve-*.log` | isolated cang config/state, rooted builds, and build resolution logs |

## Score

Each check is printed as `PASS  <name> (<description>)` or
`FAIL  <name> (<description>) -> <detail>`; the run ends with `VERDICT: PASS` or
`VERDICT: FAIL` and exits 0/1.

| check | what it means |
|---|---|
| `seed-vm-exit` | the seed guest ran to completion |
| `free-vm-exit` | the free guest ran to completion |
| `verify-vm-exit` | the verify guest ran to completion |
| `fs-type-btrfs` | `/workspace` is btrfs in the seed and verify guests |
| `seed-files-created` | both kept files were created and `large.bin` is 67108864 bytes |
| `free-remount-nodiscard` | the free guest remounted `/workspace` with discard disabled before deleting |
| `free-large-removed` | `large.bin` is absent after the free guest deleted it |
| `hashes-consistent` | sentinel and random sha256 values are identical across seed, free, and verify |
| `verify-kept-files-present` | both kept files still exist after the trim |
| `verify-large-absent` | `large.bin` is still absent after the trim |
| `verify-post-roundtrip` | `post-trim.txt` was written and read back with matching sha256 |
| `verify-no-csum-errors` | the verify guest saw no btrfs `csum failed` lines in `dmesg` |
| `dry-run-exit` | `cang disk trim --dry-run` exited 0 |
| `dry-run-report` | the dry-run log reports `workspace-disk-would-trim` |
| `dry-run-keeps-allocation` | the dry-run reclaimed no allocation (within 4 MiB slack) |
| `real-trim-exit` | `cang disk trim` exited 0 |
| `real-trim-report` | the real trim log reports `workspace-disk-trimmed` |
| `real-trim-reclaimed` | the real trim reclaimed at least the configured minimum (default 16 MiB) |
| `logical-size-unchanged` | the image's logical size is unchanged across all phases and trims |
