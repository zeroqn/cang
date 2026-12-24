#!/usr/bin/env sh
set -eu
dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
bin="${TMPDIR:-/tmp}/cang-console-backpressure-ab.$$"
trap 'rm -f "$bin"' EXIT
gcc -std=c11 -Wall -Wextra -Werror -O2 "$dir/ab.c" -o "$bin"
"$bin"
