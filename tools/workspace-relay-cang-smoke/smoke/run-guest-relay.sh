#!/bin/sh
# Guest half of tools/workspace-relay-cang-smoke.
#
# /workspace is the guest's btrfs tree served to the host through the
# workspace relay.  This script leaves one sentinel for the host to read,
# waits for the host to write a request through the reverse share, and writes
# the reply the host then reads back.
set -eu

root="${1:-/workspace}"
token="${2:-host-token}"
deadline="${3:-60}"

printf 'guest-sentinel\n' > "$root/guest-sentinel.txt"
sync

i=0
while [ "$i" -lt "$deadline" ]; do
  if [ -f "$root/host-request.txt" ]; then
    request="$(cat "$root/host-request.txt")"
    if [ "$request" != "$token" ]; then
      echo "GUEST_RESULT wrong-request=$request" >&2
      exit 1
    fi
    printf 'guest-reply:%s\n' "$request" > "$root/guest-reply.txt"
    sync
    echo "GUEST_RESULT ok request=$request"
    exit 0
  fi
  i=$((i + 1))
  sleep 1
done

echo "GUEST_RESULT timeout waiting for $root/host-request.txt" >&2
exit 1
