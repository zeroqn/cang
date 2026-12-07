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
# --- the detach lifecycle, `ctrl-\ ctrl-\`, on a real pty -------------------
#
# The failure this exists for: pressing `ctrl-\ ctrl-\` failed a launch with
# `unexpected cang attach frame from guest: Hello { version: 1 }` instead of
# detaching the terminal - the pump answers a detach with the greeting it parks
# for whoever attaches next, the leaving client read that greeting, and the CLI
# treated it as a session-ending frame. The launcher then tore the VM down, so a
# detach both errored and lost the session. The escape sequence only exists on a
# real terminal (raw mode + the host filter), so the arm drives `cang` inside a
# pty and then re-attaches to the task it detached.
detach_dir="$out_dir/detach"
mkdir -p "$detach_dir"
detach_marker="PTY-DETACH-SMOKE-OK"
# Assembled by the guest shell, so the client's own echo of the typed line
# (`echo PTY-REATTACH-...`) cannot satisfy the check that the session ran it.
# Single quotes: the *guest* shell must evaluate the arithmetic, so the marker
# exists only in its output - never in the host pty's echo of the typed line.
reattach_command='echo PTY-REATTACH-$((6 * 7 + 13))-OK'
reattach_marker="PTY-REATTACH-55-OK"

say "booting a long-lived payload and detaching it with ctrl-\\ ctrl-\\"
# Watch the state through the whole arm instead of reading it once at the end. The
# single read this replaces could not tell the two ways this fails apart: a task that
# had not registered yet, and a task that was alive after the detach and died later.
# It also keeps the *worker's* log, which a teardown removes along with the task
# directory - the only record of why the worker left.
detach_state="$detach_dir/state.tsv"
: > "$detach_state"
(
  started=$(date +%s%N)
  live_dir=""
  while [ ! -f "$detach_dir/state.stop" ]; do
    t=$(( ($(date +%s%N) - started) / 1000000 ))
    row="$("$cang_bin" ps 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | awk 'NR > 1' | tail -1)"
    if [ -z "$live_dir" ]; then
      # The launch names its task directory in its own log, so this needs no
      # knowledge of the host's state root.
      live_dir="$(sed 's/\x1b\[[0-9;]*m//g' "$detach_dir/launch.stdout.log" 2>/dev/null \
        | grep -o 'task_dir=[^ ]*' | head -1 | cut -d= -f2-)"
    fi
    if [ -n "$live_dir" ] && [ -d "$live_dir" ]; then
      mkdir -p "$detach_dir/live"
      cp "$live_dir/helper.stderr.log" "$detach_dir/live/helper.stderr.log" 2>/dev/null
      for s in "$live_dir/rootfs-btrfs-snapshot/status/pty-port.status" \
               "$live_dir/prepared-root/status/pty-port.status"; do
        [ -f "$s" ] && cp "$s" "$detach_dir/live/pty-port.status" 2>/dev/null
      done
    fi
    printf '%s\t%s\n' "$t" "${row:-<none>}" >> "$detach_state"
    sleep 0.25
  done
) &
state_watcher=$!
(
  waited=0
  while ! grep -aq "$detach_marker" "$detach_dir/launch.stdout.log" 2>/dev/null; do
    sleep 0.5
    waited=$((waited + 1))
    if [ "$waited" -gt 240 ]; then
      echo "detach arm: the payload never reported within 120 s" >&2
      exit 1
    fi
  done
  sleep 1
  printf '\x1c\x1c'
) | timeout 600 script -q -e -c \
  "$cang_bin --root --preserve-debug --log-level debug --guest-init $guest_init -- bash -lc 'echo $detach_marker; exec bash -l'" \
  "$detach_dir/launch.typescript.log" > "$detach_dir/launch.stdout.log" 2> "$detach_dir/launch.stderr.log"
detach_status=$?
: > "$detach_dir/state.stop"
kill "$state_watcher" 2>/dev/null
wait "$state_watcher" 2>/dev/null
echo "detach_launch_exit=$detach_status" >> "$out_dir/report.txt"
echo "--- task state through the arm (ms, cang ps row; every poll)" >> "$out_dir/report.txt"
cat "$detach_state" >> "$out_dir/report.txt"

detached_task=""
for log in "$detach_dir/launch.stdout.log" "$detach_dir/launch.stderr.log"; do
  [ -n "$detached_task" ] && continue
  detached_task="$(sed 's/\x1b\[[0-9;]*m//g' "$log" 2>/dev/null \
    | grep -o 'task_id[^"]*"[^"]*"' | head -1 | sed 's/.*"\(.*\)"/\1/')"
done
[ -n "$detached_task" ] && echo "detached_task=$detached_task" >> "$out_dir/report.txt"

[ "$detach_status" -eq 0 ] \
  && score "ctrl-\\ ctrl-\\ detaches the launch" 1 "exit $detach_status" \
  || score "ctrl-\\ ctrl-\\ detaches the launch" 0 "exit $detach_status (see $detach_dir/launch.stdout.log)"
grep -aq 'unexpected cang attach frame from guest' "$detach_dir/launch.stdout.log" \
  && score "a detach is not an attach-protocol error" 0 "the parked greeting was read as a session end" \
  || score "a detach is not an attach-protocol error" 1
grep -aq "$detach_marker" "$detach_dir/launch.stdout.log" \
  && score "the payload ran before the detach" 1 \
  || score "the payload ran before the detach" 0 "no marker in the detached launch's output"

