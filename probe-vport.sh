#!/bin/sh
# Census probe (map `pty-on-console`, ticket 01): with the trace on, record
# which console device index each launch shape gives the port, and whether the
# guest's own PORT_OPEN happens.
set -u
echo "== id: $(id)"
echo "== census"
for f in /sys/class/virtio-ports/*/name; do
  [ -r "$f" ] && printf '%s = %s\n' "$(basename "$(dirname "$f")")" "$(cat "$f" 2>/dev/null)"
done
echo "== devices"
for d in /sys/bus/virtio/devices/*; do
  [ -r "$d/device" ] || continue
  printf '%s device=%s\n' "$(basename "$d")" "$(cat "$d/device" 2>/dev/null)"
done | sort
name=$(grep -lx 'cang-pty' /sys/class/virtio-ports/*/name 2>/dev/null | head -1)
if [ -z "$name" ]; then echo "RESULT: NO cang-pty PORT"; exit 3; fi
vport=$(basename "$(dirname "$name")")
echo "RESULT: vport=$vport"
exec 3<>"/dev/$vport" || { echo "RESULT: open failed"; exit 4; }
echo "RESULT: open ok"
echo "== read (expect the canned bytes)"
timeout 3 dd bs=64 count=1 <&3 2>/dev/null | od -c | head -2
echo "== write"
( printf 'GUEST-WROTE-ON-CANG-PTY' >&3; echo "WRITE-RETURNED rc=$?" ) >/workspace/write.result 2>&1 &
wpid=$!
for i in 1 2 3 4 5 6 7 8 9 10; do [ -s /workspace/write.result ] && break; sleep 0.5; done
echo "write.result: $(cat /workspace/write.result 2>/dev/null || echo '<still blocked>')"
echo "wchan=$(cat /proc/$wpid/wchan 2>/dev/null)"
kill -9 $wpid 2>/dev/null
echo "RESULT: done"
