#!/usr/bin/env bash
# Live smoke for `cang disk trim --workspace-disk PATH [--dry-run]`.
#
# The claim under test is that trim is non-destructive and free-space-only:
# trimming a workspace image discards only blocks the guest filesystem no longer
# uses, keeps every kept file's bytes and the image's logical size unchanged, and
# a --dry-run reports what it would trim without reclaiming a single host block.
#
# Three real boots on one fresh temporary workspace image:
#   seed    create kept files (sentinel.txt, 1 MiB random.bin) and large.bin (64 MiB)
#   free    remount nodiscard, delete ONLY large.bin, sync
#   verify  kept files still exist with the same sha256 and post-trim.txt round-trips
#
# Between them the host measures the image's logical size and allocated bytes,
# runs `cang disk trim --dry-run` and then the real `cang disk trim`, and scores
# the guest console (RESULT key=value lines), the trim logs, and the sizes.
#
# The smoke owns only --out-dir/workspace-disk/workspace.raw. It refuses an
# --out-dir that already contains workspace-disk/ instead of deleting it, so it
# can never touch an existing user workspace image. It is not run by the release
# driver; running it boots VMs and needs the user's explicit approval.
set -uo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tool_dir="$repo_root/tools/workspace-trim-smoke"
cang_bin="${CANG_BIN:-}"
guest_init="${CANG_GUEST_INIT:-}"
container_ref=""
out_dir=""
mem_gib=4
timeout_seconds=600
min_reclaim_mib="${CANG_SMOKE_TRIM_MIN_RECLAIM_MIB:-16}"
dry_run_slack_bytes=$(( 4 * 1024 * 1024 ))

die() { echo "FATAL: $*" >&2; exit 1; }
say() { echo "== $*"; }

usage() {
  cat <<'USAGE'
Usage: workspace-trim-smoke.sh [OPTIONS]

Boots three real cang guests on one fresh temporary workspace image, deletes a
large file in the second, and proves `cang disk trim` preserves kept file data,
does nothing on --dry-run, and reclaims only free blocks on a real trim.

Options:
  --cang <path>         cang binary, wrapper script, or package prefix
                        (default: $CANG_BIN or nix build .#cang)
  --guest-init <path>   cang-guest-init to run (default: .#cang-musl's)
  --container <path>    OCI archive to load, or an already-loaded image
                        reference such as localhost/cang:latest
                        (default: localhost/cang:latest)
  --out-dir <path>      fresh output root (default: .smoke/workspace-trim-smoke/<ts>).
                        Must be on btrfs and must not already contain workspace-disk/.
  --mem <gib>           guest memory (default: 4)
  --timeout <secs>      per-VM timeout (default: 600)
  -h, --help            show this help

The real trim must reclaim at least CANG_SMOKE_TRIM_MIN_RECLAIM_MIB MiB from the
allocated bytes measured after the free boot (default: 16).

Prerequisites: /dev/kvm, podman/buildah, script (util-linux), base64, nix, and a
btrfs --out-dir. Each missing prerequisite is a hard failure naming the build
command, never a silent skip.

This smoke creates only its own temporary workspace disk and never deletes user
data. It boots VMs, is not run by the release driver, and needs the user's
approval to run live.
USAGE
}

while [ $# -gt 0 ]; do
  case "$1" in
    --cang) cang_bin="${2:?missing value for --cang}"; shift 2 ;;
    --guest-init) guest_init="${2:?missing value for --guest-init}"; shift 2 ;;
    --container) container_ref="${2:?missing value for --container}"; shift 2 ;;
    --out-dir) out_dir="${2:?missing value for --out-dir}"; shift 2 ;;
    --mem) mem_gib="${2:?missing value for --mem}"; shift 2 ;;
    --timeout) timeout_seconds="${2:?missing value for --timeout}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

case "$min_reclaim_mib" in
  ''|*[!0-9]*) die "CANG_SMOKE_TRIM_MIN_RECLAIM_MIB must be a positive integer, got '$min_reclaim_mib'" ;;
esac
[ "$min_reclaim_mib" -gt 0 ] || die "CANG_SMOKE_TRIM_MIN_RECLAIM_MIB must be greater than zero"

[ -n "$out_dir" ] || out_dir="$repo_root/.smoke/workspace-trim-smoke/$(date -u +%Y%m%dT%H%M%SZ)"

