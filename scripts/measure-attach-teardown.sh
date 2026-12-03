#!/bin/bash
# Promote the teardown measurement from /tmp into an evidence arm worth keeping.
set -u
transport="${1:-console}"
cd /home/dev/cang/cang
BIN=./result/bin/cang
D=/tmp/teardown-$transport
rm -rf "$D"; mkdir -p "$D"
for h in $($BIN ps 2>/dev/null | awk 'NR>1 {print $1}'); do $BIN kill "$h" >/dev/null 2>&1; done
sleep 2
[ "$transport" = vsock ] && export CANG_PTY_TRANSPORT=vsock || unset CANG_PTY_TRANSPORT
pattern='^\S*/cang --root --log-level info --guest-init'
now_ms() { echo $(( $(date +%s%N) / 1000000 )); }
( sleep 25; now_ms > "$D/t0"; printf 'exit\n' ) | timeout 260 script -q -e -c \
  "stty rows 40 cols 120; exec $BIN --root --log-level info --guest-init $PWD/result-musl/bin/cang-guest-init -- bash -l" \
  "$D/typescript.log" > "$D/stdout.log" 2> "$D/stderr.log" &
SPID=$!
snapped=0
for i in $(seq 1 500); do
  cg=$(pgrep -f "$pattern" | head -1)
  if [ -z "$cg" ]; then
    t1=$(now_ms)
    [ -f "$D/t0" ] && echo "RESULT transport=$transport exit_to_cli_gone=$(( (t1 - $(cat "$D/t0")) / 1000 ))s" \
                    || echo "RESULT transport=$transport exited before the exit keystroke"
    break
  fi
  if [ $snapped -eq 0 ] && [ -f "$D/t0" ] && [ $(( $(now_ms) - $(cat "$D/t0") )) -gt 12000 ]; then
    snapped=1
    echo "=== threads 12 s after the guest exited (pid $cg):"
    for t in /proc/$cg/task/*; do
      printf '  %-8s %-24s %s\n' "$(basename "$t")" "$(cat "$t/comm" 2>/dev/null)" "$(cat "$t/wchan" 2>/dev/null)"
    done
  fi
  sleep 0.5
done
[ $i -ge 500 ] && echo "RESULT transport=$transport never exited within 250 s"
kill $SPID 2>/dev/null; wait $SPID 2>/dev/null
echo "evidence: $D"

