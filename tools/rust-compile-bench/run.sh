#!/usr/bin/env bash
# rust-compile-bench: three-arm rustc build benchmark for cang's /workspace.
#
#   arm host            the same tree built natively on the host (the floor no
#                       tuning can beat), with the devshell's toolchain
#   arm guest-virtiofs   the tree built inside a cang guest as /workspace, so
#                       every source read and target write crosses virtio-fs
#   arm guest-local      the tree copied to the guest's virtio-blk container
#                       disk and built there: the VM without virtio-fs
#
# guest-virtiofs / guest-local is the virtio-fs penalty; host / guest-local is
# the VM penalty no virtio-fs change can touch.
#
# Usage: run.sh [--arms host,guest-virtiofs,guest-local] [--runs N]
#               [--workload synthetic|cang] [--rebuild-workload] [--bench-root DIR]
#
# Artifacts under $BENCH_ROOT (default /home/dev/cang-bench):
#   workload-<kind>/   the tree: `synthetic` (gen-workload.sh) or `cang`
#                      (a copy of this repo at HEAD, submodule trees included)
#   <arm>/             that arm's private copy (rebuilt per arm, never reused)
#   toolchain/         virglrenderer + static krun-init, mounted at /cang-toolchain
#   logs/              one log per run, plus a per-thread CPU capture per guest run
#   summary.tsv        one row per completed run (appended)
#
# Result protocol: every arm writes `bench-result-<tag>.txt` with a unique tag
# into the shared workspace and the harness reads BENCH_MS from it. The harness
# does not scrape the guest command's stdout for it: the arm needs a structured
# record per run, and a file in the workspace survives an arm whose cang CLI is
# killed early.
#
#   --interleave       run every arm once, then again, ... (run N of each arm
#                      before run N+1 of any) instead of all of one arm's runs
#                      first. On a host whose guest arms drift between windows this
#                      is the difference between a median and a snapshot: a single
#                      arm's three runs can span 18% by themselves, so spread the
#                      arms across the same window and compare medians.
#
#   --report           print the ratio table for the recorded runs and exit
#
# Env: CANG (default <repo>/result/bin/cang), IMAGE, BENCH_ROOT, RUNS, WORKLOAD,
#      LEAVES/MODULES/LINES (synthetic size), JOBS (default 26 = a cang guest's
#      vcpu count on a 28-CPU host), GUEST_TIMEOUT (default 3000 s),
#      TOOLCHAIN_DIR (default <bench-root>/toolchain: virglrenderer + krun-init
#      the guest cang-workload arm resolves its dependencies from).
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
bench_root=${BENCH_ROOT:-/home/dev/cang-bench}
cang=${CANG:-$repo/result/bin/cang}
image=${IMAGE:-ghcr.io/zeroqn/cang:latest}
runs=${RUNS:-2}
jobs=${JOBS:-26}
guest_timeout=${GUEST_TIMEOUT:-3000}
linger=${LINGER:-10}
workload_kind=${WORKLOAD:-synthetic}
arms=host,guest-virtiofs,guest-local
rebuild_workload=0
report=0
interleave=0

while [ $# -gt 0 ]; do
    case $1 in
        --arms) arms=$2; shift 2 ;;
        --arms=*) arms=${1#*=}; shift ;;
        --runs) runs=$2; shift 2 ;;
        --runs=*) runs=${1#*=}; shift ;;
        --workload) workload_kind=$2; shift 2 ;;
        --workload=*) workload_kind=${1#*=}; shift ;;
        --rebuild-workload) rebuild_workload=1; shift ;;
        --bench-root) bench_root=$2; shift 2 ;;
        --bench-root=*) bench_root=${1#*=}; shift ;;
        --report) report=1; shift ;;
        --interleave) interleave=1; shift ;;
        -h|--help) sed -n '2,46p' "${BASH_SOURCE[0]}"; exit 0 ;;
        *) echo "run.sh: unknown argument $1" >&2; exit 2 ;;
    esac
done

workload=$bench_root/workload-$workload_kind
tarball=$bench_root/workload-$workload_kind.tar
summary=$bench_root/summary-$workload_kind.tsv
mkdir -p "$bench_root/logs"
if [ ! -s "$summary" ]; then
    printf 'arm\trun\tbench_ms\touter_ms\tworkload\tfs_worker_pct\trustc\tcargo\n' >"$summary"
fi