# The smoke owns one fresh output directory and its own workspace image: refuse a
# directory that already holds a workspace-disk/ rather than reuse or delete it.
if [ -e "$out_dir/workspace-disk" ] || [ -L "$out_dir/workspace-disk" ]; then
  die "$out_dir already contains workspace-disk/; refusing to reuse or delete an existing workspace image. Pass a fresh --out-dir."
fi
mkdir -p "$out_dir"
out_dir="$(cd "$out_dir" && pwd)"
if [ -e "$out_dir/workspace-disk" ] || [ -L "$out_dir/workspace-disk" ]; then
  die "$out_dir already contains workspace-disk/; refusing to reuse or delete an existing workspace image. Pass a fresh --out-dir."
fi
disk_dir="$out_dir/workspace-disk"
image="$disk_dir/workspace.raw"
mkdir -p "$out_dir/logs" "$out_dir/roots" "$out_dir/config/cang" "$out_dir/state"

# ---- resolve the build under test -----------------------------------------
# Anything this smoke builds is rooted in the output directory before it is used:
# a run is three boots plus two maintenance VMs long, and a store GC must not
# pull the binary out from under a later step.
root_build() { # root_build <attr> -> the store path, rooted in the output directory
  local attr="$1" name="${1//\//-}" path log
  log="$out_dir/logs/resolve-$name.log"
  if path="$(nix build "$repo_root#$attr" -o "$out_dir/roots/$name" --print-out-paths 2>"$log")"; then
    printf '%s\n' "$path"
  else
    printf 'could not build %s#%s (nix output: %s)\n' "$repo_root" "$attr" "$log" >&2
  fi
}
[ -n "$cang_bin" ] || cang_bin="$(root_build cang)"
[ -n "$cang_bin" ] || die "could not resolve a cang binary; pass --cang <path> or set CANG_BIN"
if [ -d "$cang_bin" ]; then
  [ -x "$cang_bin/bin/cang" ] || die "$cang_bin is neither a cang binary nor a package prefix"
  cang_bin="$cang_bin/bin/cang"
fi
[ -x "$cang_bin" ] || die "cang is not executable: $cang_bin"

if [ -z "$guest_init" ]; then
  musl="$(root_build cang-musl)"
  [ -n "$musl" ] && [ -x "$musl/bin/cang-guest-init" ] && guest_init="$musl/bin/cang-guest-init"
fi
[ -z "$guest_init" ] || [ -x "$guest_init" ] || die "guest-init not executable: $guest_init"

# ---- preflight -------------------------------------------------------------
[ -e /dev/kvm ] || die "/dev/kvm is not accessible"
command -v podman >/dev/null 2>&1 || die "podman is not on PATH (nix develop provides it)"
command -v script >/dev/null 2>&1 || die "script(1) is not on PATH (util-linux)"
command -v base64 >/dev/null 2>&1 || die "base64 is not on PATH"

# The smoke points XDG_CONFIG_HOME at its own cang.toml, which hides the
# caller's ~/.config/containers/storage.conf. cang's Buildah rootfs step still
# needs the caller's containers storage for an already-loaded image reference, so
# name that storage explicitly through CONTAINERS_STORAGE_CONF.
use_ambient_container_storage() {
  if [ -n "${CONTAINERS_STORAGE_CONF:-}" ]; then
    export CONTAINERS_STORAGE_CONF
    return 0
  fi
  local graphroot runroot driver dir
  graphroot="$(podman info --format '{{.Store.GraphRoot}}' 2>/dev/null || true)"
  runroot="$(podman info --format '{{.Store.RunRoot}}' 2>/dev/null || true)"
  driver="$(podman info --format '{{.Store.GraphDriverName}}' 2>/dev/null || true)"
  [ -n "$graphroot" ] ||
    die "cannot resolve the podman graphroot for the already-loaded image"
  dir="$out_dir/container-storage"
  mkdir -p "$dir"
  cat > "$dir/storage.conf" <<EOF
[storage]
driver = "${driver:-btrfs}"
graphroot = "$graphroot"
runroot = "$runroot"
EOF
  export CONTAINERS_STORAGE_CONF="$dir/storage.conf"
}

