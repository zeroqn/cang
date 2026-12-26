#!/usr/bin/env sh
set -eu
dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
bin="${TMPDIR:-/tmp}/cang-console-control-ab.$$"
trap 'rm -f "$bin"' EXIT
${CC:-gcc} -std=c11 -Wall -Wextra -Werror -O2 "$dir/model.c" -o "$bin"
"$bin"
