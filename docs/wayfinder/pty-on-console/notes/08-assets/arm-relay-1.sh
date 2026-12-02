#!/bin/bash
# Live arm for map `pty-on-console` ticket 06: the worker's relay socket.
# The launch has no terminal to attach with (its stdin is a file), so the arm's
# own client is the only client: it reads the pump's `Hello`, sends `Attach`,
# drives `stty size`, a resize, and an exit.
set -u
cd /home/dev/cang/cang-pty-console
D=$PWD/.scratch/pty-console/relay-1
rm -rf "$D"; mkdir -p "$D"
TASKS=/home/dev/disp/cang/cang-pty-console/tasks
BEFORE=$(ls "$TASKS" 2>/dev/null | sort)
export CANG_PTY_CONSOLE_PORT=cang-pty
export CANG_PROTO_PTY_CONSOLE="$D"
export CANG_PROTO_PTY_RELAY=1
export CANG_PROTO_CONSOLE_TRACE=1
timeout 240 ./result-proto/bin/cang --root --preserve-debug --log-level debug \
  --guest-init "$PWD/result-musl/bin/cang-guest-init" \
  -- bash -l < /dev/null > "$D/host.stdout.log" 2> "$D/host.stderr.log" &
CANG=$!
echo "launched $CANG"
TASK=
for _ in $(seq 1 90); do
  NEW=$(ls "$TASKS" 2>/dev/null | sort)
  for t in $NEW; do case "$BEFORE" in *"$t"*) continue ;; esac; TASK=$t; done
  [ -n "$TASK" ] && break
  sleep 1
done
if [ -z "${TASK:-}" ]; then echo "RESULT: no task dir"; kill $CANG; exit 1; fi
SOCK="$TASKS/$TASK/pty-port.sock"
for _ in $(seq 1 90); do
  if [ -S "$SOCK" ] && [ -O "$SOCK" ]; then break; fi
  sleep 1
done
echo "RESULT: socket=$SOCK"; ls -l "$SOCK" || true
perl "$PWD/.scratch/pty-console/relay-client.pl" "$SOCK"
echo "client_exit=$?"
sleep 5
wait $CANG 2>/dev/null; echo "cang_exit=$?"
