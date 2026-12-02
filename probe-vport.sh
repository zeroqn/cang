#!/bin/sh
# Prototype probe v5 (map `pty-on-console`, ticket 01): with the fork's console
# trace on, show exactly which side of the guest->host path stops.
set -u
node=/dev/vport2p0
echo "== id: $(id)"
exec 3<>"$node" || { echo "RESULT: open failed"; exit 4; }
echo "== host -> guest: expect the 30 canned bytes"
timeout 3 dd bs=64 count=1 <&3 2>/dev/null | od -c | head -3
echo "== guest -> host: bounded write, then report what it did"
( printf 'GUEST-WROTE-ON-CANG-PTY' >&3; echo "WRITE-RETURNED rc=$?" ) >/workspace/write.result 2>&1 &
wpid=$!
for i in 1 2 3 4 5 6 7 8 9 10; do
  if [ -s /workspace/write.result ]; then break; fi
  sleep 0.5
done
echo "write.result: $(cat /workspace/write.result 2>/dev/null || echo '<still blocked>')"
echo "wchan=$(cat /proc/$wpid/wchan 2>/dev/null)"
kill -9 $wpid 2>/dev/null
echo "RESULT: done"
