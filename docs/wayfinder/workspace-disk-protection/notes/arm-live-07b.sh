#!/usr/bin/env bash
# Ticket 07, rows 3-5 that the first pass did not cover: the resize path through the
# seam, the serve lease naming the directory, and the empty-directory case observed.
set -u
CANG=${CANG:-$(pwd)/result/bin/cang}
ROOT=$(mktemp -d /tmp/wd-live7b.XXXXXX); cd "$ROOT" || exit 1
echo "root: $ROOT"

echo "== 6. resize through the namespace seam: cang disk resize --workspace-disk work 12G"
timeout 600 "$CANG" work --workspace-size 8G -- true >/dev/null 2>&1
stat -c '   before: %s bytes, uid %u' work/workspace.raw
timeout 900 "$CANG" disk resize --workspace-disk work 12G 2>&1 | tail -4 | sed 's/^/   /'
stat -c '   after:  %s bytes, uid %u' work/workspace.raw

echo
echo "== 7. the serve lease names the directory"
mkdir -p mnt
( timeout 120 "$CANG" workspace serve work --mount-at mnt > serve.log 2>&1 ) &
SERVE=$!
sleep 45
"$CANG" workspace status work 2>&1 | head -5 | sed 's/^/   /'
echo "   second serve on the same directory:"
timeout 60 "$CANG" workspace serve work --mount-at mnt 2>&1 | head -3 | sed 's/^/   /'
wait $SERVE 2>/dev/null
echo "   serve log tail:"; tail -3 serve.log | sed 's/^/   /'
echo "   host mount of the launch dir while served: $(mount | grep -c " $ROOT/mnt ") mountline(s)"

echo
echo "== 8. the empty-directory case, observed: image removed, directory empty, then removable"
podman unshare rm -rf work/workspace.raw 2>/dev/null || podman unshare rm -f work/workspace.raw >/dev/null 2>&1
echo "   entries in work after reclaiming the image: $(ls -A work 2>/dev/null | wc -l), owner $(podman unshare stat -c %u work 2>/dev/null)"
rm -rf work >/dev/null 2>&1; echo "   rm -rf of the empty directory: exit $? survives $(test -e work && echo yes || echo no)"

echo
echo "== 9. reclaim"
podman unshare rm -rf "$ROOT" >/dev/null 2>&1
echo "   cleaned: $(test -e "$ROOT" && echo no || echo yes)"
