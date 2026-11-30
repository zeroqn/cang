#!/usr/bin/env python3
"""Write a synthetic campaign directory for score.py, one field mutated per variant.

This is the offline proof that scoring is not vacuous: `selftest.sh` scores the
`good` variant (which must PASS) and then every mutation (which must FAIL, and
must name the row it broke). Nothing here launches anything; it only writes the
files score.py reads.

Usage: make_campaign.py --out DIR [--variant NAME] [--mem GiB]
"""

import argparse
import os
import sys

WALK_DIRS = "bin,dri,etc,include,lib,libexec,models,nix-support,resource-root,sbin,share,usr,var"

BOOT = {
    "probe_start": "boot",
    "root_mount": "/dev/vdb|/|overlay|rw,relatime,lowerdir=/lower,upperdir=/scratch/upper,workdir=/scratch/work,uuid=on",
    "root_fstype": "overlayfs",
    "root_total_bytes": "1073741824",
    "root_free_bytes": "1073217536",
    "root_lowerdir": "/lower",
    "root_upperdir": "/scratch/upper",
    "root_workdir": "/scratch/work",
    "lower_mount": "/dev/vdb|/lower|btrfs|ro,relatime,discard=async,space_cache=v2",
    "lower_fstype": "btrfs",
    "lower_dev": "/dev/vdb",
    "lower_ro_sysfs": "1",
    "lower_getro": "1",
    "lower_label": "CANG_ROOT",
    "lower_remount_rw_rc": "32",
    "lower_remount_rw_errno": "EACCES(13)",
    "lower_remount_rw_msg": "mount: /lower: mount point is read-only.",
    "lower_dd_rc": "1",
    "lower_stdev_match": "1",
    "lower_stdev_device": "vdb",
    "upper_mount": "tmpfs|/scratch|tmpfs|rw,nosuid,nodev,size=1048576k,mode=755",
    "upper_fstype": "tmpfs",
    "upper_size_option": "1048576k",
    "upper_size_mib": "1024",
    "upper_holds_work": "1",
    "mem_total_kb": "4015984",
    "block_device_count": "3",
    "write_ok": "1",
    "write_readback_ok": "1",
    "write_file_stdev": "46",
    "write_file_on_block_device": "0",
    "write_file_stdev_name": "none",
    "write_ms": "1.2",
    "shmem_kb_before": "1024",
    "shmem_kb_after": "2048",
    "shmem_delta_kb": "1024",
    "cmdline_has_init_krun": "1",
    "bootstrap_init_visible": "0",
    "bootstrap_config_visible": "0",
    "cang_config_visible": "0",
    "probe_done": "1",
}

COMPOSE = {
    "probe_start": "compose",
    "ws_mount": "cang-share|/workspace|virtiofs|rw,relatime",
    "nix_mount": "overlay|/nix|overlay|rw,relatime,lowerdir=/run/cang/nix-lower,upperdir=/workspace/.cang/nix/u,workdir=/workspace/.cang/nix/w",
    "run_mount": "tmpfs|/run|tmpfs|rw,nosuid,nodev,size=2014784k",
    "tmp_mount": "tmpfs|/tmp|tmpfs|rw,nosuid,nodev,size=2014784k",
    "ws_fstype": "virtiofs",
    "nix_fstype": "overlay",
    "run_fstype": "tmpfs",
    "tmp_fstype": "tmpfs",
    "home": "/home/dev",
    "cargo_mount": "cang-share|/home/dev/.cargo|virtiofs|rw,relatime",
    "cargo_present": "1",
    "etc_is_symlink": "0",
    "etc_is_dir": "1",
    "etc_files_present": "5",
    "etc_write_ok": "1",
    "etc_write_absent_from_lower": "1",
    "ws_rw": "1",
    "nix_entries": "694",
    "status_file_count": "3",
    "status_parsed": "3",
    "status_failed": "0",
    "status_nix": "ready",
    "status_podman": "ready",
    "status_kache": "started",
    "share_mount_count": "1",
    "share_mounts": "/cang-share|virtiofs",
    "bind_failures": "0",
    "walk_entries": "4580",
    "walk_links": "4235",
    "walk_dir_count": "13",
    "walk_dirs": WALK_DIRS,
    "probe_done": "1",
}

