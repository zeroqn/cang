#!/usr/bin/env bash
# Live smoke for the workspace relay's virtio-console FUSE handshake.
#
# The claim under test is that a `--workspace-disk --workspace-relay` launch
# serves the host mount through the guest relay: FUSE_INIT is answered, the
# host can read a guest-created file through the reverse share, the guest sees
# a host-created file, and the guest kernel stays alive (no virtio-console
# Oops and no relay-pump STALL).
#
# One real boot owns a fresh workspace image under --out-dir. The guest probe
# writes /workspace/guest-sentinel.txt, waits for /workspace/host-request.txt,
# and writes /workspace/guest-reply.txt. While the guest waits, the host reads
# the sentinel and writes the request through the mounted launch directory.
#
# This smoke is not part of the release driver; it boots a VM and needs the
# user's explicit approval.
set -uo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tool_dir="$repo_root/tools/workspace-relay-cang-smoke"
cang_bin="${CANG_BIN:-}"
container_ref="${CANG_IMAGE:-localhost/cang:latest}"
out_dir=""
mem_gib="${CANG_SMOKE_MEM:-4}"
timeout_seconds="${CANG_SMOKE_TIMEOUT:-120}"
wait_seconds="${CANG_SMOKE_WAIT:-90}"
token="host-token"

die() { echo "FATAL: $*" >&2; exit 1; }
say() { echo "== $*"; }

usage() {
  cat <<'USAGE'
Usage: workspace-relay-smoke.sh [OPTIONS]

Boots one real cang guest with --workspace-disk and --workspace-relay and
checks a bidirectional host/guest file round trip through the reverse share.

Options:
  --cang <path>         cang binary, wrapper script, or package prefix
                        (default: $CANG_BIN or nix build .#cang)
  --container <path>    OCI archive to load, or an already-loaded image
                        reference such as localhost/cang:latest
                        (default: localhost/cang:latest)
  --out-dir <path>      fresh output root (default: .smoke/workspace-relay-smoke/<ts>).
                        Must be on btrfs.
  --mem <gib>           guest memory (default: 4)
  --timeout <secs>      whole cang launch timeout (default: 120)
  --wait <secs>         time to wait for the relay mount (default: 90)
  -h, --help            show this help

Prerequisites: /dev/kvm, podman/buildah, findmnt (util-linux), base64, nix, and
a btrfs --out-dir. Each missing prerequisite is a hard failure naming the build
command, never a silent skip.

This smoke creates and leaves only --out-dir; the workspace image under
--out-dir/workspace-disk is owned by the subuid mapping and is removed with
`podman unshare rm -rf --out-dir/workspace-disk`.
USAGE
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --cang) [ "$#" -ge 2 ] || die "--cang needs a value"; cang_bin="$2"; shift 2 ;;
    --container) [ "$#" -ge 2 ] || die "--container needs a value"; container_ref="$2"; shift 2 ;;
    --out-dir) [ "$#" -ge 2 ] || die "--out-dir needs a value"; out_dir="$2"; shift 2 ;;
    --mem) [ "$#" -ge 2 ] || die "--mem needs a value"; mem_gib="$2"; shift 2 ;;
    --timeout) [ "$#" -ge 2 ] || die "--timeout needs a value"; timeout_seconds="$2"; shift 2 ;;
    --wait) [ "$#" -ge 2 ] || die "--wait needs a value"; wait_seconds="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

[ -n "$out_dir" ] || out_dir="$repo_root/.smoke/workspace-relay-smoke/$(date +%s)"
if [ -e "$out_dir" ] && [ -n "$(ls -A "$out_dir" 2>/dev/null)" ]; then
  die "--out-dir must be fresh or empty: $out_dir"
fi
mkdir -p "$out_dir/logs" "$out_dir/roots" "$out_dir/config/cang" "$out_dir/state" \
  "$out_dir/launch"
out_dir="$(cd "$out_dir" && pwd)"
disk_dir="$out_dir/workspace-disk"
image="$disk_dir/workspace.raw"
launch_dir="$out_dir/launch"
log="$out_dir/logs/cang.console"
summary="$out_dir/summary.txt"
: > "$summary"

