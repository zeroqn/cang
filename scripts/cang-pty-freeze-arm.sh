#!/usr/bin/env bash
# Live diagnostic arm for a frozen interactive PTY (map `pty-on-console`).
#
# The failure this exists for: a TUI session stops forwarding - no output, no
# echo - and nothing survives to say why. The pump is the only thing that serves
# both directions, so a dead, a parked and a spinning pump all look the same from
# the host, and a host-side stall (the CLI's stdout queue, a stopped terminal)
# looks the same again.
#
# This arm boots one guest, drives a full-screen repaint storm through the PTY,
# and while it runs it keeps three clocks apart:
#
#   1. the **host output clock** - the pty's typescript growing, i.e. bytes that
#      reached the caller's terminal;
#   2. the **guest pump clock** - `frames`, `bytes` and `age_ms` in
#      `<task>/*/status/pty-port.status`, which the pump writes on every state
#      change and every 2 s while it forwards nothing;
#   3. the **host thread clock** - `comm`/`wchan` for the worker's threads and the
#      CLI, sampled while the storm is running.
#
# A stall is reported with all three, because each one names a different owner:
# output frozen while `age_ms` advances (the pump has forwarded nothing for a
# while) is the host lane; `age_ms` frozen too is a pump that stopped running;
# output frozen with threads parked in `futex_do_wait`/`pipe_read` names the hop.
#
# Evidence kept: the preserved task directory, `samples.tsv` (one row per sample),
# `dump/` (a status file and a thread census from the stall, if one happened) and
# `report.txt`.
set -uo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cang_bin="${CANG_BIN:-}"
guest_init="${CANG_GUEST_INIT:-}"
out_dir=""
seconds=150
stall_seconds=8
arm_after=15
typescript_keep=$((4 * 1024 * 1024))
apps=4
burst_frames=40
quiet_seconds=0.05
probe_ms=500

# The alphabet excludes `H` and `J`: every repaint row ends with a cursor-position
# escape (`ESC[<row>;1H`) and the alternate-screen preamble carries a `J`, so those
# two letters appear in the storm and are counted as echoes. (The first version
# used all 26 and matched the storm 2,513 times against 163 probes; a second
# version's tap still let `J` through.) The payload is checked against this
# alphabet further down, so a letter the storm emits fails the arm instead of
# quietly skewing every reading.
probe_alphabet=ABCDEFGIKLMNOPQRSTUVWXYZ
probe_sleep=0.3
scx_arg=""
extra_args=()
schedstat=0
tui=0
tui_mode=raw
probe_mode=letter
payload_script=""
probe_name="schedstat.tsv"
launch_cwd=""
free_bytes_min=1610612736
stopped_low_disk=0
keep_task=0
rows=40
cols=120
dry_run=0

die() { echo "FATAL: $*" >&2; exit 1; }
say() { echo "== $*"; }

