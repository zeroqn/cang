#!/bin/sh
# Prototype probe v3 (map `pty-on-console`, ticket 01): the host->guest
# direction works (verified arm2); the guest->host write hangs. Name the
# parked syscall and the port's sysfs shape instead of guessing.
set -u
node=/dev/vport2p0
echo "== id: $(id)"
echo "== sysfs for the port"
ls -l /sys/class/virtio-ports/vport2p0/ 2>&1
exec 3<>"$node" || { echo "RESULT: open failed"; exit 4; }
echo "== host -> guest (expect the 30 canned bytes)"
timeout 3 dd bs=64 count=1 <&3 2>/dev/null | od -c | head -3
echo "== guest -> host write, in the background so we can inspect it"
( printf 'GUEST-WROTE-ON-CANG-PTY' >&3; echo "WRITE-RETURNED $?" ) >/workspace/write.result 2>&1 &
wpid=$!
sleep 2
echo "== writer state: pid=$wpid"
echo "wchan=$(cat /proc/$wpid/wchan 2>/dev/null)"
awk '{print "state="$3}' /proc/$wpid/stat 2>/dev/null
grep -E '^(State|Name)' /proc/$wpid/status 2>/dev/null
cat /workspace/write.result 2>/dev/null
kill -9 $wpid 2>/dev/null
echo "== second attempt: separate write-only descriptor, 2s timeout"
if timeout 2 sh -c 'exec 4>"'"$node"'"; printf X >&4'; then
  echo "RESULT: separate write-only descriptor returned rc=0"
else
  echo "RESULT: separate write-only descriptor still blocked (rc=$?)"
fi