fs_type="$(stat -f -c %T "$out_dir" 2>/dev/null || echo unknown)"
case "$fs_type" in
  btrfs) ;;
  *) die "$out_dir is on $fs_type; cang's only task-rootfs backend is btrfs-snapshot and it needs btrfs" ;;
esac

root_build() { # root_build <attr> -> the store path, rooted in the output directory
  local attr="$1" name="${1//\//-}" path build_log
  build_log="$out_dir/logs/resolve-$name.log"
  if path="$(nix build "$repo_root#$attr" -o "$out_dir/roots/$name" --print-out-paths 2>"$build_log")"; then
    printf '%s\n' "$path"
  else
    printf 'could not build %s#%s (nix output: %s)\n' "$repo_root" "$attr" "$build_log" >&2
  fi
}

[ -n "$cang_bin" ] || cang_bin="$(root_build cang)"
[ -n "$cang_bin" ] || die "could not resolve a cang binary; pass --cang <path> or set CANG_BIN"
if [ -d "$cang_bin" ]; then
  [ -x "$cang_bin/bin/cang" ] || die "$cang_bin is neither a cang binary nor a package prefix"
  cang_bin="$cang_bin/bin/cang"
fi
[ -x "$cang_bin" ] || die "cang is not executable: $cang_bin"

[ -e /dev/kvm ] || die "/dev/kvm is not accessible"
command -v podman >/dev/null 2>&1 || die "podman is not on PATH (nix develop provides it)"
command -v findmnt >/dev/null 2>&1 || die "findmnt is not on PATH (util-linux)"
command -v base64 >/dev/null 2>&1 || die "base64 is not on PATH"
command -v timeout >/dev/null 2>&1 || die "timeout is not on PATH (coreutils)"
command -v nix >/dev/null 2>&1 || die "nix is not on PATH"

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
  container_storage_dir="$out_dir/container-storage"
  mkdir -p "$container_storage_dir/graph" "$container_storage_dir/run" "$container_storage_dir/tmp"
  cat > "$container_storage_dir/storage.conf" <<EOF
[storage]
driver = "btrfs"
graphroot = "$container_storage_dir/graph"
runroot = "$container_storage_dir/run"
EOF
  export CONTAINERS_STORAGE_CONF="$container_storage_dir/storage.conf"
  export TMPDIR="$container_storage_dir/tmp"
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

cat > "$out_dir/config/cang/cang.toml" <<EOF
[state]
location = "$out_dir/state"

[task-rootfs]
backend = "btrfs-snapshot"
EOF

probe_b64="$(base64 -w0 "$tool_dir/smoke/run-guest-relay.sh")"
probe_cmd="echo $probe_b64 | base64 -d | sh -s -- /workspace $token 60"

say "boot cang with --workspace-disk $disk_dir --workspace-relay"
(
  cd "$launch_dir" || exit 1
  export XDG_CONFIG_HOME="$out_dir/config" XDG_STATE_HOME="$out_dir/state" \
    CANG_IMAGE="$container_ref"
  exec timeout "$timeout_seconds" "$cang_bin" \
    --mem "$mem_gib" --alloc hardened --seccomp=off --landlock=off --root --registry off \
    --workspace-disk "$disk_dir" --workspace-relay --log-level debug --preserve-debug \
    -- sh -c "$probe_cmd"
) >"$log" 2>&1 &
cang_pid=$!

mounted=1
mount_fstype=""
deadline=$((SECONDS + wait_seconds))
while [ "$SECONDS" -lt "$deadline" ]; do
  if ! kill -0 "$cang_pid" 2>/dev/null; then
    break
  fi
  fstype="$(findmnt -n -o FSTYPE -T "$launch_dir" 2>/dev/null | head -1 || true)"
  case "$fstype" in
    fuse|fuseblk) mounted=0; mount_fstype="$fstype"; break ;;
  esac
  sleep 0.2
done
say "relay mount visible: $([ "$mounted" -eq 0 ] && echo yes || echo no)"