usage() {
  cat <<'USAGE'
Usage: cang-pty-freeze-arm.sh [OPTIONS]

Boot one guest, storm a full-screen repaint through the console-port PTY, and
sample the host output rate, the guest pump's status file and the host threads
until the run ends or the output stalls.

Options:
  --cang PATH           cang binary (default: $CANG_BIN or ./result/bin/cang)
  --guest-init PATH     cang-guest-init from the same tree (default: beside the
                        binary, or ./result-musl/bin/cang-guest-init)
  --seconds N           how long to storm (default 150)
  --apps N              concurrent full-screen writers on the one tty (default 4)
  --burst-frames N      frames written back to back per burst (default 40)
  --quiet DURATION      quiet between bursts, e.g. 0.05 (default 0.05)
  --launch-arg ARG      pass one more argument straight to `cang` (repeatable),
                        e.g. `--launch-arg --pty=trace` to enable the host
                        terminal trace in the launch cwd
  --scx on|off          pass `--scx` to the launch (default: the launch's own
                        default, which starts `scx_bpfland` in the guest)
  --tui-mode raw|cooked  the reader's tty mode (default raw: `-icanon -echo min 1
                        time 0`). `cooked` leaves the line discipline alone, so the
                        tUI echoes and delivers a line at a time - test with the
                        other mode to see whether raw mode is the trigger or a
                        reader's existence is.
  --payload-script FILE run FILE as the workload instead of a generated one (it
                        is copied into the launch cwd and run as `bash
                        /workspace/<name>`). A script file keeps the payload out
                        of shell-quoting layers, which is the only sane way to
                        run something like `tmux` with several panes.
  --tui interactive     run a TUI-shaped workload instead of the writer storm: a
                        full-screen app that puts the tty in raw mode, reads one
                        key and repaints, and repaints on an idle tick. This is
                        the pattern the reported freeze had and the writer storm
                        never exercises - input driving output - and it renders
                        the typed key, so the keystroke probe still works with
                        echo off.
  --schedstat on|off    sample per-thread runnable-vs-running time inside the
                        guest into <cwd>/<probe-name> (default off). The guest
                        writes it through /workspace, so the host reads it after
                        the run: it separates "the pump lost CPU" from "the
                        writers produced less".
  --launch-cwd DIR      where to launch from, i.e. what /workspace is (default
                        <out-dir>/ws, kept empty so the probe file is isolated)
  --probe-name NAME     the probe's file name in /workspace (default
                        schedstat.tsv)
  --probe-mode letter|ids
                        letter (default) types one letter from an alphabet the storm
                        never emits; `ids` types a unique 4-digit id and expects the
                        workload to echo it as `@<id>`. `ids` is lock-step: one probe,
                        one echo, matched by id - the only mode that survives a
                        workload printing letters of its own (tmux, a prompt, `top`).
  --probe-ms N          keystroke round-trip probe interval (default 500; 0 off)
  --stall-seconds N     output frozen this long counts as a stall (default 8)
  --min-free-bytes N    refuse to start below this much free space, because the
                        launch's task rootfs is a snapshot of several GiB and the
                        capture grows fast (default 1610612736). A refusal exits 2
                        and writes `preflight=low-disk`, never a scored line: an
                        abort is not a measured failure.
  --arm-after N         seconds of storm before a stall can be scored (default
                        15). The guest's first frames arrive in a burst and then
                        pause while the payload starts, which fired the detector
                        at +2 s on ten healthy 1.7 GB boots.
  --typescript-keep BYTES
                        how much of the captured output to keep as evidence
                        (its tail, default 4194304); the storm writes gigabytes,
                        so the capture is deleted at the end and only the tail
                        is kept - and kept in full if a stall happened
  --keep-task           keep the preserved task directory even when no stall
                        happened (it is a rootfs snapshot, several GiB)
  --rows N --cols N     PTY size the storm repaints (default 40x120)
  --out-dir DIR         artifacts (default: a fresh directory under $TMPDIR)
  --dry-run             print what it would run and exit
  -h, --help            this text

Scores (report.txt):
  output advances        the typescript grew while the storm ran
  pump status advances   the pump's own counters/age moved (it is alive)
  no stall               no `--stall-seconds` window with output frozen
A stall is not a failure of this arm - it is the finding, and the dump names
which of the three clocks stopped.
USAGE
}

while [ $# -gt 0 ]; do
  case "$1" in
    --cang) cang_bin="$2"; shift 2 ;;
    --guest-init) guest_init="$2"; shift 2 ;;
    --seconds) seconds="$2"; shift 2 ;;
    --apps) apps="$2"; shift 2 ;;
    --burst-frames) burst_frames="$2"; shift 2 ;;
    --quiet) quiet_seconds="$2"; shift 2 ;;
    --scx) scx_arg="--scx=$2"; shift 2 ;;
    --launch-arg) extra_args+=("$2"); shift 2 ;;
    --schedstat) [ "$2" = on ] && schedstat=1 || schedstat=0; shift 2 ;;
    --tui) [ "$2" = interactive ] && tui=1 || tui=0; shift 2 ;;
    --tui-mode) tui_mode="$2"; shift 2 ;;
    --payload-script) payload_script="$2"; shift 2 ;;
    --probe-name) probe_name="$2"; shift 2 ;;
    --launch-cwd) launch_cwd="$2"; shift 2 ;;
    --probe-mode) probe_mode="$2"; shift 2 ;;
    --probe-ms) probe_ms="$2"; probe_sleep=$(printf '%d.%03d' $((probe_ms / 1000)) $((probe_ms % 1000))); shift 2 ;;
    --stall-seconds) stall_seconds="$2"; shift 2 ;;
    --arm-after) arm_after="$2"; shift 2 ;;
    --min-free-bytes) free_bytes_min="$2"; shift 2 ;;
    --typescript-keep) typescript_keep="$2"; shift 2 ;;
    --keep-task) keep_task=1; shift ;;
    --rows) rows="$2"; shift 2 ;;
    --cols) cols="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    --dry-run) dry_run=1; shift ;;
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
  out_dir="$(mktemp -d "${TMPDIR:-/tmp}/cang-pty-freeze.XXXXXX")"
fi
mkdir -p "$out_dir/dump" || die "cannot create $out_dir"

# The storm is `--apps` concurrent full-screen writers on **one** tty - the shape a
# multiplexer presents to the session: several panes repainting into the single
# stream the pump serves, each in bursts with quiet between them, so the pump sees
# contention and idle-to-burst transitions rather than one smooth flood. Each frame
# is one pre-expanded buffer written by a shell builtin, so the payload is not the
# bottleneck it is meant to expose.
#
# One tty and N writers is deliberate: the pump serves one stream either way, and
# this is the wire-level ground truth of several TUIs on one session, without a
# multiplexer's own painting policy hiding the bursts.
#
# Two shapes inside the payload are load-bearing and are why it carries no comments
# of its own: every row ends with a newline (a repaint with no newlines at all is
# one gigabyte-long "line" to any line-oriented reader, which made the first echo
# tap run out of memory), and each app writes `--burst-frames` frames back to back
# and then sleeps (a TUI repaints when something changes and is silent in between,
# and the transition is where a lost wake-up shows).
#
# The payload must not emit a single letter of the probe alphabet, which is checked
# below; that is why its explanatory text lives here and not inside the heredoc.
payload="$(cat <<'PAYLOAD'
stty rows __ROWS__ cols __COLS__ 2>/dev/null
printf '\033[?1049h\033[2J'
row="$(printf '%__COLS__s' '' | tr ' ' '#')"
repaint=""
i=1
while [ "$i" -le __ROWS__ ]; do
  repaint+=$'\033'"[${i};1H"$row$'\n'
  i=$((i + 1))
done
# A TUI-shaped workload: one full-screen app that behaves like a real one on the
# wire. It puts the tty in raw mode (no line-discipline echo, as any editor does),
# reads ONE key and repaints the whole screen with it, and repaints again on an
# idle tick. That is the pattern the reported freeze had - input driving output -
# and the writer storm never exercises it, because a storm never reads stdin.
#
# It renders the typed key into its own screen, which is how the keystroke probe
# survives `-echo`: the host's tap sees the letter the app drew, not an echo the
# kernel no longer produces.
draw() {
  printf '\033[H%s\rKEYS %s FRAMES %s\r\033[J' "$repaint" "$seen" "$n"
}
tui() {
  # The mode is a knob because the *trigger* of the input defect is unknown: a
  # cooked reader echoes and lines, a raw one does neither - and if the difference
  # is the mode rather than "a reader exists at all", that is where the answer is.
  stty __STTY__ 2>/dev/null
  printf '\033[?1049h\033[2J'
  seen=0
  n=0
  while :; do
    # Exactly one `K<letter>` marker per delivered key, and nothing else in the
    # stream that carries a probe letter: the repaint is escapes, `#`, digits and
    # newlines only. The first version rendered the last key into every frame, so
    # each repaint re-emitted a probe letter and the tap counted 4 685 "echoes"
    # for 305 probes - the arm's keystroke quantiles were then measuring its own
    # ambiguity, not a round trip.
    if read -rsn1 -t 0.25 k; then
      printf 'K%s' "$k"
      seen=$((seen + 1))
    fi
    n=$((n + 1))
    draw
    sleep 0.05
  done
}
app() {
  while :; do
    n=0
    while [ "$n" -lt __BURST__ ]; do
      printf '%s' "$repaint"
      n=$((n + 1))
    done
    sleep __QUIET__
  done
}
# Which threads decide a byte's fate: PID 1's own thread runs the session pump
# loop (coalesce, frame, write the port), and the two spawned threads do the PTY
# reads and host input. The writers are the payload. Runtime and runnable-wait are
# per thread, so this says *who lost the CPU* rather than only that bytes fell.
probe() {
  out="/workspace/__PROBE_FILE__"
  : > "$out"
  t0=$(date +%s)
  while :; do
    s=$(( $(date +%s) - t0 ))
    # The pump is NOT PID 1 in this guest: PID 1 is libkrun's `init.krun`, and the
    # session that forwards frames lives in the cang-guest-init process below it.
    # So sample by *name* across every task, not by a fixed pid - the first version
    # of this probe read /proc/1 and reported 540 ms of runtime for the whole run
    # while the pump was busy in another process.
    for d in /proc/[0-9]*/task/[0-9]*; do
      [ -r "$d/schedstat" ] || continue
      c=$(tr -d '\n' < "$d/comm" 2>/dev/null)
      case "$c" in
        cang-*|session-pty*|init.krun|kworker*) ;;
        *) continue ;;
      esac
      # schedstat says runnable-vs-running; `state` and `wchan` say *where a parked
      # thread is parked*, which is the only way to tell "the pump is waiting on the
      # pty input queue" from "the bytes never arrived".
      printf '%s\tpump\t%s:%s\t%s\t%s\t%s\n' "$s" "$c" "${d#/proc/}" \
        "$(cat "$d/schedstat" 2>/dev/null)" \
        "$(awk '{print $3}' "$d/stat" 2>/dev/null)" \
        "$(cat "$d/wchan" 2>/dev/null)" >> "$out"
    done
    # `writers` holds "pid:label" - pid FIRST, because `${spec%%:*}` takes the
    # head, and reading /proc/1/schedstat for every writer was what the first
    # version of this probe did (it reported the pump's own numbers for each app).
    for spec in $writers; do
      tid=${spec%%:*}
      [ -r "/proc/$tid/schedstat" ] || continue
      printf '%s\twriter\t%s\t%s\n' "$s" "${spec#*:}" "$(cat "/proc/$tid/schedstat" 2>/dev/null)" >> "$out"
    done
    awk '/^cpu /{busy=0; for(i=2;i<=8;i++) busy+=$i; idle=$5+$6;
         printf "%s\tcpu\tguest\t%s\t%s\n", '"$s"', busy, idle}' /proc/stat >> "$out"
    # A freeze has several possible owners, and two of them leave no trace on the
    # schedstat rows at all: a task blocked in reclaim (not runnable, so no
    # run_delay) and a guest under pressure it created itself. PSI and vmstat are
    # what separate "starved of CPU" from "waiting on memory".
    for r in cpu memory io; do
      [ -r "/proc/pressure/$r" ] || continue
      printf '%s\tpsi\t%s\t%s\n' "$s" "$r" \
        "$(head -1 "/proc/pressure/$r" 2>/dev/null | tr ' ' '_')" >> "$out"
    done
    printf '%s\tvmstat\tguest\t%s\n' "$s" \
      "$(awk '$1=="allocstall"||$1=="pgscan_direct"||$1=="pgscan_kswapd"||$1=="pswpout"||$1=="pgmajfault"{printf "%s=%s_", $1, $2}' /proc/vmstat 2>/dev/null)" >> "$out"
    if [ -r /sys/block/zram0/mm_stat ]; then
      printf '%s\tzram\tguest\t%s\n' "$s" "$(cat /sys/block/zram0/mm_stat 2>/dev/null | tr ' ' '_')" >> "$out"
    fi
    sleep 1
  done
}
writers=""
if [ "__TUI__" = yes ]; then
  # The probe must run in TUI mode too: without it a TUI boot yields no per-thread
  # rows, which is exactly the evidence an input-lane question needs (and its
  # absence went unnoticed for two boots).
  __PROBE_START__
  tui