if [ -n "$container_ref" ] && [ -f "$container_ref" ]; then
  : "${CONTAINERS_STORAGE_CONF:=}"
  if [ -z "$CONTAINERS_STORAGE_CONF" ]; then
    container_storage_dir="$out_dir/container-storage"
    # A failed run leaves its btrfs graphroot behind, and the next run at this
    # key cannot create the same layer subvolume ("file exists"), so clear it
    # before reuse. Nothing in it is from a passing run.
    podman unshare rm -rf "$container_storage_dir" 2>/dev/null || true
    mkdir -p "$container_storage_dir/graph" "$container_storage_dir/run" "$container_storage_dir/tmp"
    cat > "$container_storage_dir/storage.conf" <<EOF
[storage]
driver = "btrfs"
graphroot = "$container_storage_dir/graph"
runroot = "$container_storage_dir/run"
EOF
    export CONTAINERS_STORAGE_CONF="$container_storage_dir/storage.conf"
    export TMPDIR="$container_storage_dir/tmp"
  fi
  say "loading image archive $container_ref"
  podman load -i "$container_ref" >"$out_dir/logs/podman-load.log" 2>&1 || {
    cat "$out_dir/logs/podman-load.log" >&2
    die "podman load failed (log: $out_dir/logs/podman-load.log)"
  }
  container_ref="localhost/cang:latest"
elif [ -n "$container_ref" ]; then
  podman image exists "$container_ref" ||
    die "image $container_ref is not in the current containers storage"
  use_ambient_container_storage
else
  container_ref="localhost/cang:latest"
  podman image exists "$container_ref" ||
    die "no --container given and $container_ref is not loaded;
       load it first: podman load -i \$(nix build $repo_root#container --no-link --print-out-paths)"
  use_ambient_container_storage
fi

fs_type="$(stat -f -c %T "$out_dir" 2>/dev/null || echo unknown)"
case "$fs_type" in
  btrfs) ;;
  *) die "$out_dir is on $fs_type; cang's only task-rootfs backend is btrfs-snapshot and it needs btrfs" ;;
esac

cat > "$out_dir/config/cang/cang.toml" <<EOF
[state]
location = "$out_dir/state"

[task-rootfs]
backend = "btrfs-snapshot"
EOF

# ---- the probe -------------------------------------------------------------
# Passed inline (base64) because a --workspace-disk launch's /workspace is the
# disk image, so a file beside the launch on the host is not in it. It prints its
# results on stdout and the host scores the console.
probe_b64="$(base64 -w0 "$tool_dir/smoke/run-guest-trim.sh")"

# run_boot <label> <phase> [extra cang arg]...
run_boot() {
  local label="$1" phase="$2" ws rc cmd
  shift 2
  ws="$out_dir/$label/workspace"
  mkdir -p "$ws"

  # `--registry off`: the smoke does not test the registry and a leftover daemon
  # serving the arm's isolated state root would hold its port after the VM exits.
  local args=(--mem "$mem_gib" --alloc hardened --seccomp=off --landlock=off --root --registry off \
    --workspace-disk "$disk_dir")
  # Only the seed boot creates and sizes the image; the later boots reuse it.
  [ "$phase" = seed ] && args+=(--workspace-size 16G)
  [ -n "$guest_init" ] && args+=(--guest-init "$guest_init")
  while [ "$#" -gt 0 ]; do
    args+=("$1")
    shift
  done
  local probe_cmd="echo $probe_b64 | base64 -d | sh -s -- $phase"
  # Keep the probe raw in the array and quote every token once for script(1)'s
  # `-c` string, so the guest shell sees the probe's `|` operators instead of one
  # literal quoted command.
  args+=(-- sh -c "$probe_cmd")
  cmd="$(printf '%q ' "$cang_bin" "${args[@]}")"

  say "boot $label ($phase)"
  if ( cd "$ws" && env XDG_CONFIG_HOME="$out_dir/config" XDG_STATE_HOME="$out_dir/state" \
        CANG_IMAGE="$container_ref" \
        timeout "$timeout_seconds" \
        script -q -e -c "$cmd" /dev/null ) \
      >"$out_dir/logs/cang-$label.console" 2>&1; then
    rc=0
  else
    rc=$?
  fi
  echo "$rc" > "$out_dir/logs/$label.rc"
  say "vm exit ($label): $rc (console: $out_dir/logs/cang-$label.console)"
  return 0
}

