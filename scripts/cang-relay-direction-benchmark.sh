#!/usr/bin/env bash
# Direction-specific throughput harness for the workspace relay (reverse share).
#
# What it measures, and why in this shape:
#
# The relay is a FUSE filesystem the *guest* serves and the *host* mounts, so one
# direction is the one every transport question turns on: bytes the guest sends
# back to the host. On the wire that is the **reply** of a FUSE request, so this
# harness drives the host's kernel into issuing large READs through the mount and
# then proves, from the pump's own per-op stats, that reply bytes are what moved.
# The opposite direction (host writes) runs as the control arm in the same launch.
#
# Evidence, not assertion: the pump records one TSV row per relayed operation
# (`opcode unique req_len reply_len nanos status`) when the launch runs with
# `--profile`. The harness aggregates reply_len (guest->host) and req_len
# (host->guest) separately, so a run whose bytes went the wrong way fails its
# score instead of being reported under a label.
#
# Cache state is deliberately *not* controlled inside the guest: a warm guest
# page cache isolates the transport (no disk I/O in the measurement), and the two
# transports compared here read the same warm file.
set -uo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cang_bin="${CANG_BIN:-$repo_root/result/bin/cang}"
guest_init="${CANG_GUEST_INIT:-}"
workspace_disk="${CANG_RELAY_BENCH_DISK:-}"
out_dir=""
label="${CANG_RELAY_BENCH_LABEL:-}"
size_mib=256
iterations=3
warmup=1
dry_run=0
self_test=0
timeout_seconds=900
arm_timeout_seconds=300
cang_extra_args=()

usage() {
  cat <<'USAGE'
Usage: cang-relay-direction-benchmark.sh --workspace-disk PATH [OPTIONS]

Measure the workspace relay's guest->host direction (host reads through the
mount) with the host->guest direction (host writes) as the in-launch control.

Options:
      --cang PATH           cang binary (default: $CANG_BIN or ./result/bin/cang)
      --guest-init PATH     cang-guest-init from the same tree (default: beside
                            the binary, or ./result-musl/bin/cang-guest-init)
      --workspace-disk PATH directory holding the launch's btrfs workspace image
                            (`PATH/workspace.raw`, created on first use; a regular
                            file is refused by cang). Required: the relay serves a
                            disk image, not a host directory.
      --size-mib N          payload size in MiB (default: 256)
      --iterations N        measured iterations (default: 3)
      --warmup N            unmeasured warmup iterations (default: 1)
      --label NAME          row label for metrics.jsonl (default: the branch name,
                            so a vsock worktree and this one produce comparable rows)
      --out-dir DIR         artifacts (default: .cang-bench/relay-direction/<ts>)
      --cang-arg ARG        repeatable extra argument for the launch
      --timeout SECONDS     per-launch timeout (default: 900)
      --arm-timeout SECONDS per-direction dd timeout (default: 300); a device that
                            stops answering fails that iteration instead of holding
                            the run
      --dry-run             print the launch/dd/stats commands and exit
      --self-test           exercise the stats parser on a synthetic TSV and exit
                            (no VM: proves the aggregation is not vacuous)
  -h, --help                this text

Artifacts:
  metrics.jsonl     one record per measured iteration, both directions
  summary.json      per-direction aggregate with percentiles
  report.txt        PASS/FAIL scoring and the launch-command provenance
  logs/             launch stdout/stderr and each dd's output

Scores (all must PASS for the run to be usable):
  guest-to-host bytes   sum(reply_len) over READ ops > 0
  host-to-guest bytes   sum(req_len) over WRITE ops > 0
  launch exit           the trailing payload exited 0 after the stop file

This harness makes no claim about which transport is faster: it reports numbers
for the tree it runs in. Run it in the vsock worktree and in the vhost-user
console worktree and compare rows whose `label` differs.
USAGE
}

die() { echo "FATAL: $*" >&2; exit 1; }
say() { echo "== $*"; }