else
  app_no=1
  while [ "$app_no" -le __APPS__ ]; do
    app &
    writers="$writers $!:app$app_no"
    app_no=$((app_no + 1))
  done
  __PROBE_START__
  wait
fi
PAYLOAD
)"
if [ -n "$payload_script" ]; then
  [ -f "$payload_script" ] || die "no payload script at $payload_script"
  if [ "$schedstat" -eq 1 ]; then
    payload="bash -c \"bash /workspace/__probe.sh /workspace/$probe_name >/dev/null 2>&1 & exec bash /workspace/$(basename "$payload_script")\""
  else
    payload="bash /workspace/$(basename "$payload_script")"
  fi
fi
payload="${payload//__ROWS__/$rows}"
payload="${payload//__COLS__/$cols}"
payload="${payload//__APPS__/$apps}"
# `yes`/`no`, never empty: an empty substitution leaves `[ -n "$" ]`, which is
# TRUE because a bare `$` is a one-character literal - so every "storm" boot in a
# session where the TUI block existed silently ran the TUI instead (frame counts
# fell to ~2 KB and the run read 19 KB/s; five boots were spent before it was
# noticed).
if [ "$tui_mode" = cooked ]; then
  payload="${payload//__STTY__/}"
else
  payload="${payload//__STTY__/-icanon -echo min 1 time 0}"
fi
payload="${payload//__TUI__/$([ "$tui" -eq 1 ] && echo yes || echo no)}"
payload="${payload//__PROBE_FILE__/$probe_name}"
# `&` in a `${var//pattern/replacement}` expansion means "the matched text" (as in
# sed), so a bare `... &` replacement re-inserts the placeholder it was meant to
# remove - and even routing it through a variable does not help, because the
# *expanded value* is scanned afterwards (measured: `${y//A/$v}` with `v=&` leaves
# every `A` in place). `\&` in the replacement is the literal ampersand.
if [ "$schedstat" -eq 1 ]; then
  payload="${payload//__PROBE_START__/probe >/dev/null 2>\&1 \&}"
else
  payload="${payload//__PROBE_START__/:}"
fi
payload="${payload//__BURST__/$burst_frames}"
payload="${payload//__QUIET__/$quiet_seconds}"

# A payload syntax error is a launch that boots, serves, and prints nothing - the
# first multi-app run did exactly that and cost a boot. Check it here instead.
printf '%s' "$payload" | bash -n || die "the storm payload does not parse"
if [ -n "$payload_script" ]; then
  # A script payload is a whole workload, so the structural rules that protect the
  # generated storm (`only $repaint reaches the tty`, one marker per key) do not
  # apply. What does still apply is disjointness: the script must not print probe
  # letters, or every keystroke reading is polluted by its own output. That cannot
  # be checked statically (its code is not its output), so the run warns instead
  # when the lost ratio looks like a collision.
  : # documented in --payload-script's help
else
# The check is about the bytes the storm *emits*, not the text of its code: the
# probe's shell keywords are never printed, and testing the whole payload for the
# probe alphabet fails on them for no reason. What reaches the tty is `$repaint`
# (escapes, digits, `#`, newlines) and the alternate-screen preamble, so those are
# what must not contain a probe letter - a frame carrying one would be counted as
# a keystroke echo.
storm_frame="$(printf '%*s' "$cols" '' | tr ' ' '#')"$'\033'"[$rows;1H"
storm_letters="$(printf '%s' "$storm_frame"$'\033[?1049h\033[2J' | grep -o "[${probe_alphabet}]" | sort -u | tr -d '\n')"
[ -n "$storm_letters" ] \
  && die "the storm frame emits probe letters (${storm_letters}): pick another alphabet"
