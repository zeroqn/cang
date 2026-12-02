#!/bin/sh
# Single-opener check for ticket 02: a data port must refuse a second open.
set -u
vport=
for n in /sys/class/virtio-ports/*/name; do
  if [ "$(cat "$n" 2>/dev/null)" = "cang-pty" ]; then
    vport=$(basename "$(dirname "$n")")
  fi
done
echo "RESULT: vport=$vport"
exec 4<>"/dev/$vport" || { echo "RESULT: first open FAILED"; exit 1; }
echo "RESULT: first open ok"
( exec 5<>"/dev/$vport" 2>&1; echo "RESULT: second open rc=$?" )
( exec 6<>"/dev/$vport" 2>&1; echo "RESULT: third open (subshell) rc=$?" )
ls -l "/dev/$vport"
echo "RESULT: done"