COPYUP = {
    "probe_start": "copyup",
    "lower_df_before": "Data used=2.71MiB|Metadata used=0.63MiB|System used=0.01MiB",
    "lower_scanned": "4579",
    "lower_big_path": "/lower/resource-root/kind",
    "lower_big_bytes": "3724",
    "copyup_ms": "0.94",
    "copyup_bytes": "3724",
    "copyup_size_matches": "1",
    "copyup_shmem_delta_kb": "4",
    "chmod_ms": "0.81",
    "lower_write_errno": "30(Read-only file system)",
    "cap_write_bytes": "1073741824",
    "cap_errno": "28(No space left on device)",
    "cap_ms": "412.0",
    "cap_oom_kill_delta": "0",
    "cap_root_total_bytes": "1073741824",
    "cap_root_free_bytes": "0",
    "cap_root_used_pct": "100",
    "cap_recover": "1",
    "cap_fill_completed": "0",
    "lower_df_after": "Data used=2.71MiB|Metadata used=0.63MiB|System used=0.01MiB",
    "lower_df_unchanged": "1",
    "probe_done": "1",
}

COMPARE_BLK = {
    "probe_start": "compare",
    "walk_ms": "322.4",
    "walk_entries": "4580",
    "walk_links": "4235",
    "walk_dir_count": "13",
    "walk_dirs": WALK_DIRS,
    "root_fstype": "overlayfs",
    "probe_done": "1",
}

COMPARE_VF = dict(COMPARE_BLK)
COMPARE_VF.update({"walk_ms": "3907.0", "root_fstype": "fuse"})

REFUSALS = {
    "ref-missing": "cang: root image /home/dev/disp/arms/refusals/missing.raw not found; refusing to "
                   "boot the bootstrap root as the guest's root",
    "ref-corrupt": "cang: root image corrupt: btrfs superblock at 0x10000 fails to mount "
                   "(bad tree block), refusing the launch",
    "ref-nonbtrfs": "cang: state location /dev/shm/cang-arm-state is not btrfs; the "
                    "btrfs-snapshot task-rootfs backend requires btrfs",
    "ref-degenerate": "cang: root image has no /nix in it and the guest init path "
                      "/nix/store/...-cang-guest-init/bin/cang-guest-init would not be found after "
                      "the pivot; refusing the launch",
}

MUTATIONS = {
    "good": {},
    # one field per variant, keyed by (label, key) -> value, plus console surgery
    "no-overlay": {("blk-boot", "root_fstype"): "fuse"},
    "lower-writable": {("blk-boot", "lower_ro_sysfs"): "0"},
    "upper-uncapped": {("blk-boot", "upper_size_mib"): "2048"},
    "write-on-disk": {("blk-boot", "write_file_on_block_device"): "1"},
    "bootstrap-visible": {("blk-boot", "bootstrap_config_visible"): "1"},
    "entries-off": {("blk-compose", "walk_entries"): "4000"},
    "no-rendezvous": {("blk-compose", "share_mounts"): "none"},
    "bind-failed": {("blk-compose", "bind_failures"): "1"},
    # `compare-walk-ratio` is a RECORD by design (the farm walks at the same speed
    # on both shapes, notes/11), so a low ratio cannot fail it; this mutation
    # breaks the *check* that decides whether the ratio means anything.
    "shapes-same": {("vf-compare", "root_fstype"): "overlayfs"},
    "cap-eio": {("blk-copyup", "cap_errno"): "5(Input/output error)"},
    "copyup-metadata-only": {("blk-copyup", "copyup_bytes"): "0",
                             ("blk-copyup", "copyup_size_matches"): "0"},
    "image-copied": {("blk-compare", "other_state_raw_count"): "1"},
    "image-not-cached": {("blk-compare", "cached_root_image"): "/out/arms/compare/root.raw"},
    "confined-off": {("blk-confined", "confined_flags"): "off"},
    "refusal-booted": {"__console__": ("ref-corrupt", "RESULT probe_start=boot")},
    "refusal-no-match": {"__console__": ("ref-missing", "cang: something went wrong")},
    "preflight-refused": {("ref-missing", "local_preflight"): "refused"},
    "control-failed": {("blk-boot", "probe_done"): "0"},
    "session-exit-zero": {"__file__": ("arms/session/exec-exit.rc", "0")},
}


