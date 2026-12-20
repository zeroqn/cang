#!/bin/sh
# In-guest half of the workspace trim smoke. One script, three phases chosen by
# the argument: `seed` creates the kept files and the large file to free, `free`
# remounts /workspace with nodiscard and deletes only large.bin, and `verify`
# proves the kept files survived and the workspace is still writable after trim.
#
# It never decides PASS/FAIL itself; every fact is printed as a `RESULT key=value`
# line on stdout, and the host scores the console. A --workspace-disk launch's
# /workspace is the disk image, so a file written there is invisible to the host.
set -u

phase="${1:-}"
case "$phase" in
  seed | free | verify) ;;
  *)
    echo "usage: run-guest-trim.sh seed|free|verify" >&2
    exit 2
    ;;
esac

E=/tmp/workspace-trim-smoke
rm -rf "$E"
mkdir -p "$E"
: > "$E/trace.txt"

root=/workspace/trim-smoke
sentinel="$root/keep/sentinel.txt"
random="$root/keep/random.bin"
large="$root/large.bin"

exists() { if [ -e "$1" ]; then echo yes; else echo no; fi; }

sha() {
  if [ -f "$1" ]; then
    out="$(sha256sum "$1" 2>/dev/null | cut -d' ' -f1)"
    if [ -n "${out:-}" ]; then echo "$out"; else echo missing; fi
  else
    echo missing
  fi
}

fs_type=unknown
while read -r dev mnt fstype rest; do
  if [ "$mnt" = "/workspace" ]; then
    fs_type="$fstype"
    break
  fi
done < /proc/mounts

if [ "$phase" = seed ]; then
  mkdir -p "$root/keep"
  printf 'cang workspace trim smoke sentinel v1\n' > "$sentinel"
  dd if=/dev/urandom of="$random" bs=1M count=1 2>/dev/null
  dd if=/dev/urandom of="$large" bs=1M count=64 2>/dev/null
  sync
  large_bytes=0
  if [ -f "$large" ]; then large_bytes="$(wc -c < "$large")"; fi
  echo "RESULT phase=seed"
  echo "RESULT fs_type=$fs_type"
  echo "RESULT sentinel_sha=$(sha "$sentinel")"
  echo "RESULT random_sha=$(sha "$random")"
  echo "RESULT large_bytes=$large_bytes"
  exit 0
fi

if [ "$phase" = free ]; then
  # Keep the deletion from reaching the host as an automatic discard: trim has to
  # be the thing that reclaims, so dry-run can be shown to reclaim nothing.
  remount_rc=0
  mount -o remount,nodiscard /workspace || remount_rc=$?
  mount_line="$(grep ' /workspace ' /proc/mounts 2>/dev/null | head -n 1)"
  # btrfs omits `nodiscard` from the mount options when discard is off, so treat
  # the absence of a discard option as nodiscard too.
  options="$(printf '%s\n' "$mount_line" | awk '{print $4}')"
  nodiscard=yes
  case ",$options," in
    *,discard,* | *,discard=*) nodiscard=no ;;
  esac
  if [ "$remount_rc" -ne 0 ] || [ "$nodiscard" != yes ]; then
    echo "RESULT phase=free"
    echo "RESULT remount_nodiscard=$nodiscard"
    echo "RESULT remount_rc=$remount_rc"
    echo "RESULT mount_line=$mount_line"
    exit 1
  fi
  rm -f "$large"
  sync
  echo "RESULT phase=free"
  echo "RESULT large_exists=$(exists "$large")"
  echo "RESULT sentinel_sha=$(sha "$sentinel")"
  echo "RESULT random_sha=$(sha "$random")"
  echo "RESULT mount_line=$mount_line"
  echo "RESULT remount_nodiscard=$nodiscard"
  exit 0
fi

# verify
post="$root/post-trim.txt"
post_ok=no
post_read_sha=missing
post_written_sha=missing
if printf 'cang workspace trim smoke post-trim v1\n' > "$post"; then
  sync
  post_written_sha="$(sha "$post")"
  if cat "$post" > "$E/post-readback.txt" 2>/dev/null; then
    post_read_sha="$(sha "$E/post-readback.txt")"
  fi
  if [ "$post_written_sha" != missing ] && [ "$post_written_sha" = "$post_read_sha" ]; then
    post_ok=yes
  fi
fi
csum="$(dmesg 2>/dev/null | grep -c 'csum failed' || true)"
echo "RESULT phase=verify"
echo "RESULT fs_type=$fs_type"
echo "RESULT sentinel_exists=$(exists "$sentinel")"
echo "RESULT random_exists=$(exists "$random")"
echo "RESULT large_exists=$(exists "$large")"
echo "RESULT sentinel_sha=$(sha "$sentinel")"
echo "RESULT random_sha=$(sha "$random")"
echo "RESULT post_sha=$post_read_sha"
echo "RESULT post_written_sha=$post_written_sha"
echo "RESULT post_ok=$post_ok"
echo "RESULT dmesg_csum=$csum"
exit 0
