#!/usr/bin/env bash
# The acceptance arms for a guest root served as a read-only btrfs image on
# virtio-blk, composed by libkrun's init as overlayfs over a --mem-capped tmpfs
# (docs/wayfinder/guest-root-on-blk/tickets/07-acceptance-arms.md).
#
#   run-arms.sh --cang <abs> --image <ref> --storage-conf <abs> --out-dir <abs> \
#               --root-image <abs> --root-image-label <label> --mem <GiB> \
#               --arms boot,compose,confined,copyup,compare,refusals,session
#
# Every input is required and absolute: this tool has no default artifact, and a
# missing one is a named REFUSE line on stderr with exit 3, never a fallback (a
# fallback here means a campaign that silently measures the wrong shape).
#
# Two modes touch nothing:
#   --print-plan   print every arm, launch, argv shape, RESULT key, scored row and
#                  refusal name, then exit. No filesystem access, no /dev/kvm, no
#                  podman: this is what the offline self-test asserts against.
#   --dry-run      full preflight (every refusal armed) plus the plan written to
#                  <out-dir>/plan.txt, then exit without launching anything.
#
# Each arm gets its own state root, config dir and launch dir under
# <out-dir>/arms/<arm>/ and <out-dir>/launches/<label>/, so the per-workspace
# "one task at a time" gate never blocks an arm and each arm can be reclaimed on
# its own (`podman unshare rm -rf <out-dir>/arms/<arm>`, see the README).
set -uo pipefail

tool_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
refusal_table="$tool_dir/refusals.tsv"
probe_src="$tool_dir/guest/rootprobe.py"
score_src="$tool_dir/score.py"

ARMS_KNOWN="boot compose session confined copyup compare refusals"
arms=""
plan=0
dry_run=0
unconfined=0
with_attach=0

cang_bin=""
guest_init=""
image_ref=""
storage_conf=""
out_dir=""
root_image=""
root_image_label=""
root_image_id=""
expect_root_entries=""
rendezvous_path=""
min_walk_ratio=""
mem_gib=""
max_launch_overhead_pct=""
timeout_s=900
non_btrfs_dir=""
empty_root_image=""
task=""

refuse() { # refuse <token> <message...>
  printf 'REFUSE %s: %s\n' "$1" "${*:2}" >&2
  exit 3
}
say() { printf '== %s\n' "$*"; }

usage() {
  cat <<'USAGE'
Usage: run-arms.sh [OPTIONS]

Launches the acceptance arms for a read-only block root and scores them. Prints
one PASS/FAIL/RECORD/NOTRUN row per claim and a final VERDICT.

Required (absolute paths; there is no default for any artifact):
  --cang PATH               cang under test (a binary, or a package prefix)
  --image REF               OCI image reference already in containers storage
  --storage-conf PATH       CONTAINERS_STORAGE_CONF file holding that image
  --out-dir PATH            campaign directory; must be on btrfs
  --mem GiB                 guest memory; the upper's cap is 25% of it
  --root-image PATH         the read-only btrfs farm image (notes/06)

Required by the arms that use them (a named REFUSE when absent):
  --root-image-label L      btrfs label inside --root-image        (boot, confined, ...)
  --root-image-id KEY       content key, printed in the plan       (any)
  --expect-root-entries N   the image's own entry count            (compose, compare)
  --min-walk-ratio X        the ratio compare must reach           (compare)
  --rendezvous-path PATH    the in-guest path of the re-exposed share (compose)
  --non-btrfs-dir PATH      a directory whose filesystem is not btrfs (refusals)
  --empty-root-image PATH   a valid btrfs image with no tree        (refusals)
  --task SELECTOR           a live block-root task                  (session)

Options:
  --arms LIST               comma-separated: boot,compose,session,confined,
                            copyup,compare,refusals, or "all"
  --guest-init PATH         override cang-guest-init for every arm
  --unconfined              add --seccomp=off --landlock=off (comparison only)
  --with-attach             also score `cang attach` in the session arm
  --max-launch-overhead-pct X  gate compare-launch-cost instead of recording it
  --timeout SECS            per-launch timeout (default 900)
  --print-plan              print the plan and exit; touches nothing
  --dry-run                 full preflight plus <out-dir>/plan.txt, no launch
  -h, --help                this text

The guest probe is delivered inline (base64 over stdin), never as a file: a
block root has no host graft to put one in, and a probe that could not run is
exactly what the first arm has to notice.
USAGE
}

need() { [ -n "${1:-}" ] || refuse missing-value "${2} needs a value"; }

