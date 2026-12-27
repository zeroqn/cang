#!/usr/bin/env bash
# Offline proof that the arm tool is not vacuous. No VM, no /dev/kvm needed for
# most checks: syntax, the plan, every refusal path, and the scorer against
# synthetic campaign directories (one field mutated at a time).
#
#   nix develop <repo> --command tools/guest-root-arms/selftest.sh
#
# Four phases, each printing PASS/FAIL lines and a final verdict:
#   1 syntax   bash -n, python3 -m py_compile, and the guest probe's own
#              --selfcheck on a synthetic /proc/mounts table
#   2 plan     --print-plan must name every arm, every scored row, every RESULT
#              key family and every refusal case
#   3 refusals every named refusal path, with fake inputs, must exit 3 with its
#              own token and never reach a launch
#   4 scoring  fixtures/make_campaign.py writes a good campaign and one-field
#              mutations of it; score.py must PASS the first and FAIL the row a
#              mutation broke (a scorer that cannot fail is not a check)
set -uo pipefail

tool_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
run="$tool_dir/run-arms.sh"
score="$tool_dir/score.py"
probe="$tool_dir/guest/rootprobe.py"
fixtures="$tool_dir/fixtures/make_campaign.py"
table="$tool_dir/refusals.tsv"

pass=0
fail=0
skip=0

ok() { pass=$((pass + 1)); printf 'PASS  %s\n' "$*"; }
no() { fail=$((fail + 1)); printf 'FAIL  %s\n' "$*"; }
skipped() { skip=$((skip + 1)); printf 'SKIP  %s\n' "$*"; }
check_contains() { # check_contains <file> <needle> <name>
  if grep -qF -- "$2" "$1"; then ok "$3"; else no "$3 (missing: $2)"; fi
}
expect_refuse() { # expect_refuse <kind> <needle> <name> <args...>
  local kind="$1" needle="$2" name="$3"
  shift 3
  local err rc
  err="$(mktemp -d)/err"
  "$run" "$@" >/dev/null 2>"$err"
  rc=$?
  if [ "$rc" -eq 3 ] && grep -qE "^REFUSE ${kind}:" "$err" &&
     grep -qF -- "$needle" "$err"; then
    ok "$name (REFUSE $kind: ... $needle)"
  else
    no "$name (rc=$rc, wanted REFUSE $kind: containing $needle: $(tr '\n' ' ' <"$err" | head -c 300))"
  fi
}

work="$(mktemp -d)"

# ---- fixtures -------------------------------------------------------------
mkdir -p "$work/bin"
cat > "$work/bin/cang" <<'FAKE'
#!/usr/bin/env bash
# A cang that only answers --help and images list: the arms themselves are never
# launched here.
if [ "${1:-}" = "--help" ]; then
  echo "Usage: cang [OPTIONS]"
  echo "  --mem <GiB>  Set microvm memory in GiB"
  if [ "$(cat "$CANG_FAKE_OPT_OUT" 2>/dev/null || echo opt-out)" = opt-out ]; then
    echo "  --no-block-root  Keep the guest root on the host-composed share"
  fi
  exit 0
fi
if [ "${1:-}" = "images" ] && [ "${2:-}" = "list" ]; then
  if [ "${FAKE_CANG_IMAGE_EXISTS:-0}" = 1 ]; then
    echo "REPOSITORY TAG DIGEST CACHE PATH"
    echo "localhost/cang latest feedface0000 uncached <none>"
    exit 0
  fi
  exit 1
fi
echo "fake cang: this selftest launches nothing"
exit 0
FAKE
printf 'opt-out' > "$work/optout"
export CANG_FAKE_OPT_OUT="$work/optout"
# The fake cang comes first: this selftest must not consult the host's real
# image store (the image is not imported here, which would be a refusal for the
# wrong reason).
export PATH="$work/bin:$PATH"
chmod +x "$work/bin/cang"
python3 - "$work/root.raw" <<'PY'
import sys
data = bytearray(200 * 1024)
data[0x10040:0x10048] = b"_BHRfS_M"
open(sys.argv[1], "wb").write(data)
PY
python3 - "$work/notbtrfs.raw" <<'PY'
import sys
open(sys.argv[1], "wb").write(b"\0" * (200 * 1024))
PY
python3 - "$work/empty.raw" <<'PY'
import sys
data = bytearray(200 * 1024)
data[0x10040:0x10048] = b"_BHRfS_M"
open(sys.argv[1], "wb").write(data)
PY
printf '[storage]\n' > "$work/storage.conf"
mkdir -p "$work/nonbtrfs"