# Everything a cang build needs that the image does not ship, in one directory
# the guest sees at /cang-toolchain (cang-workload-env.sh resolves it there).
toolchain_dir=${TOOLCHAIN_DIR:-$bench_root/toolchain}
stage_toolchain() {
    local pc dir
    mkdir -p "$toolchain_dir"
    for pc in /nix/store/*virglrenderer-*/lib/pkgconfig; do
        [ -e "$pc" ] || continue
        dir=${pc%/lib/pkgconfig}
        if [ ! -e "$toolchain_dir/virglrenderer" ]; then
            cp -a "$dir" "$toolchain_dir/virglrenderer" 2>/dev/null || true
        fi
        break
    done
    for init in /nix/store/*krun-init-static-*/bin/krun-init; do
        [ -e "$init" ] || continue
        if [ ! -e "$toolchain_dir/krun-init" ]; then
            cp -a "$init" "$toolchain_dir/krun-init" 2>/dev/null || true
            chmod +x "$toolchain_dir/krun-init" 2>/dev/null || true
        fi
        break
    done
}

# bob's rule for this workload: do not fight `--offline`, warm the registry. A
# cang guest mounts an EMPTY per-workspace state dir at /home/dev/.cargo, so a
# guest build would otherwise start with no crates at all; seeding it from the
# host's populated ~/.cargo (one copy, reused across runs) makes the timed arm a
# build rather than a fetch, which is what a second build looks like in practice.
state_root() {
    awk -F'"' '/^location/ { print $2 }' "${CANG_CONFIG:-$HOME/.config/cang/cang.toml}" 2>/dev/null
}

warm_cargo_registry() { # warm_cargo_registry <workspace-dir>
    local ws root cargo_home
    ws=$(basename "$1")
    root=$(state_root)
    if [ -z "$root" ]; then
        echo "run.sh: cannot read cang's state root; skipping registry warm" >&2
        return 0
    fi
    cargo_home=$root/cang/$ws/cargo
    if [ -d "$cargo_home/registry/cache" ] && [ -n "$(ls -A "$cargo_home/registry/cache" 2>/dev/null)" ]; then
        return 0
    fi
    if [ ! -d "$HOME/.cargo/registry/cache" ]; then
        echo "run.sh: no host cargo registry to warm from; the arm may fail" >&2
        return 0
    fi
    mkdir -p "$cargo_home"
    cp -a "$HOME/.cargo/registry" "$cargo_home/" 2>/dev/null || true
    cp -a "$HOME/.cargo/config.toml" "$cargo_home/" 2>/dev/null || true
    echo "run.sh: warmed the guest cargo home $cargo_home from $HOME/.cargo"
}

guest_volumes=()
if [ "$workload_kind" = cang ]; then
    # The image ships the C/Rust toolchain but not two things a cang build needs:
    # virglrenderer (rutabaga_gfx's build script probes virglrenderer.pc) and a
    # prebuilt static krun-init (init-blob's build script wants one, or a musl
    # target to build its own). Both are staged into $bench_root/toolchain and
    # mounted at a stable guest path, because the guest's /nix is the *image's*
    # store, not the host's, so a host store path is invisible there.
    stage_toolchain
    guest_volumes+=(-v "$toolchain_dir:/cang-toolchain:ro")
fi
if [ -n "${EXTRA_VOLUMES:-}" ]; then
    for v in $EXTRA_VOLUMES; do guest_volumes+=(-v "$v"); done
fi

report_table() {
    [ -s "$summary" ] || { echo "run.sh: no recorded runs in $summary" >&2; return 1; }
    awk -F'\t' '
        NR > 1 {
            arm = $1
            n[arm]++
            sum[arm] += $3
            if ($6 != "" && $6 != "-") { ws[arm] += $6; wsn[arm]++ }
        }
        END {
            for (a in sum) {
                mean[a] = sum[a] / n[a] / 1000
                if (a == "host") host = mean[a]
                if (a == "guest-local") local = mean[a]
            }
            printf "%-14s %5s %9s %9s %15s\n", "arm", "runs", "mean s", "vs host", "vs guest-local"
            split("host guest-virtiofs guest-local", order, " ")
            for (i = 1; i <= 3; i++) {
                a = order[i]
                if (!(a in mean)) continue
                printf "%-14s %5d %9.1f %9s %15s", a, n[a], mean[a],
                    (host ? sprintf("%.2fx", mean[a] / host) : "-"),
                    (local ? sprintf("%.2fx", mean[a] / local) : "-")
                if (a in wsn) printf "   fs_worker %.0f%% of a core", ws[a] / wsn[a]
                printf "\n"
            }
        }' "$summary"
    echo
    echo "guest-virtiofs / guest-local is the virtio-fs penalty (the number the share costs);"
    echo "host / guest-local is the VM penalty (CPU and scheduling, which no share change touches)."
}

