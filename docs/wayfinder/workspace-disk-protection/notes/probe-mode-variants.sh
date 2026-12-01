#!/usr/bin/env bash
# Probe for docs/wayfinder/workspace-disk-protection ticket 02: what each mode
# variant lets the caller do, and what it costs cang's own read-outs.
#
# Every combination is created inside the keep-id namespace (so the owner is the
# subordinate id cang maps, exactly as the seam creates it), then measured from a
# plain caller shell and, for the read-outs that matter, from inside the namespace.
set -u

ROOT=$(mktemp -d "${TMPDIR:-/tmp}/wd-modes.XXXXXX")
SIZE=268435456

HOST_UID=$(id -u); HOST_GID=$(id -g)
USER_NAME=$(id -un)
SUB_UID=$(awk -F: -v u="$USER_NAME" '$1==u{print $2}' /etc/subuid)
SUB_UID_COUNT=$(awk -F: -v u="$USER_NAME" '$1==u{print $3}' /etc/subuid)
SUB_GID=$(awk -F: -v u="$USER_NAME" '$1==u{print $2}' /etc/subgid)
SUB_GID_COUNT=$(awk -F: -v u="$USER_NAME" '$1==u{print $3}' /etc/subgid)
uid_args=(); for r in "0:$SUB_UID:$HOST_UID" "$HOST_UID:$HOST_UID:1" "$((HOST_UID+1)):$((SUB_UID+HOST_UID)):$((SUB_UID_COUNT-HOST_UID))"; do uid_args+=("--map-users=$r"); done
gid_args=(); for r in "0:$SUB_GID:$HOST_GID" "$HOST_GID:$HOST_GID:1" "$((HOST_GID+1)):$((SUB_GID+HOST_GID)):$((SUB_GID_COUNT-HOST_GID))"; do gid_args+=("--map-groups=$r"); done
ns() { unshare --user --mount --fork --kill-child --propagation private "${uid_args[@]}" "${gid_args[@]}" --setuid 0 --setgid 0 --keep-caps "$@"; }

build() {  # $1 combo dir, $2 dir mode, $3 image mode
  local d=$1 dm=$2 im=$3
  # Created inside the namespace, so the owner is the subordinate id the seam
  # produces - creating them as the caller and only chmod-ing would prove nothing.
  D="$d" DM="$dm" IM="$im" SIZE="$SIZE" ns bash -c '
    mkdir -p "$D/work"
    truncate -s "$SIZE" "$D/work/workspace.raw"
    mkfs.btrfs -q -L CANG_WORKSPACE "$D/work/workspace.raw"
    chmod "$DM" "$D/work"
    chmod "$IM" "$D/work/workspace.raw"
    chmod 0755 "$D"
  ' >/dev/null 2>&1
}

measure() {  # $1 combo dir, $2 label
  local d=$1 label=$2 img="$1/work/workspace.raw"
  echo "== $label"
  echo "   modes: dir $(stat -c %a "$d/work"), image $(stat -c %a "$img")   owners: $(stat -c %u:%g "$d/work") / $(stat -c %u:%g "$img")"
  ls "$d/work" >/dev/null 2>&1 && echo "   caller ls dir:            OK" || echo "   caller ls dir:            EACCES"
  stat -c %s "$img" >/dev/null 2>&1 && echo "   caller stat image:        OK ($(stat -c %s "$img") bytes)" || echo "   caller stat image:        EACCES"
  blkid -o value -s TYPE "$img" >/dev/null 2>&1 && echo "   caller blkid (opens+r):   OK ($(blkid -o value -s TYPE "$img"))" || echo "   caller blkid (opens+r):   fails"
  ( touch "$d/work/x" ) >/dev/null 2>&1 && echo "   caller create inside:     OK  <-- unprotected" || echo "   caller create inside:     EACCES"
  ns test -s "$img" 2>/dev/null && echo "   in-ns image present:      OK" || echo "   in-ns image present:      no"
  local before; before=$(ns stat -c %s "$img" 2>/dev/null)
  rm -rf "$d" >/dev/null 2>&1; local rc=$?
  local after; after=$(ns stat -c %s "$img" 2>/dev/null)
  echo "   caller rm -rf parent:     exit $rc; image after: ${after:-gone} (was ${before:-?})"
  test -e "$d" && echo "   directory survives:       yes" || echo "   directory survives:       no"
  echo
}

for dm in 700 750 755; do
  for im in 644 600; do
    d="$ROOT/${dm}-${im}"
    build "$d" "$dm" "$im"
    measure "$d" "dir $dm / image $im"
  done
done

echo "== reclaim"
podman unshare rm -rf "$ROOT" >/dev/null 2>&1
echo "   reclaimed: $(test -e "$ROOT" && echo no || echo yes)"
