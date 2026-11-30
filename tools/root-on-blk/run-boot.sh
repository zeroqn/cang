#!/usr/bin/env bash
# One boot of the root-on-blk probe.
#
#   run-boot.sh <campaign-dir> <label> [extra cang args...]
#
# The probe script is bind-mounted from the campaign directory (`-v`), never
# copied into either arm and never carried on the command line: both arms stay
# byte-identical to the image's tree, and the guest command stays short.
#
# The blk arm's tree image is attached by cang (CANG_PROTO_EXTRA_DISK, a
# prototype-only seam) and mounted here by its own btrfs label, not by device
# letter: letters depend on attachment order.
set -uo pipefail

camp="${1:?usage: run-boot.sh <campaign> <label> [cang args...]}"
label="${2:?usage: run-boot.sh <campaign> <label> [cang args...]}"
shift 2

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cang_bin="${CANG_BIN:?set CANG_BIN to the cang binary under test}"
image="${CANG_IMAGE:-localhost/cang:latest}"
storage_conf="${CONTAINERS_STORAGE_CONF:?set CONTAINERS_STORAGE_CONF}"
mem="${CANG_MEM_GIB:-4}"
timeout_seconds="${CANG_BOOT_TIMEOUT:-900}"

mkdir -p "$camp/config/cang" "$camp/logs" "$camp/launch/$label" "$camp/guest"
cp "$here/probe.py" "$camp/guest/probe.py"
chmod 0755 "$camp/guest/probe.py"

cat > "$camp/config/cang/cang.toml" <<EOF
[state]
location = "$camp/state"

[task-rootfs]
backend = "btrfs-snapshot"
EOF

probe_run='dev=$(blkid -L CANG_PROTO_TREE); echo "PROTO_DEV=$dev"; mkdir -p /mnt/cang-proto; mount -t btrfs "$dev" /mnt/cang-proto && echo PROTO_MOUNTED; python3 /mnt/cang-probe/probe.py'

args=(--mem "$mem" --root --seccomp=off --landlock=off --no-workspace-relay
      -v "$camp/guest:/mnt/cang-probe:ro")
while [ "$#" -gt 0 ]; do
  case "$1" in
    WSIMG) args+=(--workspace-disk "$camp/ws.raw"); shift ;;
    *) args+=("$1"); shift ;;
  esac
done
args+=(-- sh -c "$probe_run")

console="$camp/logs/cang-$label.console"
echo "== boot $label" >&2
( cd "$camp/launch/$label" \
    && env XDG_CONFIG_HOME="$camp/config" XDG_STATE_HOME="$camp/state" \
       CONTAINERS_STORAGE_CONF="$storage_conf" \
       CANG_IMAGE="$image" \
       CANG_PROTO_EXTRA_DISK="$camp/tree.raw" \
       timeout "$timeout_seconds" \
       script -q -e -c "$cang_bin $(printf '%q ' "${args[@]}")" /dev/null ) \
  >"$console" 2>&1
rc=$?
echo "$rc" > "$camp/logs/$label.rc"
echo "== exit $label: $rc (console $console)" >&2
[[ "$rc" -eq 0 ]]
