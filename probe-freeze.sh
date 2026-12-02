#!/bin/sh
# Stall arm v3: one long-lived reader (cat appends as bytes arrive) plus a writer
# that must stop when the host sink is undrained.
set -u
P=/workspace
: > $P/freeze-progress.log
: > $P/freeze-input.log
: > $P/freeze-heartbeat.log
vport=
for n in /sys/class/virtio-ports/*/name; do
  if [ "$(cat "$n" 2>/dev/null)" = "cang-pty" ]; then
    vport=$(basename "$(dirname "$n")")
  fi
done
echo "RESULT: vport=$vport"
[ -n "$vport" ] || { echo "RESULT: no port"; exit 1; }
exec 4<>"/dev/$vport" || { echo "RESULT: open failed"; exit 1; }
echo "RESULT: open ok"
( cat <&4 >> $P/freeze-input.log ) &
echo "RESULT: reader started"
(
  i=0
  while [ $i -lt 60 ]; do
    echo "HB $i" >> $P/freeze-heartbeat.log
    sleep 1
    i=$((i+1))
  done
) &
echo "RESULT: heartbeat started"
i=0
while [ $i -lt 64 ]; do
  printf 'X%4094d' "$i" >&4 || { echo "RESULT: write failed at i=$i"; break; }
  echo "chunk $i"
  i=$((i+1))
done
echo "RESULT: writer done i=$i"

