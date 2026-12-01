#!/usr/bin/env bash
# Row 9 of ticket 07, third attempt: the marker must be *writable*, so leave the tree
# under 10% free but not full - a full tree cannot record its own number, and the
# host reads "no marker" as "do not grow" by design.
set -u
CANG=${CANG:-$(pwd)/result/bin/cang}
ROOT=$(mktemp -d /tmp/wd-grow4.XXXXXX); cd "$ROOT" || exit 1
mkdir -p mnt
echo "root: $ROOT   host free: $(df -h --output=avail "$ROOT" | tail -1)"

echo
echo "== 1. 2 GiB image, filled to about 7% free"
timeout 900 "$CANG" work --workspace-size 2G -- bash -lc \
  'dd if=/dev/zero of=/workspace/fill bs=1M count=1708 2>&1 | tail -1; df -h /workspace | tail -1' 2>&1 | tail -2
echo "   image: $(stat -c %s work/workspace.raw)"

echo
echo "== 2. one more boot, so the marker records the filled state"
timeout 900 "$CANG" work -- bash -lc 'df -h /workspace | tail -1; ls -l /workspace/.cang/free-bytes; cat /workspace/.cang/free-bytes' 2>&1 | tail -4 | sed 's/^/   /'

echo
echo "== 3. a serve on that image reads the marker and decides"
timeout 150 "$CANG" workspace serve "$ROOT/work" --mount-at "$ROOT/mnt" 2>&1 | grep -E '^cang:|grew|host has only' | head -4 | sed 's/^/   /'
echo "   image after the decision: $(stat -c %s work/workspace.raw)"

echo
echo "== 4. grown by hand instead, the same serve prints no grow line"
timeout 900 "$CANG" disk resize --workspace-disk work 40G 2>&1 | tail -1 | sed 's/^/   /'
timeout 150 "$CANG" workspace serve "$ROOT/work" --mount-at "$ROOT/mnt" 2>&1 | grep -cE 'grew the workspace image|did not grow' | sed 's/^/   grow lines: /'

echo
echo "== 5. reclaim"
podman unshare rm -rf "$ROOT" >/dev/null 2>&1
echo "   cleaned: $(test -e "$ROOT" && echo no || echo yes)"