# run_trim <label> [trim args...]
run_trim() {
  local label="$1" rc
  shift
  local args=()
  [ -n "$guest_init" ] && args+=(--guest-init "$guest_init")
  args+=(disk trim --workspace-disk "$disk_dir")
  while [ "$#" -gt 0 ]; do
    args+=("$1")
    shift
  done

  say "trim $label (${args[*]})"
  if ( cd "$out_dir" && env XDG_CONFIG_HOME="$out_dir/config" XDG_STATE_HOME="$out_dir/state" \
        CANG_IMAGE="$container_ref" \
        timeout "$timeout_seconds" "$cang_bin" "${args[@]}" ) \
      >"$out_dir/logs/trim-$label.log" 2>&1; then
    rc=0
  else
    rc=$?
  fi
  echo "$rc" > "$out_dir/logs/trim-$label.rc"
  say "trim exit ($label): $rc (log: $out_dir/logs/trim-$label.log)"
  return 0
}

# measure_workspace -> "<logical bytes> <allocated bytes>"; absent image -> "0 0".
# `%b` is 512-byte blocks, so allocated bytes are %b * 512.
measure_workspace() {
  if [ -f "$image" ]; then
    local blocks size
    size="$(stat -c '%s' "$image" 2>/dev/null || echo 0)"
    blocks="$(stat -c '%b' "$image" 2>/dev/null || echo 0)"
    printf '%s %s\n' "$size" "$(( blocks * 512 ))"
  else
    printf '0 0\n'
  fi
}
measurements="$out_dir/measurements.txt"
: > "$measurements"
take_measure() { # take_measure <stage>; sets m_size and m_alloc
  local reading
  reading="$(measure_workspace)"
  m_size="${reading%% *}"
  m_alloc="${reading##* }"
  printf '%s size=%s alloc=%s\n' "$1" "$m_size" "$m_alloc" | tee -a "$measurements"
}

# ---- the three boots and the two trims -------------------------------------
run_boot seed seed
take_measure seed
size_seed="$m_size"
alloc_seed="$m_alloc"

run_boot free free
take_measure free
size_free="$m_size"
alloc_free="$m_alloc"

run_trim dry --dry-run
take_measure dry
size_dry="$m_size"
alloc_dry="$m_alloc"

run_trim real
take_measure trim
size_trim="$m_size"
alloc_trim="$m_alloc"

run_boot verify verify

# ---- scoring ---------------------------------------------------------------
fail=0
summary="$out_dir/summary.txt"

value() { # value <label> <key>
  sed 's/\x1b\[[0-9;?]*[a-zA-Z]/ /g' "$out_dir/logs/cang-$1.console" 2>/dev/null |
    tr -d '\r' | grep -m1 "^RESULT $2=" | sed "s|^RESULT $2=||" || true
}
rc_of() { # rc_of <file>
  if [ -f "$1" ]; then cat "$1"; else echo 1; fi
}
log_has() { # log_has <file> <literal>
  grep -qF -- "$2" "$1" 2>/dev/null
}

seed_rc="$(rc_of "$out_dir/logs/seed.rc")"
free_rc="$(rc_of "$out_dir/logs/free.rc")"
verify_rc="$(rc_of "$out_dir/logs/verify.rc")"
dry_rc="$(rc_of "$out_dir/logs/trim-dry.rc")"
real_rc="$(rc_of "$out_dir/logs/trim-real.rc")"

seed_fs="$(value seed fs_type)"
verify_fs="$(value verify fs_type)"
sentinel_seed="$(value seed sentinel_sha)"
sentinel_free="$(value free sentinel_sha)"
sentinel_verify="$(value verify sentinel_sha)"
random_seed="$(value seed random_sha)"
random_free="$(value free random_sha)"
random_verify="$(value verify random_sha)"
large_bytes="$(value seed large_bytes)"
free_large_exists="$(value free large_exists)"
free_mount_line="$(value free mount_line)"
free_remount_nodiscard="$(value free remount_nodiscard)"
verify_sentinel_exists="$(value verify sentinel_exists)"
verify_random_exists="$(value verify random_exists)"
verify_large_exists="$(value verify large_exists)"
post_sha="$(value verify post_sha)"
post_written_sha="$(value verify post_written_sha)"
post_ok="$(value verify post_ok)"
verify_csum="$(value verify dmesg_csum)"

reclaimed=$(( alloc_free - alloc_trim ))
reclaimed_from_dry=$(( alloc_dry - alloc_trim ))
min_reclaim_bytes=$(( min_reclaim_mib * 1024 * 1024 ))

