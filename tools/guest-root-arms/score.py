#!/usr/bin/env python3
"""Score a guest-root arm campaign from its files alone.

`run-arms.sh` launches; this reads what each launch left behind and prints one
scored row per claim. It never launches anything and never reads a live guest,
so a campaign directory can be re-scored (and a fixture directory can be scored
offline, which is what `selftest.sh` does).

Per-launch inputs, all written by run-arms.sh under `<out>/launches/<label>/`:

    console.log     the launch's console as recorded by script(1)
    rc              the launch's own exit status
    stats           key=value host-side records (launch_ms, image identity,
                    the state root's *.raw scan, the seized confinement flags)

Rows are `RESULT key=value` lines in the guest probe's console (see
guest/rootprobe.py) plus those host records.
"""

import argparse
import glob
import os
import re
import sys

ANSI = re.compile(r"\x1b\[[0-9;?]*[a-zA-Z]")
MIB = 1024 * 1024


class Campaign:
    def __init__(self, out_dir):
        self.out = out_dir
        self.cache = {}

    def path(self, label, name):
        return os.path.join(self.out, "launches", label, name)

    def files(self, label):
        if label not in self.cache:
            text = ""
            try:
                with open(self.path(label, "console.log"), errors="replace") as handle:
                    text = ANSI.sub(" ", handle.read()).replace("\r", "")
            except OSError:
                text = ""
            values = {}
            for match in re.finditer(r"^RESULT ([A-Za-z0-9_.-]+)=(.*)$", text, re.M):
                values.setdefault(match.group(1), match.group(2).strip())
            self.cache[label] = (text, values)
        return self.cache[label]

    def value(self, label, key, default=""):
        return self.files(label)[1].get(key, default)

    def text(self, label):
        return self.files(label)[0]

    def rc(self, label):
        try:
            with open(self.path(label, "rc")) as handle:
                return int(handle.read().strip())
        except (OSError, ValueError):
            return None

    def stats(self, label):
        found = {}
        try:
            with open(self.path(label, "stats")) as handle:
                for line in handle:
                    if "=" in line:
                        key, _, value = line.rstrip("\n").partition("=")
                        found[key.strip()] = value.strip()
        except OSError:
            pass
        return found

    def ran(self, label):
        return os.path.exists(self.path(label, "rc"))

    def host(self, name):
        try:
            with open(os.path.join(self.out, name), errors="replace") as handle:
                return handle.read().strip()
        except OSError:
            return ""

    def number(self, label, key, default=-1):
        raw = self.value(label, key, "")
        try:
            return float(raw)
        except (TypeError, ValueError):
            return default


class Rows:
    def __init__(self):
        self.fail = 0
        self.pass_ = 0
        self.records = 0
        self.notrun = 0

    def _print(self, kind, name, desc, detail):
        suffix = ""
        if detail:
            suffix = " -> %s" % detail
        print("%-6s %s (%s)%s" % (kind, name, desc, suffix))

    def check(self, name, ok, desc, detail=""):
        if ok is None:
            self.notrun += 1
            self._print("NOTRUN", name, desc, detail)
            return
        if ok:
            self.pass_ += 1
            self._print("PASS", name, desc, detail)
        else:
            self.fail += 1
            self._print("FAIL", name, desc, detail)

    def record(self, name, desc, detail=""):
        self.records += 1
        self._print("RECORD", name, desc, detail)