# A btrfs directory for --out-dir (cang's task-rootfs backend needs one) and for
# the "non-btrfs-dir-is-btrfs" refusal.
btrfs_root=""
for candidate in "${SST_OUT_ROOT:-}" /home/dev/disp/rootblk-20261128T041752Z/arms /home/dev/disp; do
  [ -n "$candidate" ] || continue
  [ -d "$candidate" ] || mkdir -p "$candidate" 2>/dev/null || continue
  if [ "$(stat -f -c %T "$candidate" 2>/dev/null)" = btrfs ]; then btrfs_root="$candidate"; break; fi
done
if [ -n "$btrfs_root" ]; then
  campaign="$btrfs_root/selftest-$(date -u +%Y%m%dT%H%M%SZ)-$$"
else
  campaign="$work/campaign"
fi

# The non-btrfs directory only counts when it is really not btrfs.
nonbtrfs=""
for candidate in /dev/shm/cang-selftest-$$ "$work/nonbtrfs"; do
  mkdir -p "$candidate" 2>/dev/null || continue
  if [ "$(stat -f -c %T "$candidate" 2>/dev/null)" != btrfs ]; then nonbtrfs="$candidate"; break; fi
done

common=(--cang "$work/bin/cang" --image localhost/cang:latest
        --storage-conf "$work/storage.conf" --out-dir "$campaign" --mem 4
        --root-image "$work/root.raw" --root-image-label CANG_ROOT
        --root-image-id d6d24c30a115 --expect-root-entries 4580
        --rendezvous-path /cang-share --min-walk-ratio 2.0
        --empty-root-image "$work/empty.raw")

echo "== phase 1: syntax"
if bash -n "$run"; then ok "bash -n run-arms.sh"; else no "bash -n run-arms.sh"; fi
if bash -n "$0"; then ok "bash -n selftest.sh"; else no "bash -n selftest.sh"; fi
for file in "$score" "$probe" "$fixtures"; do
  if python3 -m py_compile "$file" 2>"$work/pyc.err"; then
    ok "py_compile $(basename "$file")"
  else
    no "py_compile $(basename "$file"): $(head -c 300 "$work/pyc.err")"
  fi
done
if out="$(python3 "$probe" --selfcheck 2>&1)"; then
  ok "guest probe parser selfcheck ($out)"
else
  no "guest probe parser selfcheck: $out"
fi
if [ "$(cut -f1 "$table" | grep -vc '^#')" -ge 4 ]; then
  ok "refusal lexicon has $(cut -f1 "$table" | grep -vc '^#') cases"
else
  no "refusal lexicon is empty or short"
fi

echo "== phase 2: the plan"
if "$run" --print-plan >"$work/plan.txt" 2>&1; then ok "--print-plan exits 0 without inputs"; else
  no "--print-plan exits 0 without inputs: $(tail -3 "$work/plan.txt")"
fi
for arm in boot compose session confined copyup compare refusals; do
  check_contains "$work/plan.txt" "PLAN arm=$arm" "plan names arm $arm"