while [ $# -gt 0 ]; do
  case "$1" in
    --cang) need "${2:-}" --cang; cang_bin="$2"; shift 2 ;;
    --guest-init) need "${2:-}" --guest-init; guest_init="$2"; shift 2 ;;
    --image) need "${2:-}" --image; image_ref="$2"; shift 2 ;;
    --storage-conf) need "${2:-}" --storage-conf; storage_conf="$2"; shift 2 ;;
    --out-dir) need "${2:-}" --out-dir; out_dir="$2"; shift 2 ;;
    --root-image) need "${2:-}" --root-image; root_image="$2"; shift 2 ;;
    --root-image-label) need "${2:-}" --root-image-label; root_image_label="$2"; shift 2 ;;
    --root-image-id) need "${2:-}" --root-image-id; root_image_id="$2"; shift 2 ;;
    --expect-root-entries) need "${2:-}" --expect-root-entries; expect_root_entries="$2"; shift 2 ;;
    --rendezvous-path) need "${2:-}" --rendezvous-path; rendezvous_path="$2"; shift 2 ;;
    --min-walk-ratio) need "${2:-}" --min-walk-ratio; min_walk_ratio="$2"; shift 2 ;;
    --mem) need "${2:-}" --mem; mem_gib="$2"; shift 2 ;;
    --max-launch-overhead-pct) need "${2:-}" --max-launch-overhead-pct; max_launch_overhead_pct="$2"; shift 2 ;;
    --timeout) need "${2:-}" --timeout; timeout_s="$2"; shift 2 ;;
    --non-btrfs-dir) need "${2:-}" --non-btrfs-dir; non_btrfs_dir="$2"; shift 2 ;;
    --empty-root-image) need "${2:-}" --empty-root-image; empty_root_image="$2"; shift 2 ;;
    --task) need "${2:-}" --task; task="$2"; shift 2 ;;
    --arms) need "${2:-}" --arms; arms="$2"; shift 2 ;;
    --unconfined) unconfined=1; shift ;;
    --with-attach) with_attach=1; shift ;;
    --print-plan) plan=1; shift ;;
    --dry-run) dry_run=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) refuse unknown-argument "$1 (see --help)" ;;
  esac
done

# ---- the plan, as one data structure --------------------------------------
# arm | launches | guest mode per launch | confinement | required inputs
arm_launches() { # arm_launches <arm> -> labels separated by spaces
  case "$1" in
    boot) echo "blk-boot" ;;
    compose) echo "blk-compose" ;;
    confined) echo "blk-confined" ;;
    copyup) echo "blk-copyup" ;;
    compare) echo "blk-compare vf-compare" ;;
    refusals) echo "ref-prep ref-missing ref-corrupt ref-nonbtrfs ref-degenerate" ;;
    session) echo "" ;;
    *) echo "" ;;
  esac
}
arm_mode() { # arm_mode <arm> -> the probe mode its launches run
  case "$1" in
    boot|confined) echo boot ;;
    compose) echo compose ;;
    copyup) echo copyup ;;
    compare) echo compare ;;
    *) echo "" ;;
  esac
}
arm_inputs() { # arm_inputs <arm> -> the inputs that arm needs
  case "$1" in
    boot) echo "--cang --image --storage-conf --out-dir --mem --root-image --root-image-label" ;;
    compose) echo "--cang --image --storage-conf --out-dir --mem --root-image --root-image-label --expect-root-entries --rendezvous-path" ;;
    confined) echo "--cang --image --storage-conf --out-dir --mem --root-image --root-image-label" ;;
    copyup) echo "--cang --image --storage-conf --out-dir --mem --root-image --root-image-label" ;;
    compare) echo "--cang --image --storage-conf --out-dir --mem --root-image --root-image-label --expect-root-entries --min-walk-ratio" ;;
    refusals) echo "--cang --image --storage-conf --out-dir --mem --root-image --root-image-label --non-btrfs-dir --empty-root-image" ;;
    session) echo "--cang --image --storage-conf --out-dir --mem --task" ;;
    *) echo "" ;;
  esac
}
arm_rows() { # arm_rows <arm> -> the scored rows that arm owns
  case "$1" in
    boot) printf '%s\n' boot-vm-exit boot-root-is-overlay boot-lower-is-the-image \
      boot-lower-is-read-only boot-upper-is-a-capped-tmpfs boot-write-lands-in-shmem \
      boot-pivot-happened boot-df-reports-the-cap ;;
    compose) printf '%s\n' compose-vm-exit compose-workspace compose-nix compose-home-cargo \
      compose-etc-guest-written compose-run-tmpfs compose-rendezvous-exposed \
      compose-no-bind-failure compose-root-walk ;;
    confined) printf '%s\n' confined-no-off-flags confined-argv-asks-block-root \
      confined-launch-succeeded confined-image-ro-at-guest ;;
    copyup) printf '%s\n' copyup-vm-exit copyup-lower-write-refused copyup-costs-the-file \
      copyup-chmod-costs-a-copy copyup-cap-is-enospc copyup-df-reports-the-cap \
      copyup-lower-unchanged ;;
    compare) printf '%s\n' compare-both-ran compare-shapes-differ compare-same-tree \
      compare-walk-ratio compare-no-per-task-image-copy compare-launch-cost ;;
    refusals) printf '%s\n' refusal-control-booted refusal-missing refusal-corrupt \
      refusal-nonbtrfs refusal-degenerate refusal-no-boot-leak ;;
    session) printf '%s\n' session-exec-stdout session-exec-exit-code \
      session-root-is-overlay session-attach ;;
    *) : ;;
  esac
}