sentinel_wait_rc=125
sentinel_rc=125
write_rc=125
reply_wait_rc=125
reply_read_rc=125
if [ "$mounted" -eq 0 ]; then
  timeout 30 sh -c 'while [ ! -s "$1" ]; do sleep 0.2; done' _ "$launch_dir/guest-sentinel.txt" \
    2>"$out_dir/logs/host-sentinel-wait.err"
  sentinel_wait_rc=$?
  timeout 20 cat "$launch_dir/guest-sentinel.txt" >"$out_dir/logs/host-sentinel.txt" 2>"$out_dir/logs/host-sentinel.err"
  sentinel_rc=$?
  timeout 20 sh -c 'printf "%s\n" "$1" > "$2"' _ "$token" "$launch_dir/host-request.txt" \
    2>"$out_dir/logs/host-write.err"
  write_rc=$?
  timeout 40 sh -c 'while [ ! -s "$1" ]; do sleep 0.2; done' _ "$launch_dir/guest-reply.txt" \
    2>"$out_dir/logs/host-reply-wait.err"
  reply_wait_rc=$?
  timeout 20 cat "$launch_dir/guest-reply.txt" >"$out_dir/logs/host-reply.txt" \
    2>"$out_dir/logs/host-reply.err"
  reply_read_rc=$?
fi

wait "$cang_pid"
cang_rc=$?
say "cang exit: $cang_rc (log: $log)"

task_log="$(find "$out_dir/state" -type f -name helper.stderr.log -printf '%T@ %p\n' 2>/dev/null |
  sort -n | tail -1 | cut -d' ' -f2-)"

fail=0
require() { # require <name> <ok 0|1> <desc> [detail]
  local name="$1" ok="$2" desc="$3" detail="${4-}" verdict
  if [ "$ok" -eq 0 ]; then
    verdict=PASS
  else
    verdict=FAIL
    fail=1
  fi
  echo "$verdict $name: $desc${detail:+ ($detail)}"
  echo "$verdict $name: $desc${detail:+ ($detail)}" >> "$summary"
}

sentinel="$(cat "$out_dir/logs/host-sentinel.txt" 2>/dev/null | tr -d '\r\n' || true)"
reply="$(cat "$out_dir/logs/host-reply.txt" 2>/dev/null | tr -d '\r\n' || true)"
require relay-mounted "$mounted" "the launch directory is a FUSE mount" \
  "findmnt type ${mount_fstype:-not-fuse}"
require host-read-sentinel \
  "$([ "$sentinel_wait_rc" -eq 0 ] && [ "$sentinel_rc" -eq 0 ] &&
     [ "$sentinel" = "guest-sentinel" ] && echo 0 || echo 1)" \
  "the host reads the guest-created sentinel through the relay" \
  "wait_rc=$sentinel_wait_rc rc=$sentinel_rc value=${sentinel:-<empty>}"
require host-write-request "$([ "$write_rc" -eq 0 ] && echo 0 || echo 1)" \
  "the host writes a request into the mounted tree" "rc=$write_rc"
require host-read-reply \
  "$([ "$reply_wait_rc" -eq 0 ] && [ "$reply_read_rc" -eq 0 ] &&
     [ "$reply" = "guest-reply:$token" ] && echo 0 || echo 1)" \
  "the guest sees the host write and the host reads its reply" \
  "wait_rc=$reply_wait_rc read_rc=$reply_read_rc value=${reply:-<empty>}"
require cang-exit "$([ "$cang_rc" -eq 0 ] && echo 0 || echo 1)" \
  "cang exits 0 after the guest round trip" "exit $cang_rc"

stall=0
grep -Fq 'relay-pump: STALL' "$log" 2>/dev/null && stall=1
require no-relay-stall "$([ "$stall" -eq 0 ] && echo 0 || echo 1)" \
  "the pump log has no STALL report" "log: $log"

fault_ok=1
if [ -n "$task_log" ] && [ -f "$task_log" ] &&
   ! grep -Eq 'Oops:|kernel BUG|invalid guest address' "$task_log" &&
   ! grep -Eq 'Oops:|kernel BUG|invalid guest address' "$log"; then
  fault_ok=0
fi
require no-guest-kernel-fault "$fault_ok" \
  "the guest kernel log has no virtio-console Oops or invalid guest address" \
  "helper log: ${task_log:-<missing>}"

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