done
for row in boot-vm-exit boot-root-is-overlay boot-lower-is-the-image \
  boot-lower-is-read-only boot-upper-is-a-capped-tmpfs boot-write-lands-in-shmem \
  boot-pivot-happened boot-df-reports-the-cap \
  compose-vm-exit compose-workspace compose-nix compose-home-cargo \
  compose-etc-guest-written compose-run-tmpfs compose-rendezvous-exposed \
  compose-no-bind-failure compose-root-walk \
  confined-no-off-flags confined-argv-asks-block-root confined-launch-succeeded \
  confined-image-ro-at-guest \
  copyup-vm-exit copyup-lower-write-refused copyup-costs-the-file \
  copyup-chmod-costs-a-copy copyup-cap-is-enospc copyup-df-reports-the-cap \
  copyup-lower-unchanged \
  compare-both-ran compare-shapes-differ compare-same-tree compare-walk-ratio \
  compare-no-per-task-image-copy compare-launch-cost \
  refusal-control-booted refusal-missing refusal-corrupt refusal-nonbtrfs \
  refusal-degenerate refusal-no-boot-leak \
  session-exec-stdout session-exec-exit-code session-root-is-overlay session-attach; do
  check_contains "$work/plan.txt" "PLAN row=$row" "plan names row $row"
done
plan_cases="$(grep '^PLAN refusal-cases:' "$work/plan.txt")"
for case in missing corrupt nonbtrfs degenerate; do
  case "$plan_cases" in
    *"$case"*) ok "plan names refusal case $case" ;;
    *) no "plan names refusal case $case ($plan_cases)" ;;
  esac
done
check_contains "$work/plan.txt" "PLAN block-root=default (the control shape passes --no-block-root)" \
  "plan names the launch surface"
check_contains "$work/plan.txt" "PLAN rows=guest RESULT keys:" "plan lists the RESULT key families"
check_contains "$work/plan.txt" "PLAN launch=vf-compare" "plan names the virtio-fs control launch"

echo "== phase 3: every refusal path"
expect_refuse "unknown-arm" "bogus" "an unknown arm is refused" --print-plan --arms boot,bogus
expect_refuse "relative-path" "--root-image=root.raw" "a relative artifact path is refused" \
  --dry-run --arms boot --root-image root.raw --cang "$work/bin/cang" \
  --image x --storage-conf "$work/storage.conf" --out-dir "$campaign" --mem 4
expect_refuse "missing-input" "--min-walk-ratio" "arm compare without --min-walk-ratio is refused" \
  --dry-run --arms compare --cang "$work/bin/cang" --image x \
  --storage-conf "$work/storage.conf" --out-dir "$campaign" --mem 4 \
  --root-image "$work/root.raw" --root-image-label L --expect-root-entries 4580
expect_refuse "missing-input" "--task" "arm session without --task is refused" \
  --dry-run --arms session --cang "$work/bin/cang" --image x \
  --storage-conf "$work/storage.conf" --out-dir "$campaign" --mem 4
expect_refuse "missing-input" "--rendezvous-path" "arm compose without --rendezvous-path is refused" \
  --dry-run --arms compose --cang "$work/bin/cang" --image x \
  --storage-conf "$work/storage.conf" --out-dir "$campaign" --mem 4 \
  --root-image "$work/root.raw" --root-image-label L --expect-root-entries 4580
expect_refuse "bad-mem" "four" "a non-numeric --mem is refused" --dry-run --arms boot \
  --cang "$work/bin/cang" --image x --storage-conf "$work/storage.conf" \
  --out-dir "$campaign" --mem four --root-image "$work/root.raw" --root-image-label L
expect_refuse "root-image-missing" "absent.raw" "a missing root image is refused" --dry-run \
  --arms boot "${common[@]}" --root-image "$work/absent.raw"
expect_refuse "root-image-not-btrfs" "notbtrfs.raw" \
  "a root image without the btrfs magic is refused" \
  --dry-run --arms boot "${common[@]}" --root-image "$work/notbtrfs.raw"
expect_refuse "cang-not-executable" "absent-cang" "a cang that is not executable is refused" \
  --dry-run --arms boot "${common[@]}" --cang "$work/absent-cang"
if [ -n "$btrfs_root" ]; then
  expect_refuse "non-btrfs-dir-is-btrfs" "$btrfs_root" \
    "a --non-btrfs-dir that is btrfs is refused" \
    --dry-run --arms refusals "${common[@]}" --non-btrfs-dir "$btrfs_root"
  expect_refuse "image-not-loaded" "localhost/cang:latest" \
    "an image that is not loaded is refused" --dry-run --arms boot "${common[@]}"