def write_launch(root, label, rc, values, stats):
    directory = os.path.join(root, "launches", label)
    os.makedirs(directory, exist_ok=True)
    with open(os.path.join(directory, "console.log"), "w") as handle:
        for key, value in values.items():
            handle.write("RESULT %s=%s\r\n" % (key, value))
    with open(os.path.join(directory, "rc"), "w") as handle:
        handle.write("%d\n" % rc)
    with open(os.path.join(directory, "stats"), "w") as handle:
        for key, value in stats.items():
            handle.write("%s=%s\n" % (key, value))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", required=True)
    parser.add_argument("--variant", default="good")
    parser.add_argument("--mem", type=int, default=4)
    options = parser.parse_args()
    mutation = MUTATIONS[options.variant]

    launches = [
        ("blk-boot", 0, BOOT, {"mode": "boot", "shape": "blk"}),
        ("blk-compose", 0, COMPOSE, {"mode": "compose", "shape": "blk"}),
        ("blk-confined", 0, BOOT, {"mode": "boot", "shape": "blk"}),
        ("blk-copyup", 0, COPYUP, {"mode": "copyup", "shape": "blk"}),
        ("blk-compare", 0, COMPARE_BLK, {"mode": "compare", "shape": "blk"}),
        ("vf-compare", 0, COMPARE_VF, {"mode": "compare", "shape": "vf"}),
    ]
    for label in REFUSALS:
        launches.append((label, 1, {"probe_start": None}, {"mode": "boot", "shape": "blk"}))
    # The refusal arm's own boot, which populates the cache the cases then damage.
    launches.append(("ref-prep", 0, {"probe_start": None}, {"mode": "none", "shape": "blk"}))

    root_image_cache = ("/home/dev/disp/rootblk-fixture/arms/compare/state/cang"
                        "/microvm/images/btrfs-snapshots/root-images/sha256-abc.raw")
    stats_default = {
        "confined_flags": "none", "block_root": "default", "argv_has_no_block_root": "0",
        "launch_ms": "3400", "state_raw_count": "1", "state_raw_paths": root_image_cache,
        "other_state_raw_count": "0",
        "cached_root_image": root_image_cache, "cached_root_image_count": "1",
        "local_preflight": "passed",
        "root_image_reference": "/home/dev/disp/arms/root.raw",
    }
    for label, rc, values, extra in launches:
        merged = {k: v for k, v in values.items() if v is not None}
        stats = dict(stats_default)
        stats.update(extra)
        if label == "vf-compare":
            stats["launch_ms"] = "3300"
            # The control is the opt-out: it boots the share and builds no image.
            stats["block_root"] = "opt-out"
            stats["argv_has_no_block_root"] = "1"
            stats["state_raw_count"] = "0"
            stats["state_raw_paths"] = ""
            stats["cached_root_image"] = ""
            stats["cached_root_image_count"] = "0"
        for (target, key), value in [
                item for item in mutation.items()
                if isinstance(item[0], tuple) and len(item[0]) == 2]:
            if target == label:
                if key in stats:
                    stats[key] = value
                else:
                    merged[key] = value
        text = ""
        if label in REFUSALS:
            text = REFUSALS[label]
        if "__console__" in mutation:
            which, line = mutation["__console__"]
            if which == label:
                text = line
        write_launch(options.out, label, rc, merged, stats)
        if text:
            with open(os.path.join(options.out, "launches", label, "console.log"), "a") as handle:
                handle.write(text + "\r\n")

    os.makedirs(os.path.join(options.out, "arms", "session"), exist_ok=True)
    nonce = "cang-session-1764000000-4242"
    with open(os.path.join(options.out, "session-nonce"), "w") as handle:
        handle.write(nonce)
    # `session-attach` wants a transcript *and* a status of 0 or 124: an attach
    # that connected and then exited is a pass, and so is one the timer killed.
    # The fixture used to write the status alone, so the row could never pass.
    session = {"exec.out": nonce + "\n", "exec.rc": "0\n", "exec-exit.rc": "7\n",
               "exec-stat.out": "overlayfs\n", "attach.rc": "0\n",
               "attach.log": "cang-guest root: $ "}
    for name, text in session.items():
        with open(os.path.join(options.out, "arms", "session", name), "w") as handle:
            handle.write(text)
    for name, value in mutation.items():
        if isinstance(name, str) and name == "__file__":
            path, text = value
            with open(os.path.join(options.out, path), "w") as handle:
                handle.write(text)

    for name in ("image-before", "image-after"):
        value = "123456|105906176|1764000000"
        if options.variant == "image-copied" and name == "image-after":
            value = "123456|105906176|1764000099"
        with open(os.path.join(options.out, name), "w") as handle:
            handle.write(value + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
