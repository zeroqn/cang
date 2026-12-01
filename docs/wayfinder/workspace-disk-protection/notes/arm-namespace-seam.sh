#!/usr/bin/env bash
# Arm for docs/wayfinder/workspace-disk-protection ticket 04.
#
# Two arms, because the interesting bound is the empty directory (ticket 02):
#
#   A. the disk is created -> the directory is owned by the keep-id id, and a
#      `rm -rf` of the tree above it fails while the image is intact;
#   B. the control: a failed format leaves the directory EMPTY, and `rm -rf`
#      removes it - the one state that is not protected.
#
# The child invocation is exactly what cang's parent builds (`op_args`), which the
# unit test `the_child_is_wrapped_in_the_same_keep_id_namespace_the_vm_steps_use`
# pins to `KeepIdLauncher::namespace_args()`; this script mirrors `keep_id_ranges`
# for the ids of the machine it runs on.
set -u

CANG=${CANG:-$(pwd)/result/bin/cang}
ROOT=$(mktemp -d "${TMPDIR:-/tmp}/wd-arm.XXXXXX")
SIZE=268435456          # 256 MiB: above btrfs's 109 MiB minimum
TOO_SMALL=33554432      # 32 MiB: below it, so mkfs refuses and the image is removed
PROJ="$ROOT/proj"       # arm A's tree
FAILED="$ROOT/failed"   # arm B's tree
mkdir -p "$PROJ" "$FAILED"

HOST_UID=$(id -u); HOST_GID=$(id -g)
USER_NAME=$(id -un)
SUB_UID=$(awk -F: -v u="$USER_NAME" '$1==u{print $2}' /etc/subuid)
SUB_UID_COUNT=$(awk -F: -v u="$USER_NAME" '$1==u{print $3}' /etc/subuid)
SUB_GID=$(awk -F: -v u="$USER_NAME" '$1==u{print $2}' /etc/subgid)
SUB_GID_COUNT=$(awk -F: -v u="$USER_NAME" '$1==u{print $3}' /etc/subgid)

uid_args=(); for r in "0:$SUB_UID:$HOST_UID" "$HOST_UID:$HOST_UID:1" \
  "$((HOST_UID+1)):$((SUB_UID+HOST_UID)):$((SUB_UID_COUNT-HOST_UID))"; do uid_args+=("--map-users=$r"); done
gid_args=(); for r in "0:$SUB_GID:$HOST_GID" "$HOST_GID:$HOST_GID:1" \
  "$((HOST_GID+1)):$((SUB_GID+HOST_GID)):$((SUB_GID_COUNT-HOST_GID))"; do gid_args+=("--map-groups=$r"); done

ns() {  # run a command as the id the keep-id namespace maps
  unshare --user --mount --fork --kill-child --propagation private \
    "${uid_args[@]}" "${gid_args[@]}" --setuid 0 --setgid 0 --keep-caps "$@"
}

echo "== 0. the ids this machine maps"
echo "   host uid/gid: $HOST_UID/$HOST_GID, subuid: $SUB_UID:$SUB_UID_COUNT"
ns id -u | sed 's/^/   uid inside the namespace: /'

echo
echo "== A1. the child creates the disk"
unshare --user --mount --fork --kill-child --propagation private \
  "${uid_args[@]}" "${gid_args[@]}" --setuid 0 --setgid 0 --keep-caps \
  "$CANG" internal workspace-disk-op prepare "$PROJ/work" "$SIZE"
echo "   child exit: $?"

echo
echo "== A2. what landed on the host"
stat -c '   %n uid=%u gid=%g mode=%a size=%s' "$PROJ/work" "$PROJ/work/workspace.raw"
blkid -o value -s TYPE "$PROJ/work/workspace.raw" | sed 's/^/   filesystem: /'

echo
echo "== A3. the caller cannot write inside the directory"
( touch "$PROJ/work/x" ) 2>&1 | tail -1 | sed 's/^/   create inside: /'

echo
echo "== A4. rm -rf of the tree above it"
cd "$ROOT" || exit 1
( rm -rf "$PROJ" ) 2>&1 | tail -2 | sed 's/^/   /'
echo "   rm -rf exit: ${PIPESTATUS[0]}"
ns test -s "$PROJ/work/workspace.raw" && echo "   in-namespace: the image is still there" || echo "   in-namespace: GONE"

echo
echo "== A5. a second run reuses it"
unshare --user --mount --fork --kill-child --propagation private \
  "${uid_args[@]}" "${gid_args[@]}" --setuid 0 --setgid 0 --keep-caps \
  "$CANG" internal workspace-disk-op prepare "$PROJ/work"
echo "   child exit: $?"

echo
echo "== B1. control: a format that fails leaves the directory empty"
unshare --user --mount --fork --kill-child --propagation private \
  "${uid_args[@]}" "${gid_args[@]}" --setuid 0 --setgid 0 --keep-caps \
  "$CANG" internal workspace-disk-op prepare "$FAILED/work" "$TOO_SMALL" 2>&1 | head -2 | sed 's/^/   /'
echo "   directory state: $(ls -A "$FAILED/work" 2>/dev/null | wc -l) entries, owner $(stat -c %u "$FAILED/work")"

echo
echo "== B2. control: an empty directory is removable"
rm -rf "$FAILED" 2>&1 | tail -1 | sed 's/^/   /'
echo "   rm -rf exit: ${PIPESTATUS[0]}  (survives: $(test -d "$FAILED/work" && echo yes || echo no))"

echo
echo "== C. reclaim (the documented escape hatch)"
podman unshare rm -rf "$ROOT"
echo "   reclaimed: $(test -e "$ROOT" && echo no || echo yes)"
