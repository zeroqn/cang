#!/usr/bin/env bash
# Build the two btrfs images the root-on-blk arm needs, from the image rootfs
# cang already materialized (so both arms hold the same bytes).
#
#   tree.raw  label CANG_PROTO_TREE  the image's root entries MINUS nix/ and
#                                    workspace/ - the arm's read-only-ish tree
#   ws.raw    label CANG_WORKSPACE   an empty workspace disk for the
#                                    --workspace-disk boot, pre-marked so the
#                                    guest skips its one-time cargo and
#                                    magic-context seeds (they are not measured
#                                    here and would cost gigabytes over FUSE)
#
# mkfs.btrfs runs inside cang's keep-id user namespace (`cang unshare --`), the
# same namespace cang's own /nix lower uses: the source tree is owned by the
# container subuid and only appears writable/readable as root in that namespace.
set -euo pipefail

camp="${1:?usage: prepare-images.sh <campaign-dir> <image-rootfs>}"
rootfs="${2:?usage: prepare-images.sh <campaign-dir> <image-rootfs>}"
cang_bin="${CANG_BIN:-cang}"
command -v "$cang_bin" >/dev/null 2>&1 || { echo "prepare-images.sh: cang binary not found; pass CANG_BIN" >&2; exit 1; }
tree_bytes="${TREE_BYTES:-256M}"
ws_bytes="${WS_BYTES:-8G}"

farm="$camp/farm"
wsfarm="$camp/wsfarm"

rm -rf "$farm" "$wsfarm"
mkdir -p "$farm" "$wsfarm/cargo/magic-context"

# The root tree, minus the store (nix/, 8.2 GiB, not part of this arm) and minus
# /workspace (a mount point on the host side, not tree content).
for entry in $(ls -A "$rootfs" | grep -vx -e nix -e workspace); do
  cp -a --reflink=auto "$rootfs/$entry" "$farm/"
done

# The workspace disk's seeds, skipped by a marker rather than copied: the arm
# measures the root tree, and 2.4 GiB of registry/database over FUSE would
# dominate boot time without informing the comparison.
: > "$wsfarm/cargo/.keep"
: > "$wsfarm/cargo/magic-context/.keep"

ls -1 "$farm" | tr '\n' ' '; echo " <- farm"
du -sh "$farm" 2>/dev/null | cat

truncate -s "$tree_bytes" "$camp/tree.raw"
truncate -s "$ws_bytes" "$camp/ws.raw"

"$cang_bin" unshare -- mkfs.btrfs -q -L CANG_PROTO_TREE --rootdir="$farm" "$camp/tree.raw"
"$cang_bin" unshare -- mkfs.btrfs -q -L CANG_WORKSPACE --rootdir="$wsfarm" "$camp/ws.raw"

echo "reclaim with: cang unshare -- rm -rf $camp"
echo "images:"
ls -l "$camp/tree.raw" "$camp/ws.raw"