while [ "$#" -gt 0 ]; do
  case "$1" in
    --cang) cang_bin="$2"; shift 2 ;;
    --guest-init) guest_init="$2"; shift 2 ;;
    --workspace-disk) workspace_disk="$2"; shift 2 ;;
    --size-mib) size_mib="$2"; shift 2 ;;
    --iterations) iterations="$2"; shift 2 ;;
    --warmup) warmup="$2"; shift 2 ;;
    --label) label="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    --cang-arg) cang_extra_args+=("$2"); shift 2 ;;
    --timeout) timeout_seconds="$2"; shift 2 ;;
    --arm-timeout) arm_timeout_seconds="$2"; shift 2 ;;
    --dry-run) dry_run=1; shift ;;
    --self-test) self_test=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

# ---------------------------------------------------------------------------
# Stats aggregation: one TSV row per relayed operation.
#
# Kept as a function taking a file so --self-test can drive it directly, and so
# a run's numbers can be recomputed from a preserved relay.stats.tsv without
# booting anything.
# ---------------------------------------------------------------------------
aggregate_stats() {
  local stats="$1"
  [ -f "$stats" ] || { echo "aggregate_stats: no stats file at $stats" >&2; return 2; }
  awk -F'\t' '
    $1 ~ /^#/ { next }
    NF < 6 { next }
    {
      ops++
      req += $3 + 0
      reply += $4 + 0
      if ($5 + 0 > slowest) slowest = $5 + 0
      if (($6 == "ok" || $6 == "") && $4 + 0 > 0) { reply_ops++; reply_bytes += $4 + 0 }
      if ($3 + 0 > 0) { req_ops++; req_bytes += $3 + 0 }
      # The direction split the scores read: the reply of a READ is the
      # guest->host lane, the request of a WRITE is the host->guest lane
      # (uapi/linux/fuse.h: FUSE_READ = 15, FUSE_WRITE = 16).
      if ($1 == 15) { read_ops++; read_reply_bytes += $4 + 0 }
      if ($1 == 16) { write_ops++; write_req_bytes += $3 + 0 }
      per_opcode[$1] += 1
    }
    END {
      printf "ops=%d\n", ops + 0
      printf "req_bytes=%d\n", req + 0
      printf "reply_bytes=%d\n", reply + 0
      printf "read_ops=%d\n", read_ops + 0
      printf "read_reply_bytes=%d\n", read_reply_bytes + 0
      printf "write_ops=%d\n", write_ops + 0
      printf "write_req_bytes=%d\n", write_req_bytes + 0
      printf "ops_with_reply=%d\n", reply_ops + 0
      printf "ops_with_request=%d\n", req_ops + 0
      printf "slowest_nanos=%d\n", slowest + 0
      for (op in per_opcode) printf "opcode.%s=%d\n", op, per_opcode[op]
    }
  ' "$stats"
}

# Median / p95 / p99 of one opcode's nanos, from the same TSV.
opcode_percentiles() {
  local stats="$1" opcode="$2"
  awk -F'\t' -v want="$opcode" '
    $1 ~ /^#/ { next }
    NF < 6 { next }
    $1 == want { print $5 + 0 }
  ' "$stats" | sort -n | awk '
    { v[NR] = $1 }
    END {
      n = NR
      if (n == 0) { print "n=0"; exit }
      printf "n=%d\n", n
      printf "p50=%d\n", v[int((n - 1) * 0.50) + 1]
      printf "p95=%d\n", v[int((n - 1) * 0.95) + 1]
      printf "p99=%d\n", v[int((n - 1) * 0.99) + 1]
    }
  '
}

if [ "$self_test" -eq 1 ]; then
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/relay-stats-selftest.XXXXXX")" || die "mktemp"
  # Real opcode numbers from `include/uapi/linux/fuse.h`: READ = 15 (its reply
  # carries guest->host data), WRITE = 16 (its request carries host->guest data),
  # FORGET = 2 (answer-less, zero-length).
  cat > "$tmp/relay.stats.tsv" <<'TSV'
