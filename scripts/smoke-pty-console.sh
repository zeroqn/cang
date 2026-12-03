#!/usr/bin/env bash
# Live smoke for the virtio-console PTY transport (map `pty-on-console`).
#
# The managed session's PTY now crosses a named virtio-console data port: the
# guest pump serves it, the VM worker publishes a relay socket and relays
# `client <-> port`, and `cang`'s attach code talks to that socket. This smoke
# boots one guest with the default transport and scores what that path is for:
#
#   1. the guest announced its pump on the status channel (`pty-port.status`,
#      `state=ready`), which is also the launch's readiness gate;
#   2. the worker published the relay socket and handed it to the caller, so the
#      CLI could connect (a worker-owned socket stays `165536`);
#   3. the payload's own output arrived through the port (the CLI's stdout is the
#      far side of the relay);
#   4. the launch exits with the payload's status.
#
# The failure this exists for is the quiet one: a launch that silently keeps the
# vsock attach path, or a pump that never announces itself, still boots - it just
# is not the transport this release ships.
set -uo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cang_bin="${CANG_BIN:-}"
guest_init="${CANG_GUEST_INIT:-}"
out_dir="${CANG_SMOKE_OUT_DIR:-}"
keep=0
payload_marker="PTY-CONSOLE-SMOKE-OK"

die() { echo "FATAL: $*" >&2; exit 1; }
say() { echo "== $*"; }

usage() {
  cat <<'USAGE'
Usage: smoke-pty-console.sh [OPTIONS]

Boots one guest with the default (console-port) PTY transport and scores the
status file, the relay socket, the payload output and the exit status.

Options:
  --cang PATH        cang binary to run (default: <repo>/result/bin/cang)
  --guest-init PATH  cang-guest-init from the same tree (default: the musl build
                     beside the binary, or CANG_GUEST_INIT)
  --out-dir DIR      where the launch logs and the report go
  --keep             accepted for symmetry; the smoke always preserves the task
                     directory, because its evidence lives there
  -h, --help         this text
USAGE
}

while [ $# -gt 0 ]; do
  case "$1" in
    --cang) cang_bin="$2"; shift 2 ;;
    --guest-init) guest_init="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    --keep) keep=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

[ -n "$cang_bin" ] || cang_bin="$repo_root/result/bin/cang"
[ -x "$cang_bin" ] || die "no cang binary at $cang_bin (pass --cang, or build .#cang)"
if [ -z "$guest_init" ]; then
  for candidate in "$repo_root/result-musl/bin/cang-guest-init" \
                   "$(dirname "$cang_bin")/cang-guest-init"; do
    [ -x "$candidate" ] && guest_init="$candidate" && break
  done
fi
[ -n "$guest_init" ] && [ -x "$guest_init" ] \
  || die "no cang-guest-init (pass --guest-init, or build .#cang-musl)"

if [ -z "$out_dir" ]; then
  out_dir="$(mktemp -d "${TMPDIR:-/tmp}/cang-pty-console-smoke.XXXXXX")"
fi
mkdir -p "$out_dir" || die "cannot create $out_dir"
say "cang:       $cang_bin"
say "guest-init: $guest_init"
say "out-dir:    $out_dir"

# The transport is the default; assert the run is not inheriting an arm override.
unset CANG_PTY_TRANSPORT CANG_PTY_CONSOLE_PORT CANG_PROTO_PTY_CONSOLE CANG_PROTO_PTY_RELAY

say "booting with the default PTY transport"
launch_args=(--root --preserve-debug --log-level debug)
launch_args+=(--guest-init "$guest_init" -- bash -lc "echo $payload_marker")
timeout 600 "$cang_bin" "${launch_args[@]}" \
  > "$out_dir/launch.stdout.log" 2> "$out_dir/launch.stderr.log"
launch_status=$?
echo "launch_exit=$launch_status" | tee "$out_dir/report.txt"

fail=0
score() {
  local name="$1" ok="$2" detail="${3:-}"
  if [ "$ok" -eq 1 ]; then
    echo "PASS $name${detail:+ ($detail)}" | tee -a "$out_dir/report.txt"
  else
    echo "FAIL $name${detail:+ ($detail)}" | tee -a "$out_dir/report.txt"
    fail=$((fail + 1))
  fi
}

[ "$launch_status" -eq 0 ] && score "launch exit" 1 "$launch_status" \
  || score "launch exit" 0 "$launch_status (see $out_dir/launch.stderr.log)"

grep -q "$payload_marker" "$out_dir/launch.stdout.log" \
  && score "payload output came back through the port" 1 \
  || score "payload output came back through the port" 0 "no marker in stdout"

# The task directory is the one this launch created: its root is the `/tasks/`
# path the launch logs, and its name is the task id it reports.
tasks_root="$(grep -ao '/[^ "]*/tasks/' "$out_dir/launch.stderr.log" | head -1)"
task_id="$(sed 's/\x1b\[[0-9;]*m//g' "$out_dir/launch.stderr.log" | grep -o 'task_id[^"]*"[^"]*"' | head -1 | sed 's/.*"\(.*\)"/\1/')"
task_dir=""
[ -n "$tasks_root" ] && [ -n "$task_id" ] && task_dir="${tasks_root%/}/$task_id"
if [ -z "$task_dir" ] || [ ! -d "$task_dir" ]; then
  score "task directory" 0 "no task_state= line in $out_dir/launch.stderr.log"
else
  status_file="$task_dir/rootfs-btrfs-snapshot/status/pty-port.status"
  [ -f "$status_file" ] || status_file="$task_dir/prepared-root/status/pty-port.status"
  if [ -f "$status_file" ] && grep -qx 'state=ready' "$status_file"; then
    score "guest announced the pump" 1 "$(tr '\n' ' ' < "$status_file" | sed 's/ *$//')"
  else
    score "guest announced the pump" 0 "no ready pty-port.status under $task_dir"
  fi
  # The relay socket lives in the short runtime dir, not the task dir: `sun_path`
  # is 107 bytes and a task dir's depth is the caller's choice. The worker logs the
  # path it bound, and the task record is gone by now (the launch has ended).
  socket="$(grep -aoE '/[^ "]*/pty-[0-9a-f]+\.sock' "$task_dir/helper.stderr.log" 2>/dev/null | head -1)"
  if [ -n "$socket" ] && [ -S "$socket" ]; then
    owner="$(stat -c '%U' "$socket")"
    [ "$owner" = "$(id -un)" ] \
      && score "worker published the relay socket for the caller" 1 "owner=$owner" \
      || score "worker published the relay socket for the caller" 0 "owner=$owner"
  else
    score "worker published the relay socket for the caller" 0 "no socket at ${socket:-<unrecorded>}"
  fi
  grep -q 'proto PTY relay ready' "$task_dir/helper.stderr.log" 2>/dev/null \
    && score "relay started in the worker" 1 \
    || score "relay started in the worker" 0 "no relay line in helper.stderr.log"
fi

say "report: $out_dir/report.txt"
if [ "$fail" -ne 0 ]; then
  echo "SMOKE FAILED ($fail checks)" >&2
  exit 1
fi
echo "SMOKE PASSED"