selected_arms() {
  if [ -z "$arms" ] || [ "$arms" = all ]; then
    echo "$ARMS_KNOWN"
  else
    echo "$arms" | tr ',' ' '
  fi
}

print_plan() {
  local arm label mode
  echo "PLAN tool=guest-root-arms"
  echo "PLAN refusal-table=$refusal_table"
  echo "PLAN probe=$probe_src"
  echo "PLAN scorer=$score_src"
  # The block root is cang's default: the block shape adds no flag, and the
  # virtio-fs control is produced by the opt-out.
  echo 'PLAN block-root=default (the control shape passes --no-block-root)'
  for arm in $(selected_arms); do
    printf 'PLAN arm=%s\n' "$arm"
    printf 'PLAN arm=%s inputs=%s\n' "$arm" "$(arm_inputs "$arm")"
    mode="$(arm_mode "$arm")"
    printf 'PLAN arm=%s mode=%s\n' "$arm" "${mode:-none}"
    for label in $(arm_launches "$arm"); do
      printf 'PLAN arm=%s launch=%s\n' "$arm" "$label"
      printf 'PLAN launch=%s argv=cang --mem GiB %s --root --no-workspace-relay %s -- sh -c <inline-probe %s>\n' \
        "$label" \
        "$([ "$unconfined" -eq 1 ] && echo '--seccomp=off --landlock=off' || echo '<shipped seccomp+landlock defaults>')" \
        "$(case "$label" in vf-*) echo '--no-block-root' ;; ref-prep) echo '<the default block root>' ;; ref-*) echo '<the default block root, over the damaged cache this case plants>' ;; *) echo '<the default block root: no flag>' ;; esac)" \
        "$(case "$label" in vf-*) echo compare ;; ref-*) echo none ;; *) arm_mode "$arm" ;; esac)"
      printf 'PLAN launch=%s records=console.log,rc,argv,stats(mode,shape,confined_flags,launch_ms,image identity,state-*.raw)\n' "$label"
    done
    while read -r row; do [ -n "$row" ] && printf 'PLAN row=%s\n' "$row"; done <<<"$(arm_rows "$arm")"
  done
  echo "PLAN rows=guest RESULT keys: probe_start probe_pid probe_done probe_error"
  echo "PLAN rows=guest RESULT keys: root_mount root_fstype root_total_bytes root_lowerdir root_upperdir root_workdir"
  echo "PLAN rows=guest RESULT keys: lower_mount lower_fstype lower_dev lower_ro_sysfs lower_getro lower_label lower_remount_rw_rc lower_remount_rw_errno lower_dd_rc lower_stdev_match"
  echo "PLAN rows=guest RESULT keys: upper_mount upper_fstype upper_size_mib upper_holds_work write_ok write_readback_ok write_file_stdev write_file_on_block_device write_ms shmem_kb_before shmem_kb_after shmem_delta_kb"
  echo "PLAN rows=guest RESULT keys: cmdline_has_init_krun bootstrap_init_visible bootstrap_config_visible cang_config_visible mem_total_kb block_device_count"
  echo "PLAN rows=guest RESULT keys: ws_mount nix_mount run_mount tmp_mount ws_fstype nix_fstype run_fstype tmp_fstype ws_rw nix_entries cargo_mount cargo_present etc_is_dir etc_is_symlink etc_files_present etc_write_ok etc_write_absent_from_lower share_mounts"
  echo "PLAN rows=guest RESULT keys: status_file_count status_parsed status_failed status_<name> bind_failures walk_ms walk_entries walk_links walk_dir_count walk_dirs"
  echo "PLAN rows=guest RESULT keys: lower_df_before lower_df_after lower_df_unchanged lower_big_path lower_big_bytes copyup_ms copyup_bytes copyup_size_matches copyup_shmem_delta_kb chmod_ms lower_write_errno cap_write_bytes cap_errno cap_oom_kill_delta cap_root_total_bytes cap_root_used_pct cap_recover cap_fill_completed"
  echo "PLAN host-records: image-before image-after launches/<label>/stats"
  echo "PLAN refusal-cases: $(cut -f1 "$refusal_table" 2>/dev/null | grep -v '^#' | tr '\n' ' ')"
  echo "PLAN verdict=PASS requires every selected arm's launches present and no FAIL row"
}