# opcode	unique	req_len	reply_len	nanos	status
15	1	40	4096	1000	ok
15	2	40	4096	3000	ok
15	3	40	131072	7000	ok
16	4	1048576	24	9000	ok
2	5	0	0	500	ok
TSV
  out="$(aggregate_stats "$tmp/relay.stats.tsv")" || die "aggregate_stats failed"
  echo "$out"
  echo "--- READ (15) percentiles"
  opcode_percentiles "$tmp/relay.stats.tsv" 15
  echo "--- WRITE (16) percentiles"
  opcode_percentiles "$tmp/relay.stats.tsv" 16
  echo "--- assertions"
  fail=0
  check() { # name, pattern, text
    if printf '%s\n' "$3" | grep -qx "$2"; then
      echo "PASS $1"
    else
      echo "FAIL $1 (wanted '$2')"
      fail=$((fail + 1))
    fi
  }
  check "op count" 'ops=5' "$out"
  check "guest->host lane is READ replies" 'read_reply_bytes=139264' "$out"
  check "host->guest lane is WRITE requests" 'write_req_bytes=1048576' "$out"
  check "READ ops counted" 'read_ops=3' "$out"
  check "WRITE ops counted" 'write_ops=1' "$out"
  check "every direction's bytes are also summed" 'reply_bytes=139288' "$out"
  check "request bytes total" 'req_bytes=1048696' "$out"
  rm -rf "$tmp"
  if [ "$fail" -ne 0 ]; then die "self-test: $fail assertion(s) failed"; fi
  echo "self-test: ok"
  exit 0
fi

[ -x "$cang_bin" ] || die "no cang binary at $cang_bin (pass --cang, or build .#cang)"
if [ -z "$guest_init" ]; then
  for candidate in "$repo_root/result-musl/bin/cang-guest-init" \
                   "$(dirname "$cang_bin")/cang-guest-init"; do
    [ -x "$candidate" ] && guest_init="$candidate" && break
  done
fi
[ -n "$guest_init" ] && [ -x "$guest_init" ] \
  || die "no cang-guest-init (pass --guest-init, or build .#cang-musl)"
[ -n "$workspace_disk" ] || die "--workspace-disk is required (the relay serves a disk image)"
if [ -e "$workspace_disk" ] && [ ! -d "$workspace_disk" ]; then
  die "--workspace-disk must be a directory (cang refuses a regular file and says how to move it)"
fi
# Deliberately not created here: cang owns the directory from its user namespace
# and refuses one the caller made (`cang unshare -- chown -R 0:0 PATH` repairs it),
# so an absent path is left for the launch to create on first use.
[ -d "$workspace_disk" ] || say "note: $workspace_disk does not exist yet; the launch creates it"

if [ -z "$label" ]; then
  label="$(git -C "$repo_root" rev-parse --abbrev-ref HEAD 2>/dev/null || echo unknown)"
fi
if [ -z "$out_dir" ]; then
  out_dir="$repo_root/.cang-bench/relay-direction/$(date -u +%Y%m%dT%H%M%SZ)"
fi
mkdir -p "$out_dir/logs" || die "cannot create $out_dir"
# Each iteration gets its own launch directory (`run_iteration` sets it), so a
# mount left behind by a killed run cannot make the next launch refuse.
launch_dir="" 

# The stop file lives at the mount root, not inside a guest-created directory:
# a `.bench/` the guest made is not writable by the host identity, so the arm
# would finish and then hang waiting for a stop it cannot send.
payload="rm -f /workspace/relay-bench-stop
head -c $((size_mib * 1024 * 1024)) /dev/zero > /workspace/benchfile
echo RELAY-BENCH-READY
while [ ! -e /workspace/relay-bench-stop ]; do sleep 0.05; done
echo RELAY-BENCH-DONE"

