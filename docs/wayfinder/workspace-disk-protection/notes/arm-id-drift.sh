#!/usr/bin/env bash
# Arm for docs/wayfinder/workspace-disk-protection ticket 06: the two drift refusals.
set -u
CANG=${CANG:-$(pwd)/result/bin/cang}
ROOT=$(mktemp -d "${TMPDIR:-/tmp}/wd-drift.XXXXXX")

HOST_UID=$(id -u); HOST_GID=$(id -g); USER_NAME=$(id -un)
SUB_UID=$(awk -F: -v u="$USER_NAME" '$1==u{print $2}' /etc/subuid)
SUB_UID_COUNT=$(awk -F: -v u="$USER_NAME" '$1==u{print $3}' /etc/subuid)
SUB_GID=$(awk -F: -v u="$USER_NAME" '$1==u{print $2}' /etc/subgid)
SUB_GID_COUNT=$(awk -F: -v u="$USER_NAME" '$1==u{print $3}' /etc/subgid)
uid_args=(); for r in "0:$SUB_UID:$HOST_UID" "$HOST_UID:$HOST_UID:1" "$((HOST_UID+1)):$((SUB_UID+HOST_UID)):$((SUB_UID_COUNT-HOST_UID))"; do uid_args+=("--map-users=$r"); done
gid_args=(); for r in "0:$SUB_GID:$HOST_GID" "$HOST_GID:$HOST_GID:1" "$((HOST_GID+1)):$((SUB_GID+HOST_GID)):$((SUB_GID_COUNT-HOST_GID))"; do gid_args+=("--map-groups=$r"); done
ns() { unshare --user --mount --fork --kill-child --propagation private "${uid_args[@]}" "${gid_args[@]}" --setuid 0 --setgid 0 --keep-caps "$@"; }

cd "$ROOT"
echo "== 0. create a disk, then drift its owner to another subordinate id"
"$CANG" --workspace-disk one --workspace-size 256M -- true >/dev/null 2>&1
echo "   as created: $(stat -c 'uid=%u gid=%g' one)"
# outer 200000 is inner 1001 + (200000 - (SUB_UID + HOST_UID)) for this host's map
DRIFT_OUTER=$((SUB_UID + HOST_UID + 30000))
DRIFT_INNER=$((HOST_UID + 1 + 30000))
ns chown -R "$DRIFT_INNER:$DRIFT_INNER" one >/dev/null 2>&1
echo "   after drift: outer $(stat -c 'uid=%u' one) == inner $DRIFT_INNER in cang's map"

echo
echo "== 1. the refusal a drifted-but-subordinate owner gets"
"$CANG" --workspace-disk one --workspace-size 256M -- true 2>&1 | head -4 | sed 's/^/   /'

echo
echo "== 2. the remedy it names, run as written"
podman unshare chown -R 1:1 one 2>&1 | sed 's/^/   /'
echo "   after: outer $(stat -c 'uid=%u gid=%g' one)"
"$CANG" --workspace-disk one --workspace-size 256M -- true 2>&1 | grep -c 'workspace disk directory' | sed 's/^/   refusals now: /'

echo
echo "== 3. reclaim"
podman unshare rm -rf "$ROOT" >/dev/null 2>&1
echo "   reclaimed: $(test -e "$ROOT" && echo no || echo yes)"