start_sampler() { # start_sampler <capture-file>
    "$repo/tools/rust-compile-bench/mon-threads.sh" "$1" 1 >/dev/null 2>&1 &
    sampler_pid=$!
}

stop_sampler() { # stop_sampler <capture-file>; prints mean fs_worker CPU% or nothing
    local capture=$1
    if [ -n "${sampler_pid:-}" ]; then
        kill "$sampler_pid" 2>/dev/null || true
        wait "$sampler_pid" 2>/dev/null || true
        sampler_pid=
    fi
    if [ -s "$capture" ]; then
        "$repo/tools/rust-compile-bench/summarise-threads.sh" "$capture" '^fs_worker$' \
            | awk 'NR == 1 { sub(/%/, "", $1); printf "%s", $1 }'
    fi
}

if [ "$report" = 1 ]; then
    report_table
    exit 0
fi

prepare_workload() {
    case $workload_kind in
    synthetic)
        if [ ! -d "$workload" ] || [ "$rebuild_workload" = 1 ]; then
            sh "$repo/tools/rust-compile-bench/gen-workload.sh" "$workload"
        fi
        build_cmd='cargo build --offline'
        ;;
    cang)
        rm -rf "$workload"
        mkdir -p "$workload"
        # This repo as cargo sees it in-tree: submodule contents included (they
        # are workspace crates), build output and VCS metadata excluded.
        tar -C "$repo" \
            --exclude=./target --exclude='*/target' --exclude=./.git \
            --exclude=./.cang --exclude=./.pi --exclude=./result \
            -cf - . | tar -C "$workload" -xf -
        cp "$repo/tools/rust-compile-bench/cang-workload-env.sh" "$workload/cang-workload-env.sh"
        build_cmd='cargo build -p cang'
        ;;
    *) echo "run.sh: unknown workload '$workload_kind' (synthetic|cang)" >&2; exit 2 ;;
    esac
}
prepare_workload

if [ ! -f "$tarball" ] || [ "$rebuild_workload" = 1 ] || [ "$workload_kind" = cang ]; then
    tar -C "$workload" -cf "$tarball" .
fi

# The guest command's stdout is NOT forwarded to the host (`cang -- echo hi`
# prints nothing and exits 0) and its exit status is not propagated either, so an
# arm reports through files it writes into the shared workspace: its own log
# (everything, so a failure is readable afterwards) and the result file. Every
# arm runs through this same script, host and guest alike.
inner='set -eu
tag=$1
result=$2
log="$(dirname "$result")/bench-run-$tag.log"
# Append, and mark each start: a payload that exits non-zero can be re-run by the
# guest entrypoint, which would silently truncate the trace of an earlier attempt.
exec >>"$log" 2>&1
echo "=== inner start $(date -u +%H:%M:%S) tag=$tag"
on_exit() {
    rc=$?
    if [ "$rc" != 0 ]; then
        printf "BENCH_FAILED=1\nBENCH_RC=%s\n" "$rc" >"$result"
        echo "inner: failed with rc=$rc"
    fi
    # cang tears the guest down as soon as the payload exits, which can drop the
    # last writes (the result file included), so linger: see ticket 09.
    sleep '"$linger"'
}
trap on_exit EXIT
export RUSTC_WRAPPER=
export CARGO_INCREMENTAL=0
export CARGO_BUILD_JOBS='"$jobs"'
# The arm must build into ITS OWN target directory. The devshell exports a
# CARGO_TARGET_DIR of its own (one per checkout, outside the tree), so the `rm -rf
# target` below deleted nothing the build used and every run after the first
# measured a warm target as "Finished dev profile in 1.07s" - 90 s, then 1.5 s,
# 1.6 s, with zero `Compiling` lines. Pinning it here keeps a run cold no matter
# how the harness was started.
export CARGO_TARGET_DIR="$PWD/target"
if [ -f cang-workload-env.sh ]; then . ./cang-workload-env.sh; fi
echo "inner: rustc=$(rustc --version 2>/dev/null || echo missing) jobs=$CARGO_BUILD_JOBS target=$CARGO_TARGET_DIR"
rm -rf target
start=$(date +%s%N)
if ! '"$build_cmd"'; then
    echo "inner: build failed"
    exit 1