fi
expect_refuse "non-btrfs-dir-missing" "absent-dir" "a missing --non-btrfs-dir is refused" \
  --dry-run --arms refusals "${common[@]}" --non-btrfs-dir "$work/absent-dir"
if [ -n "$btrfs_root" ]; then
  printf 'none' > "$work/optout"
  expect_refuse "no-block-root-surface" "--no-block-root" \
    "a cang without the opt-out is refused" --dry-run --arms boot "${common[@]}"
else
  skipped "the surface and image refusals (need a btrfs --out-dir)"
fi
printf 'opt-out' > "$work/optout"
if [ -n "$nonbtrfs" ]; then
  expect_refuse "out-dir-not-btrfs" "needs btrfs" "an --out-dir that is not btrfs is refused" \
    --dry-run --arms boot "${common[@]}" --out-dir "$nonbtrfs/campaign-$$"
else
  skipped "out-dir-not-btrfs (no non-btrfs directory available)"
fi

echo "== phase 4: --dry-run touches nothing and writes the plan"
if [ -n "$btrfs_root" ]; then
  FAKE_CANG_IMAGE_EXISTS=1 "$run" --dry-run --arms boot "${common[@]}" \
    >"$work/dry.out" 2>&1
  rc=$?
  if [ "$rc" -eq 0 ] && grep -q 'dry run: preflight passed, nothing launched' "$work/dry.out"; then
    ok "--dry-run passes preflight and launches nothing"
  else
    no "--dry-run (rc=$rc): $(tail -3 "$work/dry.out")"
  fi
  check_contains "$campaign/plan.txt" "PLAN arm=boot" "the dry run wrote the plan into the campaign dir"
  check_contains "$campaign/plan.txt" "root-image $work/root.raw label=CANG_ROOT" \
    "the plan records the artifact it would have used"
  if [ -z "$(ls -A "$campaign/launches" 2>/dev/null)" ]; then
    ok "the dry run created no launch directory"
  else
    no "the dry run created launch directories: $(ls "$campaign/launches")"
  fi
else
  skipped "--dry-run positive path (needs a btrfs --out-dir)"
fi

echo "== phase 5: the scorer fails when it should"
score_variant() { # score_variant <variant> -> writes $work/score-<variant>.out, echoes rc
  local variant="$1"
  local dir="$work/campaigns/$variant"
  mkdir -p "$dir"
  python3 "$fixtures" --out "$dir" --variant "$variant" >/dev/null || return 99
  python3 "$score" --out-dir "$dir" --arms boot,compose,confined,copyup,compare,refusals,session \
    --mem 4 --expect-root-entries 4580 --min-walk-ratio 2.0 \
    --root-image-label CANG_ROOT --rendezvous-path /cang-share \
    --refusal-table "$table" --with-attach >"$work/score-$variant.out" 2>&1
  return $?
}
if score_variant good; then
  ok "the good campaign scores PASS"
else
  no "the good campaign did not PASS: $(tail -4 "$work/score-good.out")"
fi
# One-field mutations: each must FAIL, and must name the row it broke.
while read -r variant row; do
  [ -n "$variant" ] || continue
  if score_variant "$variant"; then
    no "variant $variant still PASSes (row $row did not fail)"
  elif grep -q "^FAIL   $row " "$work/score-$variant.out"; then
    ok "variant $variant fails exactly $row"
  else
    no "variant $variant failed but not on $row: $(grep '^FAIL' "$work/score-$variant.out" | head -3 | tr '\n' ' ')"
  fi
done <<'VARIANTS'
no-overlay boot-root-is-overlay
lower-writable boot-lower-is-read-only
upper-uncapped boot-upper-is-a-capped-tmpfs
write-on-disk boot-write-lands-in-shmem
bootstrap-visible boot-pivot-happened
entries-off compose-root-walk
no-rendezvous compose-rendezvous-exposed
bind-failed compose-no-bind-failure
shapes-same compare-shapes-differ
cap-eio copyup-cap-is-enospc
copyup-metadata-only copyup-costs-the-file
image-copied compare-no-per-task-image-copy
image-not-cached compare-no-per-task-image-copy
confined-off confined-no-off-flags
refusal-booted refusal-corrupt
refusal-no-match refusal-missing
preflight-refused refusal-missing
control-failed refusal-control-booted
session-exit-zero session-exec-exit-code
VARIANTS
# An empty campaign must not pass: no console, no PASS.
mkdir -p "$work/campaigns/empty"
if python3 "$score" --out-dir "$work/campaigns/empty" --arms boot --mem 4 \
    --refusal-table "$table" >"$work/score-empty.out" 2>&1; then
  no "an empty campaign scored PASS"