# And the storm's only stdout write must be that frame, or some other line could
# carry a letter: exactly one `printf '%s' "$repaint"`, and the probe's own prints
# all go to its file.
[ "$(printf '%s' "$payload" | grep -c "printf '%s' \"\$repaint\"")" -eq 1 ] \
  || die "the storm payload must print only \$repaint to the tty"
[ "$(printf '%s' "$payload" | grep -c 'printf .*>> \"\$out\"')" -ge 1 ] \
  || die "the probe's reports must be written to its file, never the tty"
fi

say "cang:       $cang_bin"
say "guest-init: $guest_init"
say "out-dir:    $out_dir"
say "storm:      ${apps} apps x ${burst_frames} frames (${rows}x${cols}), quiet ${quiet_seconds}s, ${seconds}s, stall after ${stall_seconds}s frozen"
say "probes:     one keystroke round trip every ${probe_ms}ms (host clock, both ends)"

launch=("$cang_bin" --root --preserve-debug --log-level debug)
[ -n "$scx_arg" ] && launch+=("$scx_arg")
for a in "${extra_args[@]}"; do launch+=("$a"); done
launch+=(--guest-init "$guest_init" -- bash -lc "$payload")
if [ "$dry_run" -eq 1 ]; then
  printf 'launch:  %q ' "${launch[@]}"; echo
  echo "sample:  typescript size + pty-port.status + /proc threads every 500 ms"
  exit 0
fi

# A leftover launch from an earlier arm would make the census ambiguous.
for stale in $("$cang_bin" ps 2>/dev/null | awk 'NR>1 {print $1}'); do
  "$cang_bin" kill "$stale" >/dev/null 2>&1
done
sleep 1

now_ms() { echo $(( $(date +%s%N) / 1000000 )); }
typescript="$out_dir/launch.typescript"
stdout_log="$out_dir/launch.stdout.log"
stderr_log="$out_dir/launch.stderr.log"

# The launch's cwd *is* the guest's /workspace, and the guest writes its probe
# there. An empty directory keeps that file from landing in the caller's tree.
[ -n "$launch_cwd" ] || launch_cwd="$out_dir/ws"
mkdir -p "$launch_cwd" || die "cannot create $launch_cwd"
rm -f "$launch_cwd/$probe_name"
if [ -n "$payload_script" ]; then
  cp "$payload_script" "$launch_cwd/$(basename "$payload_script")" \
    || die "cannot copy the payload script into $launch_cwd"
  if [ "$schedstat" -eq 1 ]; then
    # The generated payload carries the probe inline; a script payload has to be
    # given it separately, or the arm reports `schedstat=missing` and every
    # per-thread question goes unanswered (which is what happened to the concurrent
    # and split-writers arms).
    cat > "$launch_cwd/__probe.sh" <<'PROBE_SCRIPT'
#!/bin/bash
# The guest-side probe, standalone: used when the workload is a payload script (the
# generated payload carries its own copy inline). Same fields: per-thread schedstat,
# state, wchan, plus the guest's PSI/vmstat/zram - which is what separates CPU
# starvation from reclaim from "the thread is running, just slowly".
out="$1"
: > "$out"
t0=$(date +%s)
while :; do
  s=$(( $(date +%s) - t0 ))
  for d in /proc/[0-9]*/task/[0-9]*; do
    [ -r "$d/schedstat" ] || continue
    c=$(tr -d '\n' < "$d/comm" 2>/dev/null)
    case "$c" in
      cang-*|session-pty*|init.krun|kworker*) ;;
      *) continue ;;
    esac
    printf '%s\tpump\t%s:%s\t%s\t%s\t%s\n' "$s" "$c" "${d#/proc/}" \
      "$(cat "$d/schedstat" 2>/dev/null)" \
      "$(awk '{print $3}' "$d/stat" 2>/dev/null)" \
      "$(cat "$d/wchan" 2>/dev/null)" >> "$out"
  done
  for r in cpu memory io; do
    [ -r "/proc/pressure/$r" ] || continue
    printf '%s\tpsi\t%s\t%s\n' "$s" "$r" "$(head -1 "/proc/pressure/$r" | tr ' ' '_')" >> "$out"
  done
  printf '%s\tvmstat\tguest\t%s\n' "$s" \
    "$(awk '$1=="allocstall"||$1=="pgscan_direct"||$1=="pgscan_kswapd"||$1=="pswpout"||$1=="pgmajfault"{printf "%s=%s_", $1, $2}' /proc/vmstat 2>/dev/null)" >> "$out"
  sleep 1
done
PROBE_SCRIPT
    chmod +x "$launch_cwd/__probe.sh"
  fi
fi

# Refuse before anything is spent: a launched boot creates a multi-GiB rootfs
# snapshot and starts a VM whose RAM is not free, so running out of room later
# leaves both the mess and the ambiguity. Checked here, before the launch, and
# again in the loop as a safety net.
free_now=$(df -B1 --output=avail "$out_dir" 2>/dev/null | tail -1 | tr -d ' ')
if [ -n "${free_now:-}" ] && [ "$free_now" -lt "$free_bytes_min" ]; then
  : > "$out_dir/report.txt"
  {
    echo "preflight=low-disk"
    echo "free_bytes=$free_now"
    echo "free_bytes_min=$free_bytes_min"
    echo "cang=$cang_bin"
    echo "guest_init=$guest_init"
  } >> "$out_dir/report.txt"
  say "preflight refused: $((free_now / 1048576)) MiB free on $out_dir, need $((free_bytes_min / 1048576)) MiB"
  say "nothing was launched and nothing was measured"
  exit 2
fi

# The pty's stdin is a FIFO, so the arm can type into the session while the storm
# runs: the keystroke probe has to travel the whole path (CLI stdin -> frames ->
# relay -> port -> pump -> PTY -> line discipline echo -> back again) for the round
# trip to mean anything, and both ends are read on *this* clock.
mkfifo "$out_dir/stdin.fifo" || die "cannot create the stdin fifo"
: > "$out_dir/probes.tsv"

