#!/bin/bash
# The non-vacuity control for the arm's `--wedge-burst` row.
#
# It paints one full screen, waits, then sleeps for ever: the pump forwards a handful
# of frames after the burst and nothing of substance, so "survived a N byte stdin
# burst" must FAIL against it (measured: 6 frames in the last two seconds, against
# thousands for a storm). Without this, a row that only asks "did frames grow" passes
# on a payload that had already stopped - which is how the first version of this row
# passed its own control.
#
#   scripts/cang-pty-freeze-arm.sh --wedge-burst 61440 --stall-seconds 60 \
#     --payload-script scripts/pty-wedge-stall-payload.sh
stty rows 40 cols 120 2>/dev/null
printf '\033[?1049h\033[2J'
row=$(printf '%120s' '' | tr ' ' '#')
i=1
while [ "$i" -le 40 ]; do
  printf '\033[%d;1H%s\n' "$i" "$row"
  i=$((i + 1))
done
sleep 4
sleep 3600