else
  ok "an empty campaign fails (nothing to score is not a pass)"
fi

echo "== phase 6: the harness runs end to end and refuses a launch that proves nothing"
# A fake cang that exits 0 and prints nothing: the launches happen, the files are
# written, and every row that needed guest evidence must FAIL. This is the one
# check that a campaign cannot pass by producing no evidence at all.
if [ -n "$btrfs_root" ] && [ -n "$nonbtrfs" ]; then
  harness_campaign="$btrfs_root/selftest-harness-$(date -u +%Y%m%dT%H%M%SZ)-$$"
  FAKE_CANG_IMAGE_EXISTS=1 "$run" --arms boot,refusals \
    --cang "$work/bin/cang" --image localhost/cang:latest \
    --storage-conf "$work/storage.conf" --out-dir "$harness_campaign" --mem 4 \
    --root-image "$work/root.raw" --root-image-label CANG_ROOT \
    --non-btrfs-dir "$nonbtrfs" --empty-root-image "$work/empty.raw" \
    >"$work/harness.out" 2>&1
  rc=$?
  if [ "$rc" -ne 0 ] && grep -q '^VERDICT: FAIL' "$work/harness.out"; then
    ok "a campaign with no guest evidence fails"
  else
    no "a campaign with no guest evidence passed (rc=$rc)"
  fi
  for label in blk-boot ref-missing ref-corrupt ref-nonbtrfs ref-degenerate; do
    missing=""
    for name in console.log rc argv stats; do
      [ -f "$harness_campaign/launches/$label/$name" ] || missing="$missing $name"
    done
    if [ -z "$missing" ]; then
      ok "launch $label recorded console, rc, argv and stats"
    else
      no "launch $label is missing:$missing"
    fi
  done
  check_contains "$harness_campaign/launches/blk-boot/stats" "local_preflight=passed" \
    "the harness records that its own preflight passed"
  check_contains "$harness_campaign/launches/blk-boot/stats" "mode=boot" \
    "the harness records each launch's probe mode"
  if grep -q -- '--no-block-root' "$harness_campaign/launches/blk-boot/argv"; then
    no "the block-root launch opted out of the block root"
  else
    ok "the block-root launch took the default (its argv carries no opt-out)"
  fi
  check_contains "$work/harness.out" "FAIL   boot-vm-exit" \
    "a launch with no RESULT lines fails its first row"
  check_contains "$work/harness.out" "FAIL   refusal-corrupt" \
    "a refusal arm whose launch exited 0 fails"
  if grep -q '^RESULT ' "$harness_campaign/launches/blk-boot/console.log" 2>/dev/null; then
    no "the fake launch produced RESULT lines (the probe ran?)"
  else
    ok "the fake launch produced no RESULT lines, and the rows caught it"
  fi
  [ "${KEEP:-0}" = 1 ] || rm -rf "$harness_campaign"
else
  skipped "the end-to-end harness check (needs btrfs and a non-btrfs directory)"
fi

echo
if [ -n "$btrfs_root" ] && [ "${KEEP:-0}" != 1 ]; then
  rm -rf "$campaign"
fi
[ "${KEEP:-0}" = 1 ] || rm -rf "$work"
# The non-btrfs fixture is the only directory this script makes outside $work.
case "$nonbtrfs" in
  /dev/shm/cang-selftest-*) [ "${KEEP:-0}" = 1 ] || rm -rf "$nonbtrfs" ;;
esac
printf 'SELFTEST %s (pass=%d fail=%d skip=%d)\n' \
  "$([ "$fail" -eq 0 ] && echo PASS || echo FAIL)" "$pass" "$fail" "$skip"
[ "$fail" -eq 0 ]