# `stty` on the *host* pty first: the worker sizes the guest PTY from it, so the
# storm's repaint geometry is the one the port and the client both see.
#
# cang's own tracing is redirected *off* the pty deliberately: with `--log-level
# debug` it keeps writing to stderr, and a typescript that carries it would keep
# growing while the PTY stream is frozen - the stall this arm looks for would be
# masked by the log of looking for it.
launch_command="stty rows $rows cols $cols 2>/dev/null; $(printf '%q ' "${launch[@]}") 2>$(printf '%q' "$stderr_log")"
# `script`'s own stdout is the same bytes as the typescript, so it goes to
# /dev/null: one copy of a multi-gigabyte stream is enough.
# `script` writes the capture itself (the output clock, proven over several runs);
# one perl filter beside it timestamps probe echoes as they stream past. One
# process on a stream, not `tee | grep | while read`: that pipeline died silently
# mid-run and left the capture frozen while the guest kept forwarding.
# Exported, not prefixed: in `VAR=x a | b` the assignment reaches `a` only, and the
# filter is the other side of the pipe.
tap_pl="$out_dir/tap.pl"
cat > "$tap_pl" <<'TAP'
#!/usr/bin/perl
# Timestamp every probe-echo byte as it streams past on stdin.
#
# One process, fixed-size reads, no line semantics: a repaint burst has no
# newlines, so anything line-oriented meets a gigabyte-long "line" (that is what
# made the first tap run out of memory). A probe is a single byte from the arm's
# alphabet, which the storm never emits - the arm proves that before launching.
use strict;
use warnings;
use Time::HiRes qw(time);

$| = 1;
my $class = $ENV{PROBE_CLASS} or die "PROBE_CLASS is not set\n";
my $re = qr/$class/;

while (read(STDIN, my $buf, 65536)) {
    while ($buf =~ /($re)/g) {
        # letter mode matches `K<letter>` and reports the letter; ids mode reports
        # the 4-digit id it matched, so the host can join on it exactly.
        my $v = $1;
        # The match carries its marker (`@<id>` or `K<letter>`): drop one leading
        # non-digit so ids stay 4 digits and letters stay one byte.
        $v = substr($v, 1) if $v =~ /^[^0-9]/;
        printf "%s\t%d\n", $v, int(time() * 1000);
    }
}
TAP
# The tap is on the measurement path, so it is proved before a boot is spent: a
# stream with three probes must produce exactly three lines.
if [ "$probe_mode" = ids ]; then
  tap_input='xx@0001yy@0002zz@0003'
  tap_class='@[0-9][0-9][0-9][0-9]'
else
  tap_input='KAxxKBxxKC'
  tap_class="K[${probe_alphabet}]"
fi
tap_check="$(printf '%s' "$tap_input" | PROBE_CLASS="$tap_class" perl "$tap_pl" 2>/dev/null | wc -l)"
[ "$tap_check" -eq 3 ] || die "the echo tap is broken (3 test bytes produced ${tap_check} lines)"

# `K<letter>`: the marker makes the match unambiguous, because the storm's frame has
# no `K` in it and a probe letter only ever appears behind one.
if [ "$probe_mode" = ids ]; then
  export PROBE_CLASS='@[0-9][0-9][0-9][0-9]'
else
  export PROBE_CLASS="K[${probe_alphabet}]"
fi
(
  cd "$launch_cwd" || exit 1
  timeout "$((seconds + 60))" script -q -e -c "$launch_command" "$typescript" \
    < "$out_dir/stdin.fifo" 2> "$out_dir/script.stderr.log" \
    | perl "$tap_pl" >> "$out_dir/echoes.tsv"
) &
launch_pid=$!
# Held open so the pty never sees EOF on its stdin, which the CLI would read as a
# closed terminal rather than a quiet one.
exec 9> "$out_dir/stdin.fifo"

# The keystroke probe: one fixed-width token per probe. It travels the whole path
# (CLI stdin -> frames -> relay -> port -> pump -> PTY -> line-discipline echo ->
# back), so `written -> seen` on this one clock is the real interactive round trip,
# with no guest/host skew to correct for.
# A probe is ONE byte, cycling A..Z. A multi-byte token cannot be matched reliably
# here: six concurrent writers interleave their output with the line discipline's
# echo, so `Z0018Z` can arrive as `Z0`, a frame, `018Z` and be scored as a lost
# keystroke when every byte of it came back. One byte has nothing to tear, and the
# alphabet is letters the payload never emits (it writes escapes, digits, `#` and
# newlines), so a match is the echo and not the storm.

probe_token() {
  if [ "$probe_mode" = ids ]; then
    # Lock-step: a unique 4-digit id per keystroke. The payload echoes `@<id>`, so a
    # match is that probe and only that probe - there is no "is this letter the
    # payload's own output?" question left, which is what made every earlier reading
    # ambiguous. Ids cycle at 10000, far beyond any run's probe count.
    printf '%04d' "$(( $1 % 10000 ))"
  else
    printf '%s' "${probe_alphabet:$(( $1 % ${#probe_alphabet} )):1}"
  fi
}

# The typist only types: it records when each token went in and nothing else.
# Measuring the echo by re-reading the capture would measure the reader - a scan
# that falls behind a 13 MB/s stream reports its own lag as latency (the first
# version of this arm did exactly that: p50 91 ms, p95 3.6 s, all of it harness).
start_typist() {
  (
    local seq=0 token
    while [ ! -f "$out_dir/probes.stop" ]; do
      token="$(probe_token "$seq")"
      printf '%s\t%s\t%s\n' "$seq" "$token" "$(now_ms)" >> "$out_dir/probes.tsv"
      printf '%s' "$token" >&9
      seq=$((seq + 1))
      sleep "$probe_sleep"
    done
  ) &
  typist_pid=$!
}

find_task_dir() {
  local log task_id tasks_root
  for log in "$stdout_log" "$stderr_log"; do
    task_id="$(sed 's/\x1b\[[0-9;]*m//g' "$log" 2>/dev/null \
      | grep -o 'task_id[^"]*"[^"]*"' | head -1 | sed 's/.*"\(.*\)"/\1/')"
    tasks_root="$(grep -ao '/[^ "]*/tasks/' "$log" 2>/dev/null | head -1)"
    if [ -n "$task_id" ] && [ -n "$tasks_root" ]; then
      echo "${tasks_root%/}/$task_id"
      return 0
    fi
  done
  return 1
}

status_path() {
  local task="$1" candidate
  for candidate in "$task/rootfs-btrfs-snapshot/status/pty-port.status" \
                   "$task/prepared-root/status/pty-port.status"; do
    [ -f "$candidate" ] && echo "$candidate" && return 0
  done
  return 1
}