# All hashes must be non-empty, not "missing", and identical across phases.
all_equal() { # all_equal <first> <rest...>
  local first="$1" v
  shift
  [ -n "$first" ] && [ "$first" != missing ] || return 1
  for v in "$@"; do
    [ "$v" = "$first" ] || return 1
  done
  return 0
}

{
  echo "workspace-dir: $disk_dir"
  echo "image: $image"
  echo "container: $container_ref"
  echo "memory_gib: $mem_gib"
  echo "guest_rc: seed=$seed_rc free=$free_rc verify=$verify_rc"
  echo "trim_rc: dry=$dry_rc real=$real_rc"
  echo "size_bytes: seed=$size_seed free=$size_free dry=$size_dry trim=$size_trim"
  echo "alloc_bytes: seed=$alloc_seed free=$alloc_free dry=$alloc_dry trim=$alloc_trim"
  echo "reclaimed_bytes: from_free=$reclaimed from_dry=$reclaimed_from_dry minimum=$min_reclaim_bytes (${min_reclaim_mib} MiB)"
  echo "sentinel_sha: seed=$sentinel_seed free=$sentinel_free verify=$sentinel_verify"
  echo "random_sha: seed=$random_seed free=$random_free verify=$random_verify"
  echo "post_sha: $post_sha (written=$post_written_sha ok=$post_ok)"
  echo "free_mount_line: $free_mount_line"
  echo "dmesg_csum: $verify_csum"
  echo "checks:"
} > "$summary"

require() { # require <name> <ok 0|1> <desc> [detail]
  local line
  if [ "$2" -eq 0 ]; then
    line="PASS  $1 ($3)"
  else
    line="FAIL  $1 ($3)${4:+ -> $4}"
    fail=1
  fi
  echo "$line"
  echo "$line" >> "$summary"
}

echo "== checks"
require seed-vm-exit "$([ "$seed_rc" = 0 ] && echo 0 || echo 1)" \
  "the seed guest ran to completion" "exit $seed_rc, $out_dir/logs/cang-seed.console"
require free-vm-exit "$([ "$free_rc" = 0 ] && echo 0 || echo 1)" \
  "the free guest ran to completion" "exit $free_rc, $out_dir/logs/cang-free.console"
require verify-vm-exit "$([ "$verify_rc" = 0 ] && echo 0 || echo 1)" \
  "the verify guest ran to completion" "exit $verify_rc, $out_dir/logs/cang-verify.console"

require fs-type-btrfs \
  "$([ "$seed_fs" = btrfs ] && [ "$verify_fs" = btrfs ] && echo 0 || echo 1)" \
  "/workspace is btrfs in the seed and verify guests" "seed=${seed_fs:-?} verify=${verify_fs:-?}"

require seed-files-created \
  "$([ "$sentinel_seed" != missing ] && [ -n "$sentinel_seed" ] &&
     [ "$random_seed" != missing ] && [ -n "$random_seed" ] &&
     [ "$large_bytes" = 67108864 ] && echo 0 || echo 1)" \
  "the seed guest created the kept files and the 64 MiB large file" \
  "sentinel=${sentinel_seed:-?} random=${random_seed:-?} large_bytes=${large_bytes:-?}"

require free-remount-nodiscard \
  "$([ "$free_remount_nodiscard" = yes ] && echo 0 || echo 1)" \
  "the free guest remounted /workspace with discard disabled before deleting" \
  "remount=${free_remount_nodiscard:-?} mount=${free_mount_line:-?}"

require free-large-removed \
  "$([ "$free_large_exists" = no ] && echo 0 || echo 1)" \
  "large.bin is absent after the free guest deleted it" "large_exists=${free_large_exists:-?}"

require hashes-consistent \
  "$(all_equal "$sentinel_seed" "$sentinel_free" "$sentinel_verify" &&
     all_equal "$random_seed" "$random_free" "$random_verify" && echo 0 || echo 1)" \
  "sentinel.txt and random.bin sha256 values are identical across seed, free and verify" \
  "sentinel=${sentinel_seed:-?}/${sentinel_free:-?}/${sentinel_verify:-?} random=${random_seed:-?}/${random_free:-?}/${random_verify:-?}"