task_running=0
task_row=""
task_detail="no task id in the launch log"
if [ -n "$detached_task" ]; then
  # Score from the watched state, not from one read: "never registered" and "alive
  # after the detach, then gone" are different defects, and a single read names
  # neither. Two subtleties this check has already been wrong about:
  #   * `cang ps` truncates the task-id column, so matching the whole id finds
  #     nothing even while the task is listed - match a long prefix of it;
  #   * a task that is alive when the arm ends can still die afterwards, which is
  #     not this arm's subject; the last row is what the arm observed.
  task_key="${detached_task:0:24}"
  seen_running_ms="$(awk -F'\t' -v id="$task_key" 'index($2, id) && $2 ~ /running/ {print $1; exit}' "$detach_state")"
  last_running_ms="$(awk -F'\t' -v id="$task_key" 'index($2, id) && $2 ~ /running/ {t = $1} END {if (t != "") print t}' "$detach_state")"
  final_line="$(tail -1 "$detach_state" 2>/dev/null)"
  final_ms="$(printf '%s' "$final_line" | cut -f1)"
  case "$final_line" in
    *"$task_key"*running*) task_running=1; task_row="$final_line" ;;
  esac
  if [ "$task_running" -eq 1 ]; then
    task_detail="observed running from +${seen_running_ms}ms to +${final_ms}ms"
  elif [ -n "$last_running_ms" ]; then
    task_detail="died after the detach: running at +${last_running_ms}ms, gone by +${final_ms}ms"
  else
    task_detail="never registered as running in ${final_ms}ms of watching"
  fi
  if [ "$task_running" -eq 0 ]; then
    echo "--- the table the check read" >> "$out_dir/report.txt"
    "$cang_bin" ps 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | tail -3 >> "$out_dir/report.txt"
  fi
  if [ "$task_running" -eq 0 ] && [ -f "$detach_dir/live/helper.stderr.log" ]; then
    {
      echo "--- the detached task's worker log, last lines (kept while the task dir lived)"
      sed 's/\x1b\[[0-9;]*m//g' "$detach_dir/live/helper.stderr.log" 2>/dev/null | tail -6
    } >> "$out_dir/report.txt"
  fi
fi
[ "$task_running" -eq 1 ] \
  && score "the detached task kept running" 1 "$task_detail" \
  || score "the detached task kept running" 0 "$task_detail"

if [ "$task_running" -eq 1 ]; then
  say "re-attaching to $detached_task"
  (
    # Offer the command until the session answers rather than once after a fixed
    # wait: a busy host can take longer than the attach handshake to reach the
    # guest, and a single early write is then a flake, not a finding.
    attempts=0
    while [ "$attempts" -lt 15 ]; do
      printf '%s\r' "$reattach_command"
      sleep 2
      attempts=$((attempts + 1))
      grep -aq "$reattach_marker" "$detach_dir/attach.stdout.log" 2>/dev/null && break
    done
    grep -aq 'cang: detached' "$detach_dir/attach.stdout.log" 2>/dev/null && exit 0
    sleep 1
    printf '\x1c\x1c'
    sleep 2
  ) | timeout 180 script -q -e -c "$cang_bin attach $detached_task" \
    "$detach_dir/attach.typescript.log" > "$detach_dir/attach.stdout.log" 2> "$detach_dir/attach.stderr.log"
  reattach_status=$?
  echo "reattach_exit=$reattach_status" >> "$out_dir/report.txt"
  [ "$reattach_status" -eq 0 ] \
    && score "cang attach reaches the detached session" 1 "exit $reattach_status" \
    || score "cang attach reaches the detached session" 0 "exit $reattach_status (see $detach_dir/attach.stdout.log)"
  grep -aq "$reattach_marker" "$detach_dir/attach.stdout.log" \
    && score "the re-attached session runs a command" 1 \
    || score "the re-attached session runs a command" 0 "no marker from $reattach_marker"
  # The reattach must repaint the screen it never saw, not resume on a blank
  # terminal: the pump sends the cached screen as the session's first frame.
  # The marker below was printed by the *detached* launch, so its presence in
  # this client's own output can only come from that repaint.
  grep -aq "$detach_marker" "$detach_dir/attach.stdout.log" \
    && score "the re-attached client is repainted from the detached screen" 1 \
    || score "the re-attached client is repainted from the detached screen" 0 "no $detach_marker in the reattached client's output"
  grep -aq 'cang: detached' "$detach_dir/attach.stdout.log" \
    && score "the re-attached client detaches cleanly" 1 \
    || score "the re-attached client detaches cleanly" 0 "no 'cang: detached' in its output"
  if "$cang_bin" kill "$detached_task" > "$detach_dir/kill.stdout.log" 2>&1; then
    score "cang kill reaps the detached task" 1
  else
    score "cang kill reaps the detached task" 0 "see $detach_dir/kill.stdout.log"
  fi
else
  for name in "cang attach reaches the detached session" \
              "the re-attached session runs a command" \
              "the re-attached client detaches cleanly" \
              "cang kill reaps the detached task"; do
    score "$name" 0 "skipped: the detached task was not running"
  done
fi
[ -n "$detached_task" ] && "$cang_bin" kill "$detached_task" >/dev/null 2>&1

say "report: $out_dir/report.txt"
if [ "$fail" -ne 0 ]; then
  echo "SMOKE FAILED ($fail checks)" >&2
  exit 1
fi
echo "SMOKE PASSED"