# One pass over the status body: five `awk` forks per sample would put the
# sampler's own cost into the intervals it is supposed to be measuring.
status_fields() {
  awk -F= '$1 == "pump" || $1 == "frames" || $1 == "bytes" || $1 == "age_ms" || $1 == "stalls" {v[$1] = $2}
           END {printf "%s %s %s %s %s", v["pump"], v["frames"], v["bytes"], v["age_ms"], v["stalls"]}' \
    "$1" 2>/dev/null
}

# The threads that carry this path, host side: the worker's console port threads
# and the relay, and the CLI's attach threads. Workers are named in `ps` so the
# census does not depend on the task directory appearing first.
worker_pids() { pgrep -f 'libkrun-vm-worker-enter' 2>/dev/null; }
cli_pids() { pgrep -f "cang --root --preserve-debug" 2>/dev/null; }

census() {
  local pid tid
  for pid in $(worker_pids) $(cli_pids); do
    echo "-- pid $pid ($(tr '\0' ' ' < "/proc/$pid/cmdline" | cut -c1-70))"
    for tid in "/proc/$pid"/task/*; do
      printf '   %-8s %-26s %s\n' "$(basename "$tid")" \
        "$(cat "$tid/comm" 2>/dev/null)" "$(cat "$tid/wchan" 2>/dev/null)"
    done
  done
}

samples="$out_dir/samples.tsv"
printf 't_ms\ttypescript_bytes\tstatus_pump\tstatus_frames\tstatus_bytes\tstatus_age_ms\tstatus_stalls\n' > "$samples"

typist_pid=""
[ "$probe_ms" -gt 0 ] && start_typist

say "storming (evidence in $out_dir)"
started=$(now_ms)
deadline=$((started + seconds * 1000))
last_size=-1
last_growth=$started
stalled_at=""
armed=0
first_output_at=0
task=""
pump_state=""
pump_frames=""
task_gap_reported=0
while :; do
  now=$(now_ms)
  [ "$now" -ge "$deadline" ] && break
  if [ -z "$task" ]; then
    task="$(find_task_dir || true)"
    if [ -z "$task" ] && [ "$task_gap_reported" -eq 0 ] && [ $((now - started)) -gt 40000 ]; then
      task_gap_reported=1
      echo "note: no task_id line after 40 s; sampling threads only" >&2
    fi
  fi
  # The typescript is the output clock, not a transcript: it grows by tens of
  # megabytes a second, and it is NOT truncated here because `script` keeps its own
  # file offset and would refill the file as a sparse hole at that offset, which
  # reads back as instant growth of a size nobody wrote. It is deleted at the end
  # (only its tail is kept), and the free-space guard below stops the run before
  # the disk is at risk.
  size=$(stat -c %s "$typescript" 2>/dev/null || echo 0)
  free_now=$(df -B1 --output=avail "$out_dir" 2>/dev/null | tail -1 | tr -d ' ')
  if [ -n "${free_now:-}" ] && [ "$free_now" -lt "$free_bytes_min" ]; then
    say "stopping early: only $((free_now / 1048576)) MiB free on $out_dir"
    stopped_low_disk=1
    break
  fi
  sp="$(status_path "${task:-/nonexistent}" || true)"
  if [ -n "$sp" ]; then
    read -r pump_state pump_frames pump_bytes pump_age pump_stalls <<<"$(status_fields "$sp")"
  else
    pump_state=""; pump_frames=""; pump_bytes=""; pump_age=""; pump_stalls=""
  fi
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
    "$((now - started))" "$size" "${pump_state:--}" "${pump_frames:--}" \
    "${pump_bytes:--}" "${pump_age:--}" "${pump_stalls:--}" >> "$samples"

  if [ "$size" -ne "$last_size" ]; then
    last_size="$size"
    last_growth="$now"
    # The detector is armed by the first output: before that the guest is still
    # booting, and "nothing has grown" is the launch, not a stall.
    if [ "$size" -gt 0 ] && [ "$armed" -eq 0 ]; then
      armed=1
      first_output_at=$now
    fi
  elif [ "$armed" -eq 1 ] && [ -z "$stalled_at" ] \
       && [ $(((now - started) / 1000)) -ge "$arm_after" ] \
       && [ $(((now - last_growth) / 1000)) -ge "$stall_seconds" ]; then
    stalled_at="$((now - started))"
    say "STALL at +${stalled_at}ms: the typescript has not grown for ${stall_seconds}s"
    {
      echo "t_ms=$stalled_at"
      echo "typescript_bytes=$size"
      [ -n "$sp" ] && { echo "--- $sp"; cat "$sp"; }
      echo "--- threads"
      census
      echo "--- guest liveness on another channel (the exec vsock port, not the PTY)"
      # The decisive question when the PTY goes quiet: is the guest still there? A
      # command that answers here proves the VM is running and only the session's
      # terminal path is stuck; a timeout means the guest itself is wedged.
      handle="$(grep -ao 'cang-[0-9]\{6,\}' "$stderr_log" 2>/dev/null | head -1)"
      if [ -n "$handle" ]; then
        timeout 20 "$cang_bin" exec "$handle" -- sh -c 'echo GUEST-ALIVE; cat /proc/uptime' 2>&1 \
          | tail -5 || echo "GUEST-EXEC-FAILED (rc=$?)"
      else
        echo "no task handle in the launch log"
      fi
      # The guest's own account *at the stall*, captured while it is stalled: PSI,
      # reclaim counters, zram and every thread's run_delay from the last second.
      # Copied rather than read later because the file keeps growing and the rows
      # that matter are the ones around this instant.
      if [ "$schedstat" -eq 1 ] && [ -s "$launch_cwd/$probe_name" ]; then
        echo "--- guest probe at the stall (last 12 rows)"
        tail -12 "$launch_cwd/$probe_name"
        cp "$launch_cwd/$probe_name" "$out_dir/dump/probe-at-$stalled_at.tsv" 2>/dev/null
      fi
      echo "--- kernel lines worth reading (sched_ext, oops, errors)"
      # The guest's kernel messages land in the helper's stderr (the console port
      # carries them), and a scheduling stall says so there: `sched_ext: ...
      # disabled (runnable task stall)`. Cheap, and it names the cause this arm
      # otherwise has to infer.
      grep -a 'sched_ext\|Oops\|BUG:\|Call Trace\|panic\|ERROR init_or_kernel' \
        "${task:-/nonexistent}/helper.stderr.log" 2>/dev/null | tail -10
      echo "--- guest scheduling state"
      grep -a 'bpfland\|sched_ext\|scx' "${task:-/nonexistent}"/rootfs-btrfs-snapshot/status/*.status \
        "${task:-/nonexistent}"/prepared-root/status/*.status 2>/dev/null | tail -10
      echo "--- last 20 status lines from the launch log"
      grep -a 'pty-port\|console-port\|relay' "$stderr_log" 2>/dev/null | tail -20
    } > "$out_dir/dump/stall-$stalled_at.txt" 2>&1
  fi
  # The census forks per thread, so it runs *beside* the sampler rather than
  # inside it: an inline census was a 4.5 s blind window every cycle, which is
  # wider than the stalls this arm is looking for.
  if [ $(((now - started) % 5000)) -lt 250 ]; then
    ( echo "t_ms=$((now - started))"; census ) >> "$out_dir/dump/threads.txt" 2>&1 &
  fi
  sleep 0.25
done

final=$(now_ms)
final_size=$(stat -c %s "$typescript" 2>/dev/null || echo 0)
: > "$out_dir/probes.stop"
if [ -n "$typist_pid" ]; then
  sleep 1
  kill "$typist_pid" 2>/dev/null
  wait "$typist_pid" 2>/dev/null
fi
kill "$launch_pid" 2>/dev/null
wait "$launch_pid" 2>/dev/null
# A launch killed through `timeout` still tears its VM down; anything left over is
# a stray this arm must not hand to the next one.
sleep 2
strays=$(pgrep -fc 'cang internal libkrun-vm-worker-enter' 2>/dev/null || true)
[ "${strays:-0}" -gt 0 ] && pkill -f 'cang internal libkrun-vm-worker-enter' 2>/dev/null

if [ "$stopped_low_disk" -eq 1 ]; then
  # An abort before the storm is a preflight refusal, not evidence about the path:
  # scoring it produced three "FAIL" lines for a run that never sampled anything,
  # which read like a launch defect. Exit 2, one named cause, no scores.
  : > "$out_dir/report.txt"
  {
    echo "preflight=low-disk"
    echo "free_bytes_min=$free_bytes_min"
    echo "cang=$cang_bin"
    echo "guest_init=$guest_init"
  } >> "$out_dir/report.txt"
  say "preflight refused: under ${free_bytes_min} bytes free; nothing was measured"
  exit 2
fi

fail=0
scored() {
  if [ "$2" -eq 1 ]; then
    echo "PASS $1 (${3:-})" | tee -a "$out_dir/report.txt"
  else
    echo "FAIL $1 (${3:-})" | tee -a "$out_dir/report.txt"
    fail=$((fail + 1))
  fi
}
: > "$out_dir/report.txt"
{
  echo "cang=$cang_bin"
  echo "guest_init=$guest_init"
  echo "task=${task:-<unknown>}"
  echo "storm_seconds=$seconds stall_seconds=$stall_seconds rows=$rows cols=$cols"
  echo "typescript_bytes=$final_size elapsed_ms=$((final - started))"
  # Two independent clocks: the host's own byte count (this file) and the pump's
  # `bytes`. They measure the same payload from opposite ends, so a large gap is a
  # harness or lane problem - reported, not scored, because a stalled lane is
  # exactly the case where they are expected to differ.
  if [ -n "${pump_bytes:-}" ] && [ "${pump_bytes:-0}" -gt 0 ]; then
    echo "pump_bytes=$pump_bytes host_bytes=$final_size ratio_x100=$(( final_size * 100 / pump_bytes ))"
  fi
} >> "$out_dir/report.txt"

# A repaint storm of this shape moves far more than this when the path is healthy:
# a frame is ~5 KiB, so 20 KiB is a handful of frames, not a pass on near-silence.
if [ "$final_size" -gt 20480 ]; then
  scored "output advances" 1 "$final_size bytes"
else
  scored "output advances" 0 "$final_size bytes (too little output to score the path)"
fi
# The pump's own account of the storm: it forwarded frames, and one heartbeat ago
# it was still fresh. A pump that never forwarded anything, or whose counters the
# host could not read, is a status channel failure rather than a silent session.
if [ -n "${pump_frames:-}" ] && [ "${pump_frames:-0}" -gt 0 ]; then
  scored "pump status advances" 1 "pump=$pump_state frames=$pump_frames bytes=${pump_bytes:-?} age_ms=${pump_age:-?}"
else
  scored "pump status advances" 0 "pump=${pump_state:-<missing>} frames=${pump_frames:-<none>}"
fi
# Keystroke round trips, host clock at both ends. A TUI session dies in the
# interaction, not in the byte rate: this is the number a freeze is felt as.
probe_summary=""
if [ "$probe_ms" -gt 0 ] && [ -s "$out_dir/probes.tsv" ]; then
  # Join the two files the pipeline produced: when each token went in, and when its
  # echo came back. A token with no echo is lost (the lane dropped it, or the run
  # ended before it returned).
  if [ "$probe_mode" = ids ]; then
    # Lock-step join: a probe's id must appear in the echoes after it was typed and
    # within the window. No ordering assumptions, no stray-tolerance - one id, one
    # echo, so a match cannot be the workload's own output.
    probe_summary="$(awk -F'\t' -v ready_at="$(( first_output_at + 1000 ))" -v window=5000 \
        -v first_output_at="$first_output_at" '
      NR == FNR { pt[$1 + 0] = $3 + 0; pid[$1 + 0] = $2; np = $1 + 0; next }
      { ea[$1] = $2 + 0 }
      END {
        for (j = 0; j <= np; j++) {
          if (!(j in pt)) continue
          t = ea[pid[j]]
          if (t == 0) { lost++; continue }
          rtt = t - pt[j]
          if (rtt < 0 || rtt > window) { lost++; continue }
          if (ready_at > 0 && pt[j] < ready_at) { pre_ready++; continue }
          v[++n] = rtt
          if (rtt > worst) { worst = rtt; worst_at = pt[j] }
        }
        if (n == 0) { printf "probes=0 lost=%d pre_ready=%d", lost + 0, pre_ready + 0; exit }
        for (i = 2; i <= n; i++) { key = v[i]; j = i - 1
          while (j > 0 && v[j] > key) { v[j + 1] = v[j]; j-- } v[j + 1] = key }
        p50 = v[int((n * 50 + 99) / 100)]
        p95 = v[int((n * 95 + 99) / 100)]
        printf "probes=%d lost=%d pre_ready=%d p50_ms=%d p95_ms=%d max_ms=%d max_at_s=%d", \
          n, lost + 0, pre_ready + 0, p50, p95, v[n], first_output_at ? int((worst_at - first_output_at) / 1000) : -1
      }' "$out_dir/probes.tsv" "$out_dir/echoes.tsv")"
  else
  probe_summary="$(awk -F'\t' -v ready_at="$(( first_output_at + 1000 ))" -v window=5000 \
      -v first_output_at="$first_output_at" '
    # probes: seq, letter, sent_ms      echoes: letter, seen_ms (arrival order)
    # The letters cycle, so matching walks both lists in order and tolerates one
    # stray arrival; a probe whose letter is not the next arrival is a loss.
    NR == FNR { pn[++np] = $1 + 0; pl[np] = $2; pt[np] = $3 + 0; next }
    { ea[++na] = $1; et[na] = $2 + 0 }
    END {
      # Probes typed before the session became ready are queued by the launch and
      # answered together when it does (a clean linear ramp: every one of them
      # returns at the same instant). That is the launch, not the interactive path,
      # so those are counted separately (`pre_ready`) and kept out of the quantiles.
      # A match must arrive after its probe was typed and within the probe window.
      # Without the window the letters repeat every 24 probes, so one misalignment
      # matches an echo from the previous cycle and reports a *negative* round trip
      # (observed: -12.9 s, exactly one cycle). Arrivals older than the window can
      # never match a later probe either, so they are dropped as they are passed.
      i = 1
      for (j = 1; j <= np; j++) {
        while (i <= na && et[i] < pt[j]) i++
        matched = 0
        for (k = i; k <= na && k <= i + 1; k++) {
          if (ea[k] == pl[j] && et[k] - pt[j] <= window) { matched = k; break }
        }
        if (!matched) { lost++; continue }
        rtt = et[matched] - pt[j]
        i = matched + 1
        if (ready_at > 0 && pt[j] < ready_at) { pre_ready++; continue }
        v[++n] = rtt
      }
      if (n == 0) { printf "probes=0 lost=%d pre_ready=%d", lost + 0, pre_ready + 0; exit }
      for (i = 2; i <= n; i++) { key = v[i]; j = i - 1
        while (j > 0 && v[j] > key) { v[j + 1] = v[j]; j-- } v[j + 1] = key }
      p50 = v[int((n * 50 + 99) / 100)]
      p95 = v[int((n * 95 + 99) / 100)]
      printf "probes=%d lost=%d pre_ready=%d p50_ms=%d p95_ms=%d max_ms=%d", n, lost + 0, pre_ready + 0, p50, p95, v[n]
    }' "$out_dir/probes.tsv" "$out_dir/echoes.tsv")"
  fi
  echo "keystroke_round_trip $probe_summary" >> "$out_dir/report.txt"
  answered="$(printf '%s' "$probe_summary" | sed -n 's/.*probes=\([0-9]*\).*/\1/p')"
  lost="$(printf '%s' "$probe_summary" | sed -n 's/.*lost=\([0-9]*\).*/\1/p')"
  # Zero answered is a failure, not a pass: an arm that never got a keystroke back
  # has measured nothing about the input lane. Up to two losses are the matcher's
  # own floor (the probe alphabet repeats every 24 keystrokes, note 17 §8), so they
  # are tolerated rather than scored as a dropped keystroke.
  if [ "${answered:-0}" -gt 0 ] && [ "${lost:-99}" -le 2 ]; then
    scored "keystrokes answered during the storm" 1 "$probe_summary"
  else
    scored "keystrokes answered during the storm" 0 "$probe_summary"
  fi
fi

if [ -z "$stalled_at" ] && [ "$armed" -eq 1 ]; then
  scored "no stall" 1 "the storm never froze the output"
elif [ "$armed" -eq 0 ]; then
  scored "no stall" 0 "no output ever arrived, so a stall cannot be scored"
else
  scored "no stall" 0 "stalled at +${stalled_at}ms; see $out_dir/dump/stall-$stalled_at.txt"
fi

# The preserved task directory is a rootfs snapshot - several GiB - so it is kept
# only when it is evidence. A stall keeps it; a clean run keeps the status body
# and the thread census, which are the small parts.
# The guest wrote its probe through /workspace, so it is a host file already. A
# missing probe is reported, never scored as "no contention": an empty file and a
# lost file mean opposite things.
if [ "$schedstat" -eq 1 ]; then
  if [ -s "$launch_cwd/$probe_name" ]; then
    cp "$launch_cwd/$probe_name" "$out_dir/$probe_name" 2>/dev/null
    echo "schedstat_rows=$(wc -l < "$out_dir/$probe_name") path=$out_dir/$probe_name" \
      >> "$out_dir/report.txt"
  else
    echo "schedstat=missing (the guest wrote no probe to /workspace/$probe_name)" \
      >> "$out_dir/report.txt"
  fi
fi

# The capture is gigabytes; its tail is the evidence. A stall keeps the whole
# thing (it is the sequence that froze), otherwise only the last bytes survive and
# the rest goes back to the disk.
if [ -f "$typescript" ]; then
  tail -c "$typescript_keep" "$typescript" > "$out_dir/typescript.tail" 2>/dev/null
  kept=$(( $(stat -c %s "$out_dir/typescript.tail" 2>/dev/null || echo 0) ))
  if [ -z "$stalled_at" ]; then
    rm -f "$typescript"
    echo "capture_deleted=1 tail_bytes=$kept" >> "$out_dir/report.txt"
  else
    echo "capture_kept=$typescript tail_bytes=$kept" >> "$out_dir/report.txt"
  fi
fi

if [ -n "$task" ] && [ -d "$task" ]; then
  if [ -n "$sp" ] && [ -f "$sp" ]; then
    cp "$sp" "$out_dir/status.final.txt" 2>/dev/null
  fi
  if [ -z "$stalled_at" ] && [ "$keep_task" -eq 0 ]; then
    { chmod -R u+rwX "$task" 2>/dev/null; rm -rf "$task" 2>/dev/null; } \
      || podman unshare rm -rf "$task" 2>/dev/null
    if [ -d "$task" ]; then
      echo "note: could not reclaim the preserved task directory: $task" | tee -a "$out_dir/report.txt"
    else
      echo "reclaimed the preserved task directory (no stall to keep it for)" >> "$out_dir/report.txt"
    fi
  else
    say "task dir kept as evidence: $task"
  fi
fi

say "report: $out_dir/report.txt"
say "samples: $samples"
[ -n "$task" ] && say "task dir (preserved): $task"
exit "$fail"