fi
end=$(date +%s%N)
{
    printf "BENCH_MS=%s\n" "$(( (end - start) / 1000000 ))"
    printf "RUSTC=%s\n" "$(rustc --version 2>/dev/null || echo unknown)"
    printf "CARGO=%s\n" "$(cargo --version 2>/dev/null || echo unknown)"
} >"$result"
echo "inner: done"
'
now_ms() { date +%s%3N; }
secs() { awk -v ms="${1:-0}" 'BEGIN { printf "%.1f", ms / 1000 }'; }

# cang keys a task by workspace directory name and refuses a launch into a
# workspace that already has a running task, so a leftover VM from an interrupted
# run would make every later measurement fail instead of measuring.
require_workspace_free() {
    local ws busy
    ws=$(basename "$1")
    busy=$("$cang" ps 2>/dev/null | awk -v ws="$ws" '$NF == ws && $3 == "running" { printf "%s ", $1 }')
    if [ -n "$busy" ]; then
        echo "run.sh: workspace '$ws' already has a running cang task: $busy" >&2
        echo "run.sh: clear it first, e.g. $cang kill ${busy%% *}" >&2
        exit 2
    fi
}

# Launch a guest arm and wait for its result file rather than for `cang` to
# return: the CLI can come back while the guest is still working (or after the
# VM died), which would both lose the result and leave an orphan VM.
# The VM is always killed afterwards, and a VM that died without a result has its
# VMM log tail appended, because that is where a virtio-fs death is visible.
launch_guest_arm() {
    local dir=$1 log=$2 result=$3
    shift 3
    local cpid deadline handle ws vmm
    ws=$(basename "$dir")
    ( cd "$dir" && "$cang" --image "$image" "${guest_volumes[@]}" -- "$@" >>"$log" 2>&1 ) &
    cpid=$!
    deadline=$(( $(date +%s) + guest_timeout ))
    while [ ! -s "$result" ] && [ "$(date +%s)" -lt "$deadline" ]; do
        sleep 2
    done
    if [ ! -s "$result" ]; then
        echo "run.sh: guest arm '$ws' produced no result within ${guest_timeout}s" >&2
        for vmm in /home/dev/disp/cang/"$ws"/tasks/*/helper.stderr.log; do
            [ -f "$vmm" ] || continue
            echo "--- VMM log tail: $vmm" >>"$log"
            grep -iE 'error|panic|abort|exit code' "$vmm" | tail -10 >>"$log" 2>/dev/null || true
            tail -5 "$vmm" >>"$log" 2>/dev/null || true
        done
    fi
    kill "$cpid" 2>/dev/null || true
    wait "$cpid" 2>/dev/null || true
    handle=$("$cang" ps 2>/dev/null | awk -v ws="$ws" '$NF == ws && $3 == "running" { print $1; exit }')
    if [ -n "$handle" ]; then
        "$cang" kill "$handle" >>"$log" 2>&1 || true
        sleep 2
    fi
}

# The guest's cargo home is NOT the host's: cang mounts an empty per-workspace
# state dir at /home/dev/.cargo, so a guest build starts with no registry. Warm it
# once from the host's ~/.cargo (already populated by normal development) so the
# measured arm is a *build*, not a fetch - the fetch belongs outside the timer,
# exactly as it would in a real second build.
state_root() {
    awk -F'"' '/^location/ { print $2 }' "${CANG_CONFIG:-$HOME/.config/cang/cang.toml}" 2>/dev/null
}


prepare_arm() {
    rm -rf "$bench_root/$1"
    cp -a "$workload" "$bench_root/$1"
    ln "$tarball" "$bench_root/$1/workload.tar" 2>/dev/null || cp "$tarball" "$bench_root/$1/workload.tar"
    printf '%s\n' "$inner" >"$bench_root/$1/bench-inner.sh"
}

result_of() { sed -n "s/^$2=//p" "$1" 2>/dev/null | tail -1; }

record() { # record <arm> <run> <resultfile> <outer_ms> <log> [fs_worker_pct]
    local resultfile=$3 outer_ms=$4 log=$5 fs_worker_pct=${6:--} bench_ms rustc_ver cargo_ver
    if [ ! -s "$resultfile" ]; then
        echo "run.sh: $1 run $2 wrote no result file ($resultfile); log $log" >&2
        return 1
    fi
    bench_ms=$(result_of "$resultfile" BENCH_MS)
    if ! [ "${bench_ms:-0}" -gt 0 ] 2>/dev/null; then
        echo "run.sh: $1 run $2 has no usable BENCH_MS in $resultfile; log $log" >&2
        return 1
    fi
    rustc_ver=$(result_of "$resultfile" RUSTC)
    cargo_ver=$(result_of "$resultfile" CARGO)
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$1" "$2" "$bench_ms" "$outer_ms" "$workload_kind" "$fs_worker_pct" \
        "${rustc_ver:-?}" "${cargo_ver:-?}" >>"$summary"
    printf '%-14s run %s  build %ss  outer %ss  fs_worker %s%%\n' \
        "$1" "$2" "$(secs "$bench_ms")" "$(secs "$outer_ms")" "$fs_worker_pct"
}

for arm in ${arms//,/ }; do
    case $arm in
    host|guest-virtiofs|guest-local) prepare_arm "$arm" ;;
    *) echo "run.sh: unknown arm $arm" >&2; exit 2 ;;
    esac
done

# The run loop pair. `--interleave` runs one arm's run 1, then every other arm's
# run 1, then run 2 of each, so the arms share one window; without it each arm
# finishes its own runs before the next arm starts, which is fine on a stationary
# host and misleading on this one (note 72: a single arm's runs span 18%, and the
# arms themselves move ~2x between windows).
run_one() {
    arm=$1
    dir=$bench_root/$arm
    n=$2
    log=$bench_root/logs/$arm-$n.log
    tag=$arm-$n-$(date +%s)
    result=$dir/bench-result-$tag.txt
    : >"$log"
    rm -f "$result"
    capture=$bench_root/logs/threads-$arm-$n.txt
    sampler_pid=
    case $arm in guest-*) start_sampler "$capture" ;; esac
    start=$(now_ms)
    case $arm in
    host)
        ( cd "$dir" && CARGO_BUILD_JOBS=$jobs nix develop "$repo" --command \
            bash bench-inner.sh "$tag" "$result" ) >>"$log" 2>&1
        ;;
    guest-virtiofs)
        launch_guest_arm "$dir" "$log" "$result" \
            sh bench-inner.sh "$tag" "/workspace/$(basename "$result")"
        ;;
    guest-local)
        launch_guest_arm "$dir" "$log" "$result" sh -c '
            set -eu
            # RAM-backed and FUSE-free: a plain cang guest mounts no
            # containers disk (/dev/vdb is absent unless the guest container store exists) and
            # /home is the image root, so /dev/shm is the guest-local
            # location that actually exists. This is the CPU/IO floor of the
            # VM itself.
            local_dir=/dev/shm/cang-rust-bench
            rm -rf "$local_dir"
            mkdir -p "$local_dir"
            cp /workspace/workload.tar "$local_dir/workload.tar"
            tar -C "$local_dir" -xf "$local_dir/workload.tar"
            rm -f "$local_dir/workload.tar"
            cp /workspace/bench-inner.sh "$local_dir"/
            cd "$local_dir"
            exec sh bench-inner.sh "$1" "/workspace/$2"
        ' sh "$tag" "$(basename "$result")"
        ;;
    esac
    outer=$(( $(now_ms) - start ))
    fs_worker_pct=$(stop_sampler "$capture")
    record "$arm" "$n" "$result" "$outer" "$log" "${fs_worker_pct:--}"
}

if [ "$interleave" = 1 ]; then
    for arm in ${arms//,/ }; do
        dir=$bench_root/$arm
        case $arm in
        guest-*)
            require_workspace_free "$dir"
            if [ "$workload_kind" = cang ]; then warm_cargo_registry "$dir"; fi
            ;;
        esac
    done
    for n in $(seq 1 "$runs"); do
        for arm in ${arms//,/ }; do
            run_one "$arm" "$n"
        done
    done
else
    for arm in ${arms//,/ }; do
        dir=$bench_root/$arm
        case $arm in
        guest-*)
            require_workspace_free "$dir"
            if [ "$workload_kind" = cang ]; then warm_cargo_registry "$dir"; fi
            ;;
        esac
        for n in $(seq 1 "$runs"); do
            run_one "$arm" "$n"
        done
    done
fi

echo
echo "summary: $summary"
column -t -s $'\t' "$summary" 2>/dev/null || cat "$summary"
echo
report_table