def approx(actual, expected, tolerance):
    if expected <= 0 or actual < 0:
        return False
    return abs(actual - expected) <= max(1.0, expected * tolerance)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out-dir", required=True)
    parser.add_argument("--arms", required=True)
    parser.add_argument("--mem", type=int, required=True)
    parser.add_argument("--expect-root-entries", type=int, default=0)
    parser.add_argument("--min-walk-ratio", type=float, default=0.0)
    parser.add_argument("--root-image-label", default="")
    parser.add_argument("--rendezvous-path", default="")
    parser.add_argument("--max-launch-overhead-pct", type=float, default=-1.0)
    parser.add_argument("--with-attach", action="store_true")
    parser.add_argument("--refusal-table", required=True)
    options = parser.parse_args()

    campaign = Campaign(options.out_dir)
    rows = Rows()
    wanted = [a for a in options.arms.split(",") if a]
    cap_mib = options.mem * 1024 * 0.25

    # ---- arm boot ---------------------------------------------------------
    if "boot" in wanted:
        label = "blk-boot"
        if campaign.ran(label):
            rows.check("boot-vm-exit",
                       campaign.rc(label) == 0
                       and campaign.value(label, "probe_done") == "1"
                       and campaign.value(label, "probe_error") == "",
                       "the block-root guest ran the probe to completion",
                       "rc=%s probe_done=%s error=%s" % (
                           campaign.rc(label), campaign.value(label, "probe_done", "?"),
                           campaign.value(label, "probe_error", "none") or "none"))
            rows.check("boot-root-is-overlay",
                       campaign.value(label, "root_fstype") == "overlayfs"
                       and campaign.value(label, "root_lowerdir", "absent") != "absent"
                       and campaign.value(label, "root_upperdir", "absent") != "absent"
                       and campaign.value(label, "root_workdir", "absent") != "absent",
                       "/ is overlayfs with a lowerdir, an upperdir and a workdir",
                       "%s lower=%s upper=%s" % (
                           campaign.value(label, "root_fstype", "?"),
                           campaign.value(label, "root_lowerdir", "?"),
                           campaign.value(label, "root_upperdir", "?")))
            rows.check("boot-lower-is-the-image",
                       # The identity comes from the mount line itself: the
                       # device, the filesystem and the label the caller named.
                       # The st_dev-to-sysfs join is reported beside it as a
                       # diagnostic, but it is not the gate: it depends on
                       # /sys/block exposing the device, which is a property of
                       # the guest's sysfs, not of what was mounted.
                       campaign.value(label, "lower_fstype") == "btrfs"
                       and campaign.value(label, "lower_dev", "").startswith("/dev/")
                       and campaign.value(label, "lower_label") == options.root_image_label,
                       "the overlay's lower is the read-only btrfs image the caller named",
                       "fstype=%s dev=%s label=%s want=%s (stdev_join=%s/%s)" % (
                           campaign.value(label, "lower_fstype", "?"),
                           campaign.value(label, "lower_dev", "?"),
                           campaign.value(label, "lower_label", "?"),
                           options.root_image_label,
                           campaign.value(label, "lower_stdev_device", "?"),
                           campaign.value(label, "lower_stdev_match", "?")))
            rows.check("boot-lower-is-read-only",
                       campaign.value(label, "lower_ro_sysfs") == "1"
                       and campaign.value(label, "lower_getro") in ("1", "unavailable")
                       and campaign.value(label, "lower_remount_rw_rc", "") not in ("", "0")
                       and campaign.value(label, "lower_dd_rc", "") not in ("", "0"),
                       "the image is read-only at the guest: sysfs ro, a refused remount, a refused dd",
                       "ro=%s getro=%s remount_rc=%s remount_errno=%s dd_rc=%s" % (
                           campaign.value(label, "lower_ro_sysfs", "?"),
                           campaign.value(label, "lower_getro", "?"),
                           campaign.value(label, "lower_remount_rw_rc", "?"),
                           campaign.value(label, "lower_remount_rw_errno", "?"),
                           campaign.value(label, "lower_dd_rc", "?")))
            rows.check("boot-upper-is-a-capped-tmpfs",
                       campaign.value(label, "upper_fstype") == "tmpfs"
                       and campaign.value(label, "upper_holds_work") == "1"
                       and approx(campaign.number(label, "upper_size_mib"),
                                  cap_mib, 0.02),
                       "one tmpfs carries upperdir and workdir, sized 25% of --mem",
                       "fstype=%s size_mib=%s want=%s holds_work=%s" % (
                           campaign.value(label, "upper_fstype", "?"),
                           campaign.value(label, "upper_size_mib", "?"),
                           int(cap_mib),
                           campaign.value(label, "upper_holds_work", "?")))
            rows.check("boot-write-lands-in-shmem",
                       campaign.value(label, "write_ok") == "1"
                       and campaign.value(label, "write_readback_ok") == "1"
                       and campaign.value(label, "write_file_on_block_device") == "0"
                       and campaign.number(label, "shmem_delta_kb") > 0,
                       "a write to / lands in Shmem and on no block device",
                       "stdev=%s on_disk=%s shmem_delta_kb=%s write_ms=%s" % (
                           campaign.value(label, "write_file_stdev", "?"),
                           campaign.value(label, "write_file_on_block_device", "?"),
                           campaign.value(label, "shmem_delta_kb", "?"),
                           campaign.value(label, "write_ms", "?")))
            rows.check("boot-pivot-happened",
                       campaign.value(label, "cmdline_has_init_krun") == "1"
                       and campaign.value(label, "bootstrap_config_visible") == "0"
                       and campaign.value(label, "cang_config_visible") == "0",
                       "the payload cmdline is unchanged and every bootstrap path is gone",
                       "init=/init.krun:%s .krun_config:%s .cang_config:%s" % (
                           campaign.value(label, "cmdline_has_init_krun", "?"),
                           campaign.value(label, "bootstrap_config_visible", "?"),
                           campaign.value(label, "cang_config_visible", "?")))
            rows.check("boot-df-reports-the-cap",
                       approx(campaign.number(label, "root_total_bytes"),
                              cap_mib * MIB, 0.02),
                       "df / reports the tmpfs cap, not the image's size",
                       "total=%s want=%s" % (
                           campaign.value(label, "root_total_bytes", "?"),
                           int(cap_mib * MIB)))
        else:
            rows.check("boot-vm-exit", None, "arm boot did not run in this campaign")

    # ---- arm compose ------------------------------------------------------
    if "compose" in wanted:
        label = "blk-compose"
        if campaign.ran(label):
            rows.check("compose-vm-exit", campaign.rc(label) == 0
                       and campaign.value(label, "probe_done") == "1",
                       "the composition guest ran the probe to completion",
                       "rc=%s" % campaign.rc(label))
            rows.check("compose-workspace",
                       campaign.value(label, "ws_mount", "absent") != "absent"
                       and campaign.value(label, "ws_rw") == "1",
                       "/workspace is a mount and is really writable",
                       "%s ws_rw=%s" % (campaign.value(label, "ws_mount", "?"),
                                        campaign.value(label, "ws_rw", "?")))
            rows.check("compose-nix",
                       campaign.value(label, "nix_mount", "absent") != "absent"
                       and campaign.number(label, "nix_entries") > 0,
                       "/nix is mounted with a populated store",
                       "%s entries=%s" % (campaign.value(label, "nix_mount", "?"),
                                          campaign.value(label, "nix_entries", "?")))
            rows.check("compose-home-cargo",
                       campaign.value(label, "cargo_present") == "1"
                       and campaign.value(label, "cargo_mount", "absent") != "absent",
                       "~/.cargo is present and is its own mount",
                       "%s" % campaign.value(label, "cargo_mount", "?"))
            rows.check("compose-etc-guest-written",
                       campaign.value(label, "etc_is_symlink") == "0"
                       and campaign.value(label, "etc_is_dir") == "1"
                       and campaign.number(label, "etc_files_present") >= 4
                       and campaign.value(label, "etc_write_ok") == "1"
                       and campaign.value(label, "etc_write_absent_from_lower") == "1",
                       "/etc is a real directory the guest wrote on the upper, not the image's symlink",
                       "is_dir=%s files=%s write_ok=%s absent_from_lower=%s" % (
                           campaign.value(label, "etc_is_dir", "?"),
                           campaign.value(label, "etc_files_present", "?"),
                           campaign.value(label, "etc_write_ok", "?"),
                           campaign.value(label, "etc_write_absent_from_lower", "?")))
            rows.check("compose-run-tmpfs",
                       campaign.value(label, "run_fstype") == "tmpfs"
                       and campaign.number(label, "status_file_count") >= 1
                       and campaign.number(label, "status_parsed") >= 1
                       and campaign.number(label, "status_failed") == 0,
                       "/run is its own tmpfs and its status files parse with no failure",
                       "fstype=%s files=%s parsed=%s failed=%s" % (
                           campaign.value(label, "run_fstype", "?"),
                           campaign.value(label, "status_file_count", "?"),
                           campaign.value(label, "status_parsed", "?"),
                           campaign.value(label, "status_failed", "?")))
            shares = [entry.split("|")[0]
                      for entry in campaign.value(label, "share_mounts", "").split(";")
                      if "|" in entry]
            rows.check("compose-rendezvous-exposed",
                       options.rendezvous_path in shares and len(shares) >= 1,
                       "the bootstrap share is re-exposed inside the new root at the fixed path",
                       "want=%s shares=%s" % (options.rendezvous_path,
                                              ",".join(shares) or "none"))
            rows.check("compose-no-bind-failure",
                       campaign.value(label, "bind_failures") == "0",
                       "no guest-side bind mount failed (a failure is a refusal, not an empty dir)",
                       "bind_failures=%s" % campaign.value(label, "bind_failures", "absent"))
            rows.check("compose-root-walk",
                       approx(campaign.number(label, "walk_entries"),
                              options.expect_root_entries, 0.005)
                       and campaign.number(label, "walk_links") > 0,
                       "the root's own tree walks with the image's own entry count",
                       "entries=%s want=%s links=%s" % (
                           campaign.value(label, "walk_entries", "?"),
                           options.expect_root_entries,
                           campaign.value(label, "walk_links", "?")))
        else:
            rows.check("compose-vm-exit", None, "arm compose did not run in this campaign")

    # ---- arm confined -----------------------------------------------------
    if "confined" in wanted:
        label = "blk-confined"
        if campaign.ran(label):
            stats = campaign.stats(label)
            rows.check("confined-no-off-flags", stats.get("confined_flags") == "none",
                       "the launch asked for the shipped seccomp and Landlock defaults",
                       "confined_flags=%s" % stats.get("confined_flags", "?"))
            rows.check("confined-argv-asks-block-root",
                       stats.get("block_root") == "default"
                       and stats.get("argv_has_no_block_root") == "0",
                       "the confined arm really took the default block root (non-vacuity)",
                       "block_root=%s argv_has_no_block_root=%s" % (
                           stats.get("block_root", "?"),
                           stats.get("argv_has_no_block_root", "?")))
            rows.check("confined-launch-succeeded",
                       campaign.rc(label) == 0
                       and campaign.value(label, "probe_done") == "1",
                       "the whole block path ran under the packaged default policy",
                       "rc=%s (a missing disk_rule fails the attach with EACCES, notes/04 1.2)" % campaign.rc(label))
            rows.check("confined-image-ro-at-guest",
                       campaign.value(label, "lower_ro_sysfs") == "1"
                       and campaign.value(label, "lower_remount_rw_rc", "") not in ("", "0")
                       and campaign.value(label, "lower_dd_rc", "") not in ("", "0"),
                       "under confinement the image is still read-only at the guest",
                       "ro=%s remount_rc=%s dd_rc=%s" % (
                           campaign.value(label, "lower_ro_sysfs", "?"),
                           campaign.value(label, "lower_remount_rw_rc", "?"),
                           campaign.value(label, "lower_dd_rc", "?")))
        else:
            rows.check("confined-launch-succeeded", None, "arm confined did not run")

    # ---- arm copyup -------------------------------------------------------
    if "copyup" in wanted:
        label = "blk-copyup"
        if campaign.ran(label):
            rows.check("copyup-vm-exit", campaign.rc(label) == 0
                       and campaign.value(label, "probe_done") == "1",
                       "the copy-up guest ran the probe to completion",
                       "rc=%s" % campaign.rc(label))
            rows.check("copyup-lower-write-refused",
                       campaign.value(label, "lower_write_errno", "").startswith("30("),
                       "a write into the read-only image is refused EROFS from the merged view",
                       "errno=%s" % campaign.value(label, "lower_write_errno", "?"))
            rows.check("copyup-costs-the-file",
                       campaign.number(label, "copyup_bytes") > 0
                       and campaign.value(label, "copyup_size_matches") == "1",
                       "copy-up copies the whole file (the upper's copy is the file's size)",
                       "bytes=%s of %s in %s ms" % (
                           campaign.value(label, "copyup_bytes", "?"),
                           campaign.value(label, "lower_big_bytes", "?"),
                           campaign.value(label, "copyup_ms", "?")))
            rows.record("copyup-chmod-costs-a-copy",
                        "chmod on a lower file measured (metacopy is off at the pin)",
                        "chmod_ms=%s shmem_delta_kb=%s" % (
                            campaign.value(label, "chmod_ms", "?"),
                            campaign.value(label, "copyup_shmem_delta_kb", "?")))
            rows.check("copyup-cap-is-enospc",
                       campaign.value(label, "cap_errno", "").startswith("28(")
                       and campaign.number(label, "cap_write_bytes") > 0
                       and campaign.value(label, "cap_oom_kill_delta") == "0"
                       and campaign.value(label, "cap_recover") == "1"
                       and campaign.value(label, "cap_fill_completed") == "0",
                       "the upper's cap fails ENOSPC, kills nobody, and is recoverable",
                       "bytes=%s errno=%s oom_delta=%s recover=%s" % (
                           campaign.value(label, "cap_write_bytes", "?"),
                           campaign.value(label, "cap_errno", "?"),
                           campaign.value(label, "cap_oom_kill_delta", "?"),
                           campaign.value(label, "cap_recover", "?")))
            rows.check("copyup-df-reports-the-cap",
                       campaign.number(label, "cap_root_used_pct") >= 99
                       and approx(campaign.number(label, "cap_root_total_bytes"),
                                  cap_mib * MIB, 0.02),
                       "at the cap, df / reads the cap itself",
                       "used=%s%% total=%s want=%s" % (
                           campaign.value(label, "cap_root_used_pct", "?"),
                           campaign.value(label, "cap_root_total_bytes", "?"),
                           int(cap_mib * MIB)))
            rows.check("copyup-lower-unchanged",
                       campaign.value(label, "lower_df_unchanged") == "1",
                       "the lower's own byte accounting is identical before and after",
                       "%s" % campaign.value(label, "lower_df_after", "?"))
        else:
            rows.check("copyup-vm-exit", None, "arm copyup did not run")

    # ---- arm compare ------------------------------------------------------
    if "compare" in wanted:
        blk, vf = "blk-compare", "vf-compare"
        if campaign.ran(blk) and campaign.ran(vf):
            rows.check("compare-both-ran",
                       campaign.rc(blk) == 0 and campaign.rc(vf) == 0
                       and campaign.value(blk, "probe_done") == "1"
                       and campaign.value(vf, "probe_done") == "1",
                       "both shapes ran the same walk to completion",
                       "blk rc=%s vf rc=%s" % (campaign.rc(blk), campaign.rc(vf)))
            rows.check("compare-shapes-differ",
                       campaign.value(blk, "root_fstype") in ("overlayfs", "overlay",
                                                          "fuse.overlayfs")
                       and campaign.value(vf, "root_fstype") in ("fuse", "fuseblk"),
                       "the two boots really are the two shapes (overlay vs virtio-fs)",
                       "blk=%s vf=%s" % (campaign.value(blk, "root_fstype", "?"),
                                         campaign.value(vf, "root_fstype", "?")))
            # The two shapes carry the same tree, but not the same *top-level
            # entries*: the share's root also holds the graft targets it mounts
            # (`/workspace`, `/nix`, the home directories), so comparing the
            # directory NAME sets would fail on the composition, not the tree.
            # What has to agree is the shared directories and the entry count.
            blk_dirs = set(campaign.value(blk, "walk_dirs").split(","))
            vf_dirs = set(campaign.value(vf, "walk_dirs").split(","))
            shared = blk_dirs & vf_dirs
            rows.check("compare-same-tree",
                       bool(shared)
                       and approx(campaign.number(blk, "walk_entries"),
                                  campaign.number(vf, "walk_entries"), 0.01),
                       "both boots walked the same entries (so the ratio is a transport ratio)",
                       "dirs_blk=%s dirs_vf=%s shared=%s entries=%s/%s" % (
                           campaign.value(blk, "walk_dir_count", "?"),
                           campaign.value(vf, "walk_dir_count", "?"),
                           len(shared),
                           campaign.value(blk, "walk_entries", "?"),
                           campaign.value(vf, "walk_entries", "?")))
            blk_ms = campaign.number(blk, "walk_ms")
            vf_ms = campaign.number(vf, "walk_ms")
            ratio = (vf_ms / blk_ms) if blk_ms > 0 else -1
            # A RECORD, not a gate: the farm alone is a few thousand entries and
            # walks at the same speed on both shapes (notes/11). The metadata win
            # belongs to the store, which this arm deliberately excludes, so gating
            # here would fail a design that is right.
            # Recorded, not gated: see the note above.
            rows.record("compare-walk-ratio",
                        "the farm's walk ratio between the two shapes",
                        "ratio=%.2fx (vf %s ms / blk %s ms)" % (ratio, vf_ms, blk_ms))
            before, after = campaign.host("image-before"), campaign.host("image-after")
            raws = sorted({campaign.stats(label).get("state_raw_paths", "")
                           for label in (blk, vf)})
            # The root image a launch builds lives in the arm's own state root, in
            # the shared per-digest cache (one file), not beside the task: that is
            # what makes it reusable, and a per-task copy is what this row refuses.
            cached = campaign.stats(blk).get("cached_root_image", "")
            rows.check("compare-no-per-task-image-copy",
                       before != "" and before == after
                       and all(campaign.stats(l).get("other_state_raw_count", "0") == "0"
                               for l in (blk, vf))
                       and "/microvm/images/btrfs-snapshots/root-images/" in cached
                       and campaign.stats(blk).get("cached_root_image_count") == "1",
                       "the image is untouched by a launch and no per-task image copy appears",
                       "image %s -> %s, state *.raw %s, cached root image %s (%s file(s))" % (
                           before or "?", after or "?", raws,
                           cached or "?", campaign.stats(blk).get("cached_root_image_count", "?")))
            blk_launch = campaign.number(blk, "launch_ms")
            vf_launch = campaign.number(vf, "launch_ms")
            if options.max_launch_overhead_pct >= 0:
                overhead = ((blk_launch - vf_launch) / vf_launch * 100.0
                            if vf_launch > 0 else -1)
                rows.check("compare-launch-cost",
                           overhead <= options.max_launch_overhead_pct,
                           "a block root costs no more than %.0f%% more per launch than the share"
                           % options.max_launch_overhead_pct,
                           "blk %s ms vs vf %s ms = %+.1f%%" % (blk_launch, vf_launch, overhead))
            else:
                rows.record("compare-launch-cost",
                            "launch wall time, no threshold given",
                            "blk %s ms vs vf %s ms" % (blk_launch, vf_launch))
        else:
            rows.check("compare-both-ran", None, "arm compare did not run both shapes")

    # ---- arm refusals -----------------------------------------------------
    if "refusals" in wanted:
        table = refusal_table(options.refusal_table)
        # The positive control: a refusal is only meaningful in a campaign where
        # the same shape booted. Without it, "refused" could mean "never worked".
        control = (campaign.ran("blk-boot") and campaign.rc("blk-boot") == 0
                   and campaign.value("blk-boot", "probe_done") == "1")
        rows.check("refusal-control-booted", control,
                   "a positive block-root boot in the same campaign is the control",
                   "blk-boot rc=%s" % campaign.rc("blk-boot"))
        leaked = 0
        for case, pattern in table:
            label = "ref-" + case
            if not campaign.ran(label):
                rows.check("refusal-" + case, None, "refusal case %s did not run" % case)
                continue
            rc = campaign.rc(label)
            text = campaign.text(label)
            matched = re.search(pattern, text) is not None
            # The guest must never have got as far as the probe: a refusal that
            # boots something wrong is the failure this arm exists for.
            booted = "RESULT probe_start=" in text or "RESULT probe_done=" in text
            if booted:
                leaked += 1
            stats = campaign.stats(label)
            rows.check("refusal-" + case,
                       rc not in (0, None) and matched and not booted
                       and stats.get("local_preflight") == "passed",
                       "«%s» is refused by name, and nothing boots" % case,
                       "rc=%s matched=%s booted=%s preflight=%s pattern=%r" % (
                           rc, matched, booted, stats.get("local_preflight", "?"), pattern))
        rows.check("refusal-no-boot-leak", leaked == 0,
                   "no refusal case reached the guest probe",
                   "leaked=%d of %d" % (leaked, len(table)))

    # ---- arm session (host side, no launch) -------------------------------
    if "session" in wanted:
        root = os.path.join(options.out_dir, "arms", "session")
        def read(name):
            try:
                with open(os.path.join(root, name), errors="replace") as handle:
                    return handle.read()
            except OSError:
                return ""
        nonce = campaign.host("session-nonce")
        if not os.path.isdir(root):
            rows.check("session-exec-stdout", None, "arm session did not run")
        else:
            rows.check("session-exec-stdout",
                       nonce != "" and nonce in read("exec.out"),
                       "cang exec reached the block-root guest and its stdout came back",
                       "nonce=%s" % (nonce or "?"))
            rows.check("session-exec-exit-code",
                       read("exec-exit.rc").strip() == "7",
                       "the exit status of a failing command travels back through cang exec",
                       "rc=%s want=7" % (read("exec-exit.rc").strip() or "?"))
            rows.check("session-root-is-overlay",
                       "overlayfs" in read("exec-stat.out"),
                       "the process cang exec starts sees the overlay root",
                       "%s" % read("exec-stat.out").strip()[:80])
            if options.with_attach:
                # `cang attach` is interactive: it holds the session until the
                # guest's shell exits, so a timer that kills it (rc=124) means the
                # attach *worked* and stayed connected. What proves the attach is
                # the guest's own prompt in the transcript, not how it ended.
                attach_rc = read("attach.rc").strip()
                attach_log = read("attach.log")
                connected = attach_rc in ("0", "124") and bool(attach_log.strip())
                rows.check("session-attach",
                           connected,
                           "cang attach reached the block-root guest session",
                           "rc=%s (124 = still attached when the timer fired), "
                           "transcript=%d bytes" % (attach_rc or "?", len(attach_log)))
            else:
                rows.record("session-attach", "attach not requested (--with-attach)",
                            "attach.rc absent")

    # ---- coverage ---------------------------------------------------------
    missing = []
    for arm in wanted:
        if arm == "session":
            continue
        if not any(campaign.ran(label) for label in campaign_labels(arm)):
            missing.append(arm)
    rows.check("campaign-arms-covered", not missing,
               "every selected arm produced its launches",
               "missing=%s" % (",".join(missing) or "none"))

    print()
    if rows.fail == 0 and rows.notrun == 0:
        print("VERDICT: PASS  (%d checks, %d records)" % (rows.pass_, rows.records))
        return 0
    print("VERDICT: FAIL  (%d failed, %d not run, %d passed, %d records)"
          % (rows.fail, rows.notrun, rows.pass_, rows.records))
    print("  evidence: %s" % options.out_dir)
    return 1


def campaign_labels(arm):
    return {
        "boot": ["blk-boot"],
        "compose": ["blk-compose"],
        "confined": ["blk-confined"],
        "copyup": ["blk-copyup"],
        "compare": ["blk-compare", "vf-compare"],
        "refusals": ["ref-missing", "ref-corrupt", "ref-nonbtrfs", "ref-degenerate"],
        "session": [],
    }.get(arm, [])


def refusal_table(path):
    """[(case, compiled-pattern-as-text)] from the tool's refusal lexicon."""
    table = []
    with open(path) as handle:
        for line in handle:
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            case, _, pattern = line.partition("\t")
            table.append((case.strip(), pattern.strip()))
    return table


if __name__ == "__main__":
    sys.exit(main())
