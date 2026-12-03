#!/bin/bash
# Live arm: the PTY through a REAL terminal (map `pty-on-console`, ticket 04 +
# 05 + 08 leftovers). `script` allocates a pty, sets it to 40x120, and runs the
# launch inside it, so the CLI has a terminal to read a size from and a tty to
# forward keystrokes from. This is the one gap the earlier arms could not close:
# they ran the CLI with stdin=/dev/null.
set -u
cd /home/dev/cang/cang
D=${TMPDIR:-/tmp}/cang-pty-tty
rm -rf "$D"; mkdir -p "$D"
export CANG_PTY_TRANSPORT=console
unset CANG_PROTO_PTY_CONSOLE CANG_PROTO_PTY_RELAY CANG_PTY_CONSOLE_PORT
IN="$D/keys"
# Keystrokes the pty sees: report the size, prove input reaches the payload, quit.
printf 'stty size\necho INTERACTIVE-OK\nexit\n' > "$IN"
timeout 240 script -q -e -c \
  "stty rows 40 cols 120; exec ./result/bin/cang --root --log-level debug --guest-init $PWD/result-musl/bin/cang-guest-init -- bash -l" \
  "$D/typescript.log" < "$IN" > "$D/stdout.log" 2> "$D/stderr.log"
echo "cang_exit=$?"