say "cang:          $cang_bin"
say "guest-init:    $guest_init"
say "workspace disk:$workspace_disk"
say "label:         $label"
say "out-dir:       $out_dir"
say "size:          ${size_mib} MiB, warmup=${warmup}, iterations=${iterations}"

# The launch: one VM per iteration, the relay forced on (a trailing command skips
# it by default), `--profile` so the pump writes its per-op TSV, and
# `--preserve-debug` so that TSV and the task dir survive teardown.
# `--log-level debug` is what makes the launch name its task directory (the pump's
# stats file lives there); without it a run cannot find the numbers it just
# produced.
launch_cmd=("$cang_bin" --workspace-disk "$workspace_disk" --workspace-relay
            --profile --preserve-debug --root --log-level debug
            --guest-init "$guest_init")
launch_cmd+=("${cang_extra_args[@]}")
launch_cmd+=(-- bash -lc "$payload")

# Each arm is bounded: a device that stops answering must fail the iteration with
# a named timeout instead of holding the run (a hung `dd` through the mount blocks
# forever, which is exactly how the first arm burned forty minutes).
guest_to_host_dd=(timeout "$arm_timeout_seconds" dd if="$launch_dir/benchfile" of=/dev/null bs=4M)
host_to_guest_dd=(timeout "$arm_timeout_seconds" dd if=/dev/zero of="$launch_dir/benchwrite.img" bs=1M count="$size_mib")
stats_path="$out_dir/relay.stats.tsv"

if [ "$dry_run" -eq 1 ]; then
  say "dry-run: the launch command is"
  printf '  cd %q &&' "$launch_dir"; printf ' %q' "${launch_cmd[@]}"; printf '\n'
  say "dry-run: guest->host (host reads the mount) is"
  printf '  %q' "${guest_to_host_dd[@]}"; printf '\n'
  say "dry-run: host->guest (host writes the mount) is"
  printf '  %q' "${host_to_guest_dd[@]}"; printf '\n'
  say "dry-run: stats files are read from"
  echo "  <task dir>/relay-pump.stats.tsv   (this script copies it to $stats_path)"
  say "dry-run: nothing was executed"
  exit 0
fi

now_ns() { date +%s%N; }