require verify-kept-files-present \
  "$([ "$verify_sentinel_exists" = yes ] && [ "$verify_random_exists" = yes ] && echo 0 || echo 1)" \
  "sentinel.txt and random.bin still exist after the trim" \
  "sentinel_exists=${verify_sentinel_exists:-?} random_exists=${verify_random_exists:-?}"

require verify-large-absent \
  "$([ "$verify_large_exists" = no ] && echo 0 || echo 1)" \
  "large.bin is still absent after the trim" "large_exists=${verify_large_exists:-?}"

require verify-post-roundtrip \
  "$([ "$post_ok" = yes ] && [ -n "$post_sha" ] && [ "$post_sha" != missing ] && echo 0 || echo 1)" \
  "the verify guest wrote and read back /workspace/trim-smoke/post-trim.txt" \
  "post_ok=${post_ok:-?} post_sha=${post_sha:-?}"
require verify-no-csum-errors \
  "$([ "${verify_csum:-1}" = 0 ] && echo 0 || echo 1)" \
  "the verify guest saw no btrfs csum-failed lines in dmesg" \
  "dmesg_csum=${verify_csum:-?}"

require dry-run-exit "$([ "$dry_rc" = 0 ] && echo 0 || echo 1)" \
  "cang disk trim --dry-run exited 0" "exit $dry_rc, $out_dir/logs/trim-dry.log"
require dry-run-report "$(log_has "$out_dir/logs/trim-dry.log" 'workspace-disk-would-trim' && echo 0 || echo 1)" \
  "the dry-run log reports workspace-disk-would-trim" "log: $out_dir/logs/trim-dry.log"
require dry-run-keeps-allocation \
  "$([ "${alloc_free:-0}" -gt 0 ] && [ "${alloc_dry:-0}" -ge $(( alloc_free - dry_run_slack_bytes )) ] && echo 0 || echo 1)" \
  "the dry-run reclaimed no allocation (within ${dry_run_slack_bytes}-byte slack)" \
  "after-free=${alloc_free:-?} after-dry=${alloc_dry:-?}"

require real-trim-exit "$([ "$real_rc" = 0 ] && echo 0 || echo 1)" \
  "cang disk trim exited 0" "exit $real_rc, $out_dir/logs/trim-real.log"
require real-trim-report "$(log_has "$out_dir/logs/trim-real.log" 'workspace-disk-trimmed' && echo 0 || echo 1)" \
  "the real trim log reports workspace-disk-trimmed" "log: $out_dir/logs/trim-real.log"
require real-trim-reclaimed \
  "$([ "${alloc_free:-0}" -gt 0 ] && [ "$reclaimed" -ge "$min_reclaim_bytes" ] && echo 0 || echo 1)" \
  "the real trim reclaimed at least ${min_reclaim_mib} MiB" \
  "reclaimed=$(( reclaimed / 1024 / 1024 )) MiB (${reclaimed} bytes, after-free=${alloc_free:-?} after-trim=${alloc_trim:-?})"

require logical-size-unchanged \
  "$([ "${size_seed:-0}" -gt 0 ] && [ "$size_free" = "$size_seed" ] &&
     [ "$size_dry" = "$size_seed" ] && [ "$size_trim" = "$size_seed" ] && echo 0 || echo 1)" \
  "the image's logical size is unchanged across the phases and trims" \
  "seed=${size_seed:-?} free=${size_free:-?} dry=${size_dry:-?} trim=${size_trim:-?}"

echo "== record"
echo "RECORD sizes (size bytes seed/free/dry/trim=${size_seed:-?}/${size_free:-?}/${size_dry:-?}/${size_trim:-?}; alloc bytes seed/free/dry/trim=${alloc_seed:-?}/${alloc_free:-?}/${alloc_dry:-?}/${alloc_trim:-?})"
echo "RECORD verify-dmesg-csum (${verify_csum:-?} btrfs csum-failed lines)"

echo
if [ "$fail" -eq 0 ]; then
  echo "VERDICT: PASS"
  echo "VERDICT: PASS" >> "$summary"
else
  echo "VERDICT: FAIL"
  echo "VERDICT: FAIL" >> "$summary"
fi
echo "  evidence: $out_dir"
echo "  summary: $summary"
echo "  image: $image (kept; remove with: podman unshare rm -rf $disk_dir)"
echo "  logs: $out_dir/logs"
exit "$fail"