# The arm list is validated before anything else, the plan included: a plan for
# an arm that does not exist is a plan for nothing.
arms_list="$(selected_arms)"
[ -n "${arms_list// /}" ] || refuse no-arms "select at least one arm with --arms"
for arm in $arms_list; do
  case " $ARMS_KNOWN " in
    *" $arm "*) ;;
    *) refuse unknown-arm "$arm (known: $ARMS_KNOWN)" ;;
  esac
done

if [ "$plan" -eq 1 ]; then
  print_plan
  exit 0
fi

# ---- preflight: every one of these is a named refusal ---------------------

# Absolute paths only: a relative artifact would resolve differently for the
# launch (which chdirs into its own launch dir) than for the check.
absolute() { # absolute <option> <value>
  [ -n "$2" ] || return 0
  case "$2" in
    /*) ;;
    *) refuse relative-path "$1=$2 (give an absolute path)" ;;
  esac
}
absolute --cang "$cang_bin"
absolute --out-dir "$out_dir"
absolute --root-image "$root_image"
absolute --storage-conf "$storage_conf"
absolute --non-btrfs-dir "$non_btrfs_dir"
absolute --empty-root-image "$empty_root_image"
absolute --guest-init "$guest_init"
if [ -n "$rendezvous_path" ]; then
  case "$rendezvous_path" in
    /*) ;;
    *) refuse relative-path "--rendezvous-path=$rendezvous_path (it is an in-guest absolute path)" ;;
  esac
fi

# Inputs the selected arms need, checked per arm so the message names the arm.
declare -A have=(
  [--cang]="$cang_bin" [--image]="$image_ref" [--storage-conf]="$storage_conf"
  [--out-dir]="$out_dir" [--mem]="$mem_gib" [--root-image]="$root_image"
  [--root-image-label]="$root_image_label" [--expect-root-entries]="$expect_root_entries"
  [--rendezvous-path]="$rendezvous_path" [--min-walk-ratio]="$min_walk_ratio"
  [--non-btrfs-dir]="$non_btrfs_dir" [--empty-root-image]="$empty_root_image"
  [--task]="$task"
)
for arm in $arms_list; do
  for option in $(arm_inputs "$arm"); do
    [ -n "${have[$option]}" ] || refuse missing-input "$option (arm $arm needs it)"
  done
done

case "$mem_gib" in
  ''|*[!0-9]*) refuse bad-mem "--mem=$mem_gib (a positive integer of GiB)" ;;
esac
[ "$mem_gib" -gt 0 ] || refuse bad-mem "--mem=$mem_gib"
if [ -n "$expect_root_entries" ]; then
  case "$expect_root_entries" in
    *[!0-9]*) refuse bad-expect-root-entries "--expect-root-entries=$expect_root_entries" ;;
  esac
fi
if [ -n "$min_walk_ratio" ]; then
  case "$min_walk_ratio" in
    *[!0-9.]*) refuse bad-min-walk-ratio "--min-walk-ratio=$min_walk_ratio" ;;
  esac
fi

# ---- artifacts ------------------------------------------------------------
if [ -d "$cang_bin" ]; then
  cang_bin="$cang_bin/bin/cang"
fi
[ -x "$cang_bin" ] || refuse cang-not-executable "$cang_bin"
if [ -n "$guest_init" ] && [ ! -x "$guest_init" ]; then
  refuse guest-init-not-executable "$guest_init"
fi
[ -f "$storage_conf" ] || refuse storage-conf-missing "$storage_conf"
[ -f "$probe_src" ] || refuse probe-missing "$probe_src"
[ -f "$score_src" ] || refuse scorer-missing "$score_src"
[ -f "$refusal_table" ] || refuse refusal-table-missing "$refusal_table"
[ -f "$root_image" ] || refuse root-image-missing "$root_image"

# A file whose superblock is not btrfs is refused here, at plan time: the guest
# checks can only say what they saw, and "the image was a copy of something else"
# must not reach a boot.
btrfs_magic() { # btrfs_magic <image> -> rc 0 when the superblock magic is present
  python3 - "$1" <<'PY'
import sys
try:
    with open(sys.argv[1], "rb") as handle:
        handle.seek(0x10040)
        sys.exit(0 if handle.read(8) == b"_BHRfS_M" else 1)
except OSError:
    sys.exit(1)
PY
}
command -v python3 >/dev/null 2>&1 || refuse no-python3 "python3 is not on PATH (nix develop provides it)"
btrfs_magic "$root_image" || refuse root-image-not-btrfs "$root_image (no btrfs superblock magic at 0x10040)"
if [ -n "$empty_root_image" ]; then
  [ -f "$empty_root_image" ] || refuse empty-root-image-missing "$empty_root_image"
  btrfs_magic "$empty_root_image" || refuse empty-root-image-not-btrfs "$empty_root_image"
  [ "$empty_root_image" != "$root_image" ] ||
    refuse empty-root-image-is-the-root-image "$empty_root_image"
fi
if [ -n "$non_btrfs_dir" ]; then
  [ -d "$non_btrfs_dir" ] || refuse non-btrfs-dir-missing "$non_btrfs_dir"
  fs_type="$(stat -f -c %T "$non_btrfs_dir" 2>/dev/null || echo unknown)"
  [ "$fs_type" != btrfs ] ||
    refuse non-btrfs-dir-is-btrfs "$non_btrfs_dir is btrfs; this case needs a non-btrfs filesystem"
fi

out_parent="$(dirname "$out_dir")"
[ -d "$out_parent" ] || refuse out-dir-parent-missing "$out_parent"
mkdir -p "$out_dir" || refuse out-dir-unwritable "$out_dir"
out_fs="$(stat -f -c %T "$out_dir" 2>/dev/null || echo unknown)"
case "$out_fs" in
  btrfs) ;;
  *) refuse out-dir-not-btrfs "$out_dir is on $out_fs; cang's task-rootfs backend is btrfs-snapshot and needs btrfs" ;;
esac
[ -d "$out_dir/arms" ] || mkdir -p "$out_dir/arms"
[ -d "$out_dir/launches" ] || mkdir -p "$out_dir/launches"

# The block root is the default, so the only thing the binary has to advertise is
# the opt-out: without it the control shape would silently boot the block root it
# is meant to contrast with.
"$cang_bin" --help 2>/dev/null | grep -q -- '--no-block-root' ||
  refuse no-block-root-surface "$cang_bin --help does not advertise --no-block-root"

[ -e /dev/kvm ] || refuse no-kvm "/dev/kvm is not accessible"
command -v podman >/dev/null 2>&1 || refuse no-podman "podman is not on PATH (nix develop provides it)"
command -v script >/dev/null 2>&1 || refuse no-script "script(1) is not on PATH (util-linux)"
command -v timeout >/dev/null 2>&1 || refuse no-timeout "timeout(1) is not on PATH"
CONTAINERS_STORAGE_CONF="$storage_conf" podman image exists "$image_ref" >/dev/null 2>&1 ||
  refuse image-not-loaded "$image_ref is not in containers storage ($storage_conf)"

# ---- the plan file, and the dry-run ---------------------------------------
{
  echo "campaign $out_dir"
  echo "created $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "cang $cang_bin"
  echo "image $image_ref"
  echo "root-image $root_image label=$root_image_label id=${root_image_id:-none}"
  echo "mem ${mem_gib}GiB upper-cap $(( mem_gib * 1024 / 4 ))MiB"
  echo "block-root default (opt out with --no-block-root)"
  echo "confinement $([ "$unconfined" -eq 1 ] && echo 'seccomp=off landlock=off' || echo default)"
  print_plan
} >"$out_dir/plan.txt"

stat -c '%i|%s|%Y' "$root_image" >"$out_dir/image-before"

if [ "$dry_run" -eq 1 ]; then
  say "dry run: preflight passed, nothing launched"
  say "plan: $out_dir/plan.txt"
  exit 0
fi

# ---- launching ------------------------------------------------------------
probe_b64="$(base64 -w0 "$probe_src")"
# The probe arrives over stdin: a block root has no host graft to put a file in,
# and `sh` + `base64` + `python3` are all the image's own. Writing nothing to the
# guest's disk keeps a copy-up out of every arm's numbers.
probe_cmd() { # probe_cmd <mode>
  printf 'echo %s | base64 -d | python3 - --mode %s' "$probe_b64" "$1"
}

arm_env() { # arm_env <arm> -> the per-attempt environment (never shared)
  local arm="$1"
  local root="$out_dir/arms/$arm"
  mkdir -p "$root/config/cang" "$root/state" "$root/launch"
  cat > "$root/config/cang/cang.toml" <<EOF
[state]
location = "$root/state"

[task-rootfs]
backend = "btrfs-snapshot"
EOF
  printf '%s' "$root"
}

launch() { # launch <label> <shape:blk|vf> <mode|none> <reference-image-path> <comment>
  local label="$1" shape="$2" mode="$3" image_path="$4" comment="$5"
  local dir="$out_dir/launches/$label"
  local root="$launch_root"
  local -a args=(--mem "$mem_gib" --root --no-workspace-relay)
  local confined_flags
  mkdir -p "$dir"
  if [ "$unconfined" -eq 1 ]; then
    args+=(--seccomp=off --landlock=off)
    confined_flags="off"
  else
    confined_flags="none"
  fi
  [ -n "$guest_init" ] && args+=(--guest-init "$guest_init")
  # The block shape adds no flag: building and attaching the farm image is what a
  # launch does unless it opts out. The control shape is the opt-out, and it is
  # the only way to boot the share now - a control that forgot it would boot the
  # block root it is meant to contrast with.
  [ "$shape" = blk ] || args+=(--no-block-root)
  if [ "$mode" != none ]; then
    args+=(-- sh -c "$(probe_cmd "$mode")")
  else
    # A launch with no probe still needs a command: without one cang starts an
    # interactive shell and the launch sits there until the arm's timeout.
    args+=(-- true)
  fi
  {
    printf 'label=%s\n' "$label"
    printf 'shape=%s\n' "$shape"
    printf 'mode=%s\n' "$mode"
    printf 'confined_flags=%s\n' "$confined_flags"
    printf 'block_root=%s\n' "$([ "$shape" = blk ] && echo default || echo opt-out)"
    printf 'root_image_reference=%s\n' "$image_path"
    printf 'comment=%s\n' "$comment"
    printf 'argv_has_no_block_root=%s\n' "$([ "$shape" = blk ] && echo 0 || echo 1)"
    printf 'local_preflight=passed\n'
  } > "$dir/stats0"

  local -a quoted=()
  local token
  for token in "${args[@]}"; do quoted+=("$(printf '%q' "$token")"); done
  printf '%s\n' "${args[@]}" > "$dir/argv"

  say "launch $label ($shape, mode=$mode, confined=$confined_flags)"
  local start end rc
  start="$(date +%s%N)"
  # drop_state_env exists for the non-btrfs state fixture: an XDG_STATE_HOME on
  # the campaign dir (btrfs) would override the config the fixture writes, so
  # the launch would never reach the filesystem under test.
  local -a state_env=(XDG_STATE_HOME="$root/state")
  [ "${drop_state_env:-0}" = 1 ] && state_env=()
  ( cd "$dir" && env XDG_CONFIG_HOME="$root/config" "${state_env[@]}" \
      XDG_CACHE_HOME="$root/cache" TMPDIR="$root/tmp" \
      CONTAINERS_STORAGE_CONF="$storage_conf" CANG_IMAGE="$image_ref" \
      timeout "$timeout_s" script -q -e -c "$cang_bin ${quoted[*]}" /dev/null ) \
    >"$dir/console.log" 2>&1
  rc=$?
  end="$(date +%s%N)"
  echo "$rc" > "$dir/rc"
  {
    cat "$dir/stats0"
    printf 'launch_ms=%s\n' "$(( (end - start) / 1000000 ))"
    printf 'state_raw_count=%s\n' "$(find "$root/state" -name '*.raw' -type f 2>/dev/null | wc -l)"
    # The containers-store disk is a *.raw under the state dir and is not an image
    # copy, and neither is cang's own image cache (the guest root image it builds
    # under btrfs-snapshots/root-images): the copy check counts what is left, which
    # is a per-task copy if a launch made one.
    printf 'other_state_raw_count=%s\n' "$(find "$root/state" -name '*.raw' -type f 2>/dev/null | grep -v -e 'cang-containers.raw$' -e '/btrfs-snapshots/root-images/' | wc -l)"
    printf 'state_raw_paths=%s\n' "$(find "$root/state" -name '*.raw' -type f 2>/dev/null | tr '\n' ' ')"
    # The image cang built for this launch: under the launch's own state root, in
    # the shared cache, one file per image digest.
    printf 'cached_root_image=%s\n' "$(find "$root/state" -path '*/btrfs-snapshots/root-images/*.raw' -type f 2>/dev/null | head -1)"
    printf 'cached_root_image_count=%s\n' "$(find "$root/state" -path '*/btrfs-snapshots/root-images/*.raw' -type f 2>/dev/null | wc -l)"
  } > "$dir/stats"
  rm -f "$dir/stats0"
  say "launch $label exit=$rc (console $dir/console.log)"
  return 0
}

run_arm() { # run_arm <arm>
  local arm="$1"
  launch_root="$(arm_env "$arm")"
  mkdir -p "$launch_root/tmp" "$launch_root/cache"
  case "$arm" in
    boot) launch blk-boot blk boot "$root_image" "boot identity" ;;
    compose) launch blk-compose blk compose "$root_image" "composition contract" ;;
    confined) launch blk-confined blk boot "$root_image" "shipped confinement" ;;
    copyup) launch blk-copyup blk copyup "$root_image" "copy-up and the cap" ;;
    compare)
      launch blk-compare blk compare "$root_image" "overlay root, the same walk as the control"
      launch vf-compare vf compare "" "today's virtio-fs root, the control"
      ;;
    refusals)
      local refs="$launch_root/cases"
      mkdir -p "$refs"
      # After the decision there is no flag that hands cang a caller's image: a
      # launch builds and attaches the farm itself. The three image-shaped cases
      # therefore damage *cang's own cached image*, under this arm's state root -
      # the only input the launch still reads.
      launch ref-prep blk none "" "populate this arm's root-image cache"
      local cache_root="$launch_root/state/cang/microvm/images/btrfs-snapshots/root-images"
      local cached expected_identity
      cached="$(ls "$cache_root"/*.raw 2>/dev/null | grep -v '\.raw\.lock$' | head -1)"
      # A cang under test that builds no image (the selftest's fake one does not)
      # leaves nothing to damage. The cases still launch, so their rows fail on the
      # evidence instead of the arm dying here - and a real campaign cannot get
      # this far without the image, because ref-prep built it.
      plant=1
      if [ -z "$cached" ]; then
        plant=0
        say "refusals: no cached root image under $cache_root; the image-shaped cases cannot be planted and their rows will fail"
      else
        expected_identity="$(basename "$cached" .raw)"
        echo "cached $cached identity $expected_identity"
      fi
      # 1. the image cannot be built: its cache directory is unwritable and the
      #    image is gone. The lock file is planted writable first, because a lock
      #    cannot be created in a read-only directory and the refusal under test is
      #    the build's, not the lock's.
      if [ "$plant" -eq 1 ]; then
        cp --reflink=auto "$cached" "$refs/keep.raw" ||
          refuse refusal-fixture-failed "cp $cached $refs/keep.raw"
        rm -f "$cached"
        : > "$cache_root/$expected_identity.raw.lock"
        chmod 500 "$cache_root" ||
          refuse refusal-fixture-failed "chmod 500 $cache_root"
      fi
      launch ref-missing blk boot "" "refusal: the root image cannot be built"
      if [ "$plant" -eq 1 ]; then
        chmod 700 "$cache_root" ||
          refuse refusal-fixture-failed "chmod 700 $cache_root"
        mv -f "$refs/keep.raw" "$cached" ||
          refuse refusal-fixture-failed "mv $refs/keep.raw $cached"
      fi
      # 2. the image is there but its own superblock is not: blank it while
      #    leaving the magic, so the tool's own preflight cannot be the thing that
      #    refused (that is what local_preflight=passed asserts) and the launch's
      #    own reuse check still sees a complete-looking image.
      if [ "$plant" -eq 1 ]; then
      python3 - "$cached" <<'PY' || refuse refusal-fixture-failed "corrupting the cached image's superblock"
import sys
with open(sys.argv[1], "r+b") as handle:
    handle.seek(0x10040)
    magic = handle.read(8)
    if magic != b"_BHRfS_M":
        sys.exit(1)
    handle.seek(0x10000)
    handle.write(b"\0" * 64 + magic + b"\0" * (4096 - 72))
PY
      btrfs_magic "$cached" ||
        refuse refusal-fixture-failed "the corrupt fixture lost its magic (it must pass preflight)"
      fi
      launch ref-corrupt blk boot "" "refusal: corrupt cached image"
      # 3. a state root on a filesystem that cannot carry the backend
      local nb_root="$refs/config-nonbtrfs"
      mkdir -p "$nb_root/cang" "$nb_root/tmp" "$nb_root/cache" "$non_btrfs_dir/cang-arm-state"
      cat > "$nb_root/cang/cang.toml" <<EOF
[state]
location = "$non_btrfs_dir/cang-arm-state"

[task-rootfs]
backend = "btrfs-snapshot"
EOF
      launch_root="$nb_root"
      drop_state_env=1
      launch ref-nonbtrfs blk boot "" "refusal: state root is not btrfs"
      drop_state_env=0
      launch_root="$(arm_env "$arm")"
      # 4. an image with no tree in it: the half-migrated farm. A valid btrfs
      #    image replaces the cached one, so the launch's own validation passes and
      #    the refusal has to come from the guest's init - which is what the case
      #    is for.
      if [ "$plant" -eq 1 ]; then
        cp --reflink=auto "$empty_root_image" "$cached" ||
          refuse refusal-fixture-failed "cp $empty_root_image $cached"
      fi
      launch ref-degenerate blk boot "" "refusal: degenerate image"
      ;;
    session)
      local root="$launch_root"
      local nonce="cang-session-$(date -u +%s)-$$"
      printf '%s' "$nonce" > "$out_dir/session-nonce"
      local -a exec_env=(env XDG_CONFIG_HOME="$root/config" XDG_STATE_HOME="$root/state"
                         CONTAINERS_STORAGE_CONF="$storage_conf" CANG_IMAGE="$image_ref")
      say "session: cang exec $task"
      "${exec_env[@]}" "$cang_bin" exec "$task" sh -c "echo $nonce" \
        >"$out_dir/arms/session/exec.out" 2>"$out_dir/arms/session/exec.err"
      echo "$?" > "$out_dir/arms/session/exec.rc"
      "${exec_env[@]}" "$cang_bin" exec "$task" sh -c 'exit 7' \
        >/dev/null 2>>"$out_dir/arms/session/exec.err"
      echo "$?" > "$out_dir/arms/session/exec-exit.rc"
      "${exec_env[@]}" "$cang_bin" exec "$task" sh -c 'stat -f -c %T /' \
        >"$out_dir/arms/session/exec-stat.out" 2>>"$out_dir/arms/session/exec.err"
      echo "$?" > "$out_dir/arms/session/exec-stat.rc"
      if [ "$with_attach" -eq 1 ]; then
        # The attach call must run in the same campaign environment as exec: a bare
        # command reads the default state root and reports "no active task".
        local attach_cmd="env XDG_CONFIG_HOME=$root/config XDG_STATE_HOME=$root/state CONTAINERS_STORAGE_CONF=$storage_conf CANG_IMAGE=$image_ref $cang_bin attach --force $task"
        timeout 60 script -q -e -c "$attach_cmd" /dev/null \
          >"$out_dir/arms/session/attach.log" 2>&1
        echo "$?" > "$out_dir/arms/session/attach.rc"
      fi
      ;;
  esac
}

say "campaign $out_dir"
for arm in $arms_list; do
  mkdir -p "$out_dir/arms/$arm"
  run_arm "$arm"
done
stat -c '%i|%s|%Y' "$root_image" >"$out_dir/image-after"

# ---- scoring --------------------------------------------------------------
scorer=(python3 "$score_src" --out-dir "$out_dir" --arms "${arms_list// /,}"
        --mem "$mem_gib" --refusal-table "$refusal_table")
[ -n "$expect_root_entries" ] && scorer+=(--expect-root-entries "$expect_root_entries")
[ -n "$min_walk_ratio" ] && scorer+=(--min-walk-ratio "$min_walk_ratio")
[ -n "$root_image_label" ] && scorer+=(--root-image-label "$root_image_label")
[ -n "$rendezvous_path" ] && scorer+=(--rendezvous-path "$rendezvous_path")
[ -n "$max_launch_overhead_pct" ] && scorer+=(--max-launch-overhead-pct "$max_launch_overhead_pct")
[ "$with_attach" -eq 1 ] && scorer+=(--with-attach)
say "checks"
"${scorer[@]}"
verdict=$?
say "evidence: $out_dir (reclaim an arm with: podman unshare rm -rf $out_dir/arms/<arm>)"
exit "$verdict"