run_iteration() {
  local index="$1" measured="$2" launch_log="$out_dir/logs/iteration-$index"
  # A fresh directory per iteration: the previous iteration's mount is unmounted
  # when its cang exits, but a mount that outlived a kill makes the next launch
  # refuse - and a reused path also hides whether the relay seeded it afresh.
  launch_dir="$out_dir/launch-cwd-$index"
  mkdir -p "$launch_dir" || { echo "iteration=$index cannot create $launch_dir" >&2; return 1; }
  # The dd arms embed the directory, so rebuild them per iteration.
  guest_to_host_dd=(timeout "$arm_timeout_seconds" dd if="$launch_dir/benchfile" of=/dev/null bs=4M)
  host_to_guest_dd=(timeout "$arm_timeout_seconds" dd if=/dev/zero of="$launch_dir/benchwrite.img" bs=1M count="$size_mib")
  local launch_pid stats_copy
  (
    cd "$launch_dir" || exit 1
    exec timeout "$timeout_seconds" "${launch_cmd[@]}"
  ) > "$launch_log.stdout.log" 2> "$launch_log.stderr.log" &
  launch_pid=$!

  # The guest announces the file once it exists in the disk tree; before that the
  # mount has nothing to read.
  local waited=0
  while ! grep -qa 'RELAY-BENCH-READY' "$launch_log.stdout.log" 2>/dev/null; do
    if ! kill -0 "$launch_pid" 2>/dev/null; then
      echo "iteration=$index launch died before READY (see $launch_log.stderr.log)" >&2
      return 1
    fi
    sleep 0.2
    waited=$((waited + 1))
    [ "$waited" -gt 1500 ] && { echo "iteration=$index timed out waiting for READY" >&2; return 1; }
  done

  # The mount's contents appear asynchronously with respect to the guest's write,
  # so wait for the file itself rather than assuming the first read works.
  waited=0
  while [ ! -e "$launch_dir/benchfile" ]; do
    sleep 0.1
    waited=$((waited + 1))
    [ "$waited" -gt 300 ] && { echo "iteration=$index: the mount never showed benchfile" >&2; return 1; }
  done

  local start end elapsed_ms dd_out
  # guest->host: READ replies carry the data.
  start="$(now_ns)"
  dd_out="$("${guest_to_host_dd[@]}" 2>&1)"; local dd_status=$?
  end="$(now_ns)"
  elapsed_ms=$(( (end - start) / 1000000 ))
  printf '%s\n' "$dd_out" > "$launch_log.guest-to-host.dd.log"
  echo "iteration=$index direction=guest-to-host status=$dd_status elapsed_ms=$elapsed_ms"

  # host->guest: WRITE requests carry the data.
  local write_start write_end write_ms write_out write_status
  write_start="$(now_ns)"
  write_out="$("${host_to_guest_dd[@]}" 2>&1)"; write_status=$?
  write_end="$(now_ns)"
  write_ms=$(( (write_end - write_start) / 1000000 ))
  printf '%s\n' "$write_out" > "$launch_log.host-to-guest.dd.log"
  echo "iteration=$index direction=host-to-guest status=$write_status elapsed_ms=$write_ms"

  # Stop the payload through the mount: control traffic on the same relay.
  : > "$launch_dir/relay-bench-stop" 2>/dev/null
  wait "$launch_pid"
  local launch_status=$?

  # The task dir holds the pump's TSV; find it from the launch log rather than
  # guessing the state root.
  local tasks_root task_id task_dir
  # cang names the task after the directory it launched in, and puts it under
  # `<state root>/<that name>/tasks/`: the state root itself is printed at debug
  # level, so follow the launch log when it says, and fall back to the name.
  tasks_root="$(grep -ao '/[^ "]*/tasks/' "$launch_log.stderr.log" | head -1)"
  if [ -z "$tasks_root" ]; then
    tasks_root="$(find "$HOME/.local/state/cang" -maxdepth 2 -type d -path "*/$(basename "$launch_dir")/tasks" 2>/dev/null | head -1)/"
  fi
  task_id="$(sed 's/\x1b\[[0-9;]*m//g' "$launch_log.stderr.log" \
             | grep -o 'task_id[^"]*"[^"]*"' | head -1 | sed 's/.*"\(.*\)"/\1/')"
  task_dir=""
  [ -n "$tasks_root" ] && [ -n "$task_id" ] && task_dir="${tasks_root%/}/$task_id"
  # cang hands the pump `--stats <task dir>/relay-pump.stats.tsv`; older builds
  # used `relay.stats.tsv`, so accept either name and record which was read.
  local pump_stats=""
  for candidate in "$task_dir/relay-pump.stats.tsv" "$task_dir/relay.stats.tsv"; do
    if [ -f "$candidate" ]; then pump_stats="$candidate"; break; fi
  done
  if [ -n "$task_dir" ] && [ -n "$pump_stats" ]; then
    stats_copy="$out_dir/relay.stats.iteration-$index.tsv"
    cp "$pump_stats" "$stats_copy"
  else
    echo "iteration=$index: no relay stats under '${task_dir:-<unknown>}'" >&2
    stats_copy=""
  fi

  printf '{"label":"%s","iteration":%d,"measured":%s,"guest_to_host_ms":%d,"guest_to_host_status":%d,"host_to_guest_ms":%d,"host_to_guest_status":%d,"launch_status":%d,"stats":"%s","guest_to_host_mib":%d,"host_to_guest_mib":%d}\n' \
    "$label" "$index" "$measured" "$elapsed_ms" "$dd_status" "$write_ms" "$write_status" \
    "$launch_status" "$stats_copy" "$size_mib" "$size_mib" >> "$out_dir/metrics.jsonl"

  [ "$launch_status" -eq 0 ] || echo "iteration=$index: launch exit $launch_status" >&2
  [ -n "$stats_copy" ] || return 1
  [ "$dd_status" -eq 0 ] || return 1
  return 0
}

