#!/usr/bin/env bash
# Arm for docs/wayfinder/workspace-disk-protection ticket 07: a boot from the built
# tree, the directory cang creates, the deletion that fails, and the escape hatch.
set -u
CANG=${CANG:-$(pwd)/result/bin/cang}
IMAGE=${IMAGE:-ghcr.io/zeroqn/cang:latest}
ROOT=$(mktemp -d /tmp/wd-live7.XXXXXX)
echo "root: $ROOT"
cd "$ROOT" || exit 1

plain() { "$@" 2>&1 | tail -4; }
echo
echo "== 1. launch, image in a directory cang creates: cang work -- bash -lc 'findmnt /workspace'"
timeout 900 "$CANG" work --workspace-size 8G -- bash -lc 'findmnt /workspace; echo GUEST_OK' 2>&1 | grep -vE '^cang: pulling|^Copying blob|^Getting image' | tail -12
echo "   launch exit: $?"

echo
echo "== 2. what the host sees"
stat -c '   %n uid=%u gid=%g mode=%a size=%s' work work/workspace.raw 2>&1
blkid -o value -s TYPE work/workspace.raw | sed 's/^/   filesystem: /'

echo
echo "== 3. cang workspace status <directory>"
"$CANG" workspace status work 2>&1 | head -6 | sed 's/^/   /'

echo
echo "== 4. rm -rf of the launch root, from the caller"
cd /tmp || exit 1
rm -rf "$ROOT" > "$ROOT.rmout" 2>&1
echo "   rm -rf exit: $?"
sed 's/^/   rm: /' "$ROOT.rmout" | head -3
echo "   caller-side test -e (proves nothing, recorded for the trap): $([ -e "$ROOT/work/workspace.raw" ] && echo yes || echo no)"
# in-namespace existence check
HOST_UID=$(id -u); HOST_GID=$(id -g); USER_NAME=$(id -un)
SUB_UID=$(awk -F: -v u="$USER_NAME" '$1==u{print $2}' /etc/subuid)
SUB_UID_COUNT=$(awk -F: -v u="$USER_NAME" '$1==u{print $3}' /etc/subuid)
SUB_GID=$(awk -F: -v u="$USER_NAME" '$1==u{print $2}' /etc/subgid)
SUB_GID_COUNT=$(awk -F: -v u="$USER_NAME" '$1==u{print $3}' /etc/subgid)
uid_args=(); for r in "0:$SUB_UID:$HOST_UID" "$HOST_UID:$HOST_UID:1" "$((HOST_UID+1)):$((SUB_UID+HOST_UID)):$((SUB_UID_COUNT-HOST_UID))"; do uid_args+=("--map-users=$r"); done
gid_args=(); for r in "0:$SUB_GID:$HOST_GID" "$HOST_GID:$HOST_GID:1" "$((HOST_GID+1)):$((SUB_GID+HOST_GID)):$((SUB_GID_COUNT-HOST_GID))"; do gid_args+=("--map-groups=$r"); done
ns() { unshare --user --mount --fork --kill-child --propagation private "${uid_args[@]}" "${gid_args[@]}" --setuid 0 --setgid 0 --keep-caps "$@"; }
ns stat -c '   in-namespace: %n persists, %s bytes' "$ROOT/work/workspace.raw" 2>&1 | head -2

echo
echo "== 5. reclaim with the documented escape hatch, then a clean recreate"
podman unshare rm -rf "$ROOT"
echo "   reclaimed: $(test -e "$ROOT" && echo no || echo yes)"
mkdir -p "$ROOT" && cd "$ROOT" || exit 1
timeout 900 "$CANG" work --workspace-size 8G -- true 2>&1 | tail -3 | sed 's/^/   /'
stat -c '   %n uid=%u gid=%g mode=%a size=%s' work work/workspace.raw 2>&1
podman unshare rm -rf "$ROOT" >/dev/null 2>&1
echo "   cleaned: $(test -e "$ROOT" && echo no || echo yes)"