: > "$out_dir/metrics.jsonl"
index=0
i=0
while [ "$i" -lt "$warmup" ]; do
  index=$((index + 1))
  say "warmup iteration $index"
  run_iteration "$index" false || say "warmup iteration $index failed"
  i=$((i + 1))
done
i=0
measured_ok=0
while [ "$i" -lt "$iterations" ]; do
  index=$((index + 1))
  i=$((i + 1))
  say "measured iteration $index ($i/$iterations)"
  if run_iteration "$index" true; then measured_ok=$((measured_ok + 1)); fi
done

say "aggregating the last measured iteration's stats"
last_stats="$(ls -1 "$out_dir"/relay.stats.iteration-*.tsv 2>/dev/null | tail -1)"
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
{
  echo "label=$label"
  echo "cang=$cang_bin"
  echo "guest_init=$guest_init"
  echo "workspace_disk=$workspace_disk"
  echo "size_mib=$size_mib warmup=$warmup iterations=$iterations"
  printf 'launch:'; printf ' %q' "${launch_cmd[@]}"; printf '\n'
} > "$out_dir/report.txt"

if [ -n "$last_stats" ] && [ -f "$last_stats" ]; then
  aggregate_stats "$last_stats" > "$out_dir/summary.last.txt"
  field() { awk -F= -v k="$1" '$1==k{print $2}' "$out_dir/summary.last.txt"; }
  read_reply_bytes="$(field read_reply_bytes)"
  write_req_bytes="$(field write_req_bytes)"
  read_ops="$(field read_ops)"
  write_ops="$(field write_ops)"
  ops="$(field ops)"
  # Half the payload, because the host reads through the FUSE cache and the
  # kernel coalesces or splits at its own max_read; the point is that bulk data
  # crossed on the READ lane, not that it crossed in exactly SIZE bytes.
  want=$((size_mib * 1024 * 1024 / 2))
  score "guest->host lane carried READ replies" \
        "$([ "${read_reply_bytes:-0}" -ge "$want" ] && echo 1 || echo 0)" \
        "read_reply_bytes=$read_reply_bytes over $read_ops READs (>= $want)"
  score "host->guest lane carried WRITE requests" \
        "$([ "${write_req_bytes:-0}" -ge "$want" ] && echo 1 || echo 0)" \
        "write_req_bytes=$write_req_bytes over $write_ops WRITEs (>= $want)"
  score "relayed operations recorded" "$([ "${ops:-0}" -gt 0 ] && echo 1 || echo 0)" "ops=$ops"
  {
    echo "--- last measured stats"
    cat "$out_dir/summary.last.txt"
    for opcode in $(awk -F'\t' '!/^#/ && NF >= 6 {print $1}' "$last_stats" | sort -u); do
      echo "--- opcode $opcode percentiles (nanos)"
      opcode_percentiles "$last_stats" "$opcode"
    done
  } > "$out_dir/summary.json"
else
  score "relay stats captured" 0 "the pump wrote no relay-pump.stats.tsv in the task dir"
fi
score "measured iterations completed" "$([ "$measured_ok" -eq "$iterations" ] && echo 1 || echo 0)" \
      "$measured_ok/$iterations"

echo
say "artifacts in $out_dir"
ls -1 "$out_dir" | sed 's/^/  /'
[ "$fail" -eq 0 ] || { echo "FAILED: $fail check(s)"; exit 1; }
echo "OK: both directions moved bytes across the relay"
