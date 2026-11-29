#!/usr/bin/env python3
"""Guest-side probe for the block-root acceptance arms.

Runs as the launched guest command (piped in over stdin as base64 by
``run-arms.sh``, so nothing has to be delivered through a share that a block
root does not have). It prints ``RESULT key=value`` lines on stdout only; the
host scores the console and never reads the guest's disk.

Modes
    boot     the boot-identity arm: what ``/`` is, what its lower is, what its
             upper is, whether a write to ``/`` lands in shmem or on a disk
    compose  the composition arm: what is mounted where inside the new root,
             and whether the root's own tree walks faster than the share
    copyup   the cost arm: copy-up bytes and the tmpfs cap's exact failure

Usage: python3 - --mode {boot,compose,copyup}
"""

import errno
import glob
import os
import subprocess
import sys
import time

OUT = []

# Top-level entries that are never the root's own tree: mount points the init or
# the guest created (proc/sys/dev/run/tmp), the launch's own mounts (workspace,
# nix, lower, upper, mnt) and the per-launch $HOME binds (home, root) that note
# 02 §3 had to exclude from its write census for the same reason.
SHARE_FSTYPES = {"fuse", "fuseblk", "virtiofs", "fuse.virtiofs"}

WALK_EXCLUDE = {
    "proc", "sys", "dev", "run", "tmp", "mnt", "media", "lost+found",
    "workspace", "nix", "lower", "upper", "work", "home", "root",
    "cang-probe", "cang-probe-write", "cang-probe-cap",
    # The rendezvous mount: the bootstrap root (the image tree) is reachable
    # there, and walking it counts the image, not the root's own farm.
    "cang-share", ".cang-host",
}


def emit(key, value):
    OUT.append("RESULT %s=%s" % (key, value))


def run(argv, timeout=120):
    """(rc, stdout, stderr) of one guest command, never raising."""
    try:
        proc = subprocess.run(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              timeout=timeout)
    except Exception as exc:                      # missing binary, timeout, ...
        return (127, "", str(exc))
    return (proc.returncode,
            proc.stdout.decode("utf-8", "replace"),
            proc.stderr.decode("utf-8", "replace"))


def parse_mounts(text):
    """[(source, target, fstype, options)] from /proc/mounts text, unescaped."""
    rows = []
    for line in text.splitlines():
        fields = line.split()
        if len(fields) >= 4:
            rows.append(tuple(
                f.replace("\\040", " ").replace("\\011", "\t")
                for f in fields[:4]))
    return rows


def mounts():
    try:
        with open("/proc/mounts") as handle:
            return parse_mounts(handle.read())
    except OSError:
        return []


def option(options, name):
    wanted = name + "="
    for token in options.split(","):
        if token.startswith(wanted):
            return token[len(wanted):]
    return ""


def stat_f(path):
    """(fstype, total_bytes, free_bytes) from stat(1); statvfs has no f_type."""
    rc, out, _ = run(["stat", "-f", "-c", "%T|%b|%S|%a", path])
    if rc != 0:
        return ("unavailable", -1, -1)
    try:
        fstype, blocks, bsize, bfree = out.strip().split("|")
        return (fstype, int(blocks) * int(bsize), int(bfree) * int(bsize))
    except ValueError:
        return ("unavailable", -1, -1)


def dev_st(path):
    try:
        return os.stat(path).st_dev
    except OSError:
        return -1


def disk_stdevs():
    """{st_dev: block-device name} for every /sys/block entry."""
    found = {}
    for entry in glob.glob("/sys/block/*/dev"):
        try:
            with open(entry) as handle:
                major, minor = handle.read().strip().split(":")
            name = entry.split("/")[3]
            found[os.makedev(int(major), int(minor))] = name
        except (OSError, ValueError):
            continue
    return found


def meminfo_kb(key):
    try:
        with open("/proc/meminfo") as handle:
            for line in handle:
                if line.startswith(key + ":"):
                    return int(line.split()[1])
    except OSError:
        pass
    return -1


def vmstat(key):
    try:
        with open("/proc/vmstat") as handle:
            for line in handle:
                if line.startswith(key + " "):
                    return int(line.split()[1])
    except OSError:
        pass
    return -1


def sysfs_ro(device):
    """`/sys/block/<name>/ro` for a /dev/vdX-style source."""
    name = os.path.basename(device or "")
    if not name:
        return "unavailable"
    try:
        with open("/sys/block/%s/ro" % name) as handle:
            return handle.read().strip()
    except OSError:
        return "unavailable"


def reachable(path):
    """Where an overlay directory actually is once the pivot has shadowed it."""
    if not path or path == "/":
        return path
    if os.path.isdir(path):
        return path
    # The share's mountpoint is the launch's contract (`/cang-share`); the older
    # `/.cang-host` name is still tried so an archived campaign re-scores.
    for prefix in ("/cang-share", "/.cang-host"):
        under_share = prefix + path
        if os.path.isdir(under_share):
            return under_share
    return path


def enclosing_mount(target, rows):
    """The longest mount target that contains `target` (a path prefix)."""
    best = None
    for row in rows:
        if target == row[1] or target.startswith(row[1].rstrip("/") + "/"):
            if best is None or len(row[1]) > len(best[1]):
                best = row
    return best


def root_shape():
    """The overlay's own line, its lower and its upper, resolved by path."""
    rows = mounts()
    root = None
    for row in rows:
        if row[1] == "/":
            root = row
    if root is None:
        return {"rows": rows}
    lower = option(root[3], "lowerdir").split(":")[0]
    upper = option(root[3], "upperdir")
    work = option(root[3], "workdir")
    # After the pivot the overlay's own directories are shadowed: they were mounted
    # inside the bootstrap root, which now lives at /.cang-host, so /lower is
    # reachable as /.cang-host/lower. The option string still names the original
    # path, so resolve each one where it actually is.
    lower = reachable(lower)
    upper = reachable(upper)
    work = reachable(work)
    lower_mount = enclosing_mount(lower, rows) if lower else None
    upper_mount = enclosing_mount(upper, rows) if upper else None
    work_mount = enclosing_mount(work, rows) if work else None
    return {
        "rows": rows, "root": root, "lower": lower, "upper": upper,
        "work": work, "lower_mount": lower_mount, "upper_mount": upper_mount,
        "work_mount": work_mount,
    }


def show_mount(prefix, row):
    if row is None:
        emit(prefix, "absent")
    else:
        emit(prefix, "%s|%s|%s|%s" % row)


def lower_read_only(lower_mount):
    """Three read-outs from notes/04 §1.5: the sysfs bit, blockdev, a rw mount."""
    source = lower_mount[0] if lower_mount else ""
    emit("lower_dev", source or "absent")
    emit("lower_ro_sysfs", sysfs_ro(source))
    rc, out, _ = run(["blockdev", "--getro", source])
    emit("lower_getro", out.strip() if rc == 0 else "unavailable")
    if lower_mount is not None and lower_mount[1] != "/":
        rc, out, err = run(["mount", "-o", "remount,rw", lower_mount[1]])
        text = (out + err).strip().splitlines()
        emit("lower_remount_rw_rc", rc)
        emit("lower_remount_rw_errno", errno_name(err) if rc != 0 else "none")
        emit("lower_remount_rw_msg", text[-1] if text else "")
    # A raw write to the device: with VIRTIO_BLK_F_RO the driver refuses before
    # any request is queued (virtio_blk.c:1526-1528, notes/04 §1.5).
    if source.startswith("/dev/"):
        rc, _, err = run(["dd", "if=/dev/zero", "of=" + source, "bs=512", "count=1"])
        emit("lower_dd_rc", rc)


def errno_name(text):
    for number, name in errno.errorcode.items():
        if os.strerror(number) in (text or ""):
            return "%s(%d)" % (name, number)
    return "unknown"


def mode_boot():
    shape = root_shape()
    show_mount("root_mount", shape.get("root"))
    fstype, total, free = stat_f("/")
    emit("root_fstype", fstype)
    emit("root_total_bytes", total)
    emit("root_free_bytes", free)
    show_mount("lower_mount", shape.get("lower_mount"))
    show_mount("upper_mount", shape.get("upper_mount"))
    show_mount("work_mount", shape.get("work_mount"))
    emit("root_lowerdir", shape.get("lower") or "absent")
    emit("root_upperdir", shape.get("upper") or "absent")
    emit("root_workdir", shape.get("work") or "absent")
    if shape.get("lower_mount") is not None:
        lower_mount = shape["lower_mount"]
        emit("lower_fstype", lower_mount[2])
        # The device the mount reports is the one /sys says it is: st_dev of the
        # mount equal to makedev() of that block device's own major:minor.
        wanted = disk_stdevs().get(dev_st(lower_mount[1]), "")
        emit("lower_stdev_device", wanted or "none")
        emit("lower_stdev_match",
             1 if wanted and wanted == os.path.basename(lower_mount[0]) else 0)
        rc, out, _ = run(["blkid", "-o", "value", "-s", "LABEL", lower_mount[0]])
        emit("lower_label", out.strip() if rc == 0 and out.strip() else "unavailable")
        lower_read_only(lower_mount)
    if shape.get("upper_mount") is not None:
        upper = shape["upper_mount"]
        emit("upper_fstype", upper[2])
        size = option(upper[3], "size")
        emit("upper_size_option", size or "absent")
        emit("upper_size_mib", kib_to_mib(size))
        emit("upper_holds_work",
             1 if shape.get("work_mount") is not None
             and shape["work_mount"][1] == upper[1] else 0)
    emit("mem_total_kb", meminfo_kb("MemTotal"))

    # Where a write to `/` actually lands: byte growth in Shmem, and a st_dev
    # that belongs to no block device (notes/05 §4, notes/07 §1).
    disks = disk_stdevs()
    emit("block_device_count", len(disks))
    before = meminfo_kb("Shmem")
    start = time.monotonic()
    ok = 0
    payload = b"c" * (1024 * 1024)
    try:
        os.makedirs("/cang-probe-write", exist_ok=True)
        path = "/cang-probe-write/one-mib"
        with open(path, "wb") as handle:
            handle.write(payload)
            handle.flush()
            os.fsync(handle.fileno())
        ok = 1
        emit("write_readback_ok",
             1 if open(path, "rb").read(16) == payload[:16] else 0)
        emit("write_file_stdev", os.stat(path).st_dev)
        emit("write_file_on_block_device",
             1 if os.stat(path).st_dev in disks else 0)
        emit("write_file_stdev_name", disks.get(os.stat(path).st_dev, "none"))
        # Read Shmem before the unlink: deleting the file frees the very pages the
        # delta is measuring, which is how an earlier version of this probe
        # reported a 1 MiB write as 0 kB.
        emit("shmem_kb_before", before)
        emit("shmem_kb_after", meminfo_kb("Shmem"))
        emit("shmem_delta_kb", (meminfo_kb("Shmem") - before) if before >= 0 else -1)
        os.unlink(path)
    except OSError as exc:
        emit("write_errno", "%s(%s)" % (getattr(exc, "errno", "?"), exc.strerror))
    emit("write_ms", round((time.monotonic() - start) * 1000.0, 2))
    emit("write_ok", ok)
    emit("shmem_kb_before", before)
    emit("shmem_kb_after", meminfo_kb("Shmem"))
    emit("shmem_delta_kb", (meminfo_kb("Shmem") - before) if before >= 0 else -1)

    # The pivot, seen from inside: the payload cmdline is unchanged, and every
    # path the host wrote into the bootstrap root is unreachable
    # (notes/03 §1.2).
    try:
        with open("/proc/cmdline") as handle:
            cmdline = handle.read().strip()
    except OSError:
        cmdline = ""
    emit("cmdline_has_init_krun", 1 if "init=/init.krun" in cmdline else 0)
    emit("bootstrap_init_visible", 1 if os.path.exists("/init.krun") else 0)
    emit("bootstrap_config_visible",
         1 if os.path.exists("/.krun_config.json") else 0)
    emit("cang_config_visible", 1 if os.path.exists("/.cang_config.json") else 0)


def kib_to_mib(size):
    try:
        if size.endswith("k"):
            return int(size[:-1]) // 1024
        if size.endswith("m"):
            return int(size[:-1])
        if size.endswith("g"):
            return int(size[:-1]) * 1024
        return int(size) // (1024 * 1024)
    except (ValueError, AttributeError):
        return -1


def walk_dirs():
    try:
        names = sorted(os.listdir("/"))
    except OSError:
        return []
    return [name for name in names if name not in WALK_EXCLUDE]


def walk():
    """The root's own tree, the workload notes/01 measured at 12.2x."""
    entries = 0
    links = 0
    dirs = walk_dirs()
    for top in dirs:
        stack = [os.path.join("/", top)]
        while stack:
            current = stack.pop()
            try:
                with os.scandir(current) as listing:
                    for entry in listing:
                        entries += 1
                        try:
                            if entry.is_symlink():
                                links += 1
                                os.readlink(entry.path)
                        except OSError:
                            pass
                        try:
                            if entry.is_dir(follow_symlinks=False):
                                stack.append(entry.path)
                        except OSError:
                            pass
            except OSError:
                continue
    return entries, links, dirs


def show_statuses():
    paths = sorted(glob.glob("/run/cang/*.status"))
    emit("status_file_count", len(paths))
    parsed = 0
    failed = 0
    for path in paths:
        name = os.path.basename(path)[:-len(".status")]
        state = "unparsed"
        try:
            with open(path) as handle:
                for token in handle.read().split():
                    if token.startswith("state=") or token.startswith("level="):
                        key = "state=" if token.startswith("state=") else "level="
                        state = token[len(key):]
                        parsed += 1
                        break
        except OSError:
            state = "unreadable"
        if state.startswith("fail") or state == "unparsed":
            failed += 1
        emit("status_%s" % name, state)
    emit("status_parsed", parsed)
    emit("status_failed", failed)
    logs = 0
    for path in glob.glob("/run/cang/*.log"):
        try:
            with open(path, errors="replace") as handle:
                text = handle.read()
        except OSError:
            continue
        for needle in ("failed to bind", "bind mount failed", "refusing"):
            if needle in text:
                logs += 1
                emit("bind_failure_text", needle)
                break
    emit("bind_failures", logs)


def mode_compose():
    rows = mounts()
    for target, key in (("/workspace", "ws_mount"), ("/nix", "nix_mount"),
                        ("/run", "run_mount"), ("/tmp", "tmp_mount")):
        hit = None
        for row in rows:
            if row[1] == target:
                hit = row
        show_mount(key, hit)
    emit("ws_fstype", (dict((r[1], r[2]) for r in rows)).get("/workspace", "absent"))
    emit("nix_fstype", (dict((r[1], r[2]) for r in rows)).get("/nix", "absent"))
    emit("run_fstype", stat_f("/run")[0])
    emit("tmp_fstype", stat_f("/tmp")[0])
    home = os.environ.get("HOME", "/root")
    emit("home", home)
    show_mount("cargo_mount", enclosing_mount(os.path.join(home, ".cargo"), rows)
               if os.path.isdir(os.path.join(home, ".cargo")) else None)
    emit("cargo_present", 1 if os.path.isdir(os.path.join(home, ".cargo")) else 0)

    # /etc: written by the guest, on the upper, as a real directory
    # (notes/03 §1.2, tickets/02 Q9).
    emit("etc_is_symlink", 1 if os.path.islink("/etc") else 0)
    emit("etc_is_dir", 1 if os.path.isdir("/etc") and not os.path.islink("/etc") else 0)
    present = 0
    for name in ("hostname", "hosts", "resolv.conf", "passwd", "group"):
        if os.path.exists(os.path.join("/etc", name)):
            present += 1
    emit("etc_files_present", present)
    probe_etc = "/etc/cang-probe-%d" % os.getpid()
    try:
        with open(probe_etc, "w") as handle:
            handle.write("probe\n")
        emit("etc_write_ok", 1)
        lower_copy = os.path.join(root_shape().get("lower") or "/lower", "etc",
                                  os.path.basename(probe_etc))
        emit("etc_write_absent_from_lower", 1 if not os.path.exists(lower_copy) else 0)
        os.unlink(probe_etc)
    except OSError as exc:
        emit("etc_write_ok", 0)
        emit("etc_write_errno", str(exc))

    # /workspace really is writable storage, not an empty directory.
    try:
        path = "/workspace/cang-probe-%d" % os.getpid()
        with open(path, "w") as handle:
            handle.write("probe\n")
        with open(path) as handle:
            ok = handle.read().strip() == "probe"
        os.unlink(path)
        emit("ws_rw", 1 if ok else 0)
    except OSError as exc:
        emit("ws_rw", 0)
        emit("ws_rw_errno", str(exc))

    try:
        emit("nix_entries", len(os.listdir("/nix/store")))
    except OSError:
        emit("nix_entries", -1)

    # Every mount that is still a virtio-fs share inside the new root: the
    # re-exposed rendezvous share (and the bind mounts made from it). The
    # bootstrap root itself is unreachable after the pivot, so a share at all
    # here is the init's re-exposure step.
    shares = ["%s|%s" % (row[1], row[2]) for row in rows
              if row[1] != "/" and row[2] in SHARE_FSTYPES]
    emit("share_mount_count", len(shares))
    emit("share_mounts", ";".join(shares) or "none")

    show_statuses()
    entries, links, dirs = walk()
    emit("walk_entries", entries)
    emit("walk_links", links)
    emit("walk_dir_count", len(dirs))
    emit("walk_dirs", ",".join(dirs))


def mode_compare():
    # The shape, so a comparison boot says which shape it was: the walk
    # alone leaves the scorer reading a field this mode never emitted.
    fstype, _, _ = stat_f("/")
    emit("root_fstype", fstype)
    """Only the walk: the A/B between two boots, nothing else."""
    start = time.monotonic()
    entries, links, dirs = walk()
    emit("walk_ms", round((time.monotonic() - start) * 1000.0, 2))
    emit("walk_entries", entries)
    emit("walk_links", links)
    emit("walk_dir_count", len(dirs))
    emit("walk_dirs", ",".join(dirs))


def largest_lower_file(limit=200000):
    """The biggest regular file in the lower: a copy-up costs its bytes."""
    shape = root_shape()
    base = shape.get("lower") or "/lower"
    best = ("", -1)
    seen = 0
    stack = [base]
    while stack and seen < limit:
        current = stack.pop()
        try:
            with os.scandir(current) as listing:
                for entry in listing:
                    seen += 1
                    try:
                        if entry.is_dir(follow_symlinks=False):
                            stack.append(entry.path)
                            continue
                        if entry.is_file(follow_symlinks=False):
                            size = entry.stat(follow_symlinks=False).st_size
                            if size > best[1]:
                                best = (entry.path, size)
                    except OSError:
                        continue
        except OSError:
            continue
    return best, seen


def mode_copyup():
    shape = root_shape()
    lower = shape.get("lower") or "/lower"
    before_df = run(["btrfs", "filesystem", "df", lower])[1].strip()
    emit("lower_df_before", one_line(before_df))
    (path, size), seen = largest_lower_file()
    emit("lower_scanned", seen)
    emit("lower_big_path", path or "absent")
    emit("lower_big_bytes", size)

    if path:
        merged = "/" + os.path.relpath(path, lower)
        shmem = meminfo_kb("Shmem")
        start = time.monotonic()
        try:
            with open(merged, "r+b") as handle:
                first = handle.read(1)
                handle.seek(0)
                handle.write(bytes([first[0] ^ 0x01]) if first else b"x")
                handle.flush()
                os.fsync(handle.fileno())
            emit("copyup_ms", round((time.monotonic() - start) * 1000.0, 2))
            emit("copyup_bytes", os.stat(merged).st_size)
            emit("copyup_size_matches", 1 if os.stat(merged).st_size == size else 0)
        except OSError as exc:
            emit("copyup_errno", "%s(%s)" % (getattr(exc, "errno", "?"), exc.strerror))
            emit("copyup_ms", -1)
            emit("copyup_bytes", -1)
            emit("copyup_size_matches", 0)
        emit("copyup_shmem_delta_kb", meminfo_kb("Shmem") - shmem if shmem >= 0 else -1)
        # A chmod is the same full copy: metacopy is off at the pin (notes/07 §5).
        start = time.monotonic()
        try:
            os.chmod(merged, 0o640)
            emit("chmod_ms", round((time.monotonic() - start) * 1000.0, 2))
        except OSError:
            emit("chmod_ms", -1)

    # A write into the lower itself must be refused by the read-only image.
    try:
        target = os.path.join(lower, "cang-probe-write")
        with open(target, "w") as handle:
            handle.write("x")
        os.unlink(target)
        emit("lower_write_errno", "none")
    except OSError as exc:
        emit("lower_write_errno", "%s(%s)" % (getattr(exc, "errno", "?"), exc.strerror))

    # The cap: fill the upper with 1 MiB writes until it refuses (notes/07 §6).
    oom_before = vmstat("oom_kill")
    start = time.monotonic()
    written = 0
    errno_text = "none"
    try:
        os.makedirs("/cang-probe-cap", exist_ok=True)
        payload = b"z" * (1024 * 1024)
        path = "/cang-probe-cap/fill"
        with open(path, "wb") as handle:
            while written < 4 * 1024 * 1024 * 1024:
                handle.write(payload)
                written += len(payload)
        emit("cap_fill_completed", 1)
    except OSError as exc:
        emit("cap_fill_completed", 0)
        errno_text = "%s(%s)" % (getattr(exc, "errno", "?"), exc.strerror)
    emit("cap_write_bytes", written)
    emit("cap_errno", errno_text)
    emit("cap_ms", round((time.monotonic() - start) * 1000.0, 2))
    emit("cap_oom_kill_delta", (vmstat("oom_kill") - oom_before) if oom_before >= 0 else -1)
    fstype, total, free = stat_f("/")
    emit("cap_root_total_bytes", total)
    emit("cap_root_free_bytes", free)
    emit("cap_root_used_pct", (100 * (total - free) // total) if total > 0 else -1)
    # Recoverable in place: delete and write again.
    try:
        os.unlink("/cang-probe-cap/fill")
        with open("/cang-probe-cap/again", "wb") as handle:
            handle.write(b"a" * (1024 * 1024))
        emit("cap_recover", 1)
        os.unlink("/cang-probe-cap/again")
    except OSError as exc:
        emit("cap_recover", 0)
        emit("cap_recover_errno", str(exc))
    emit("lower_df_after", one_line(run(["btrfs", "filesystem", "df", lower])[1].strip()))
    emit("lower_df_unchanged",
         1 if one_line(before_df) == one_line(run(["btrfs", "filesystem", "df", lower])[1].strip())
         else 0)


def one_line(text):
    return "|".join(part.strip() for part in (text or "").splitlines() if part.strip())


SELFCHECK_MOUNTS = """\
/dev/vdb /lower btrfs ro,relatime,discard=async,space_cache=v2 0 0
tmpfs /scratch tmpfs rw,nosuid,nodev,size=1048576k,mode=755 0 0
overlay / overlay rw,relatime,lowerdir=/lower,upperdir=/scratch/upper,workdir=/scratch/work,uuid=on 0 0
/dev/vdb /mnt/x btrfs ro,relatime 0 0
virtiofs /cang-share virtiofs rw,relatime 0 0
"""


def selfcheck():
    """Offline: the parsers the arms depend on, on a synthetic mount table."""
    fails = 0
    oks = 0

    def want(name, got, expected):
        nonlocal fails, oks
        if got == expected:
            oks += 1
        else:
            fails += 1
            sys.stderr.write("SELFCHECK FAIL %s: %r != %r\n" % (name, got, expected))

    rows = parse_mounts(SELFCHECK_MOUNTS)
    want("row count", len(rows), 5)
    root = [r for r in rows if r[1] == "/"][0]
    want("root fstype", root[2], "overlay")
    want("lowerdir", option(root[3], "lowerdir"), "/lower")
    want("upperdir", option(root[3], "upperdir"), "/scratch/upper")
    want("workdir", option(root[3], "workdir"), "/scratch/work")
    want("missing option", option(root[3], "userxattr"), "")
    lower_mount = enclosing_mount("/lower", rows)
    want("lower mount target", lower_mount[1], "/lower")
    want("lower mount source", lower_mount[0], "/dev/vdb")
    upper_mount = enclosing_mount("/scratch/upper", rows)
    want("upper mount target", upper_mount[1], "/scratch")
    want("upper mount fstype", upper_mount[2], "tmpfs")
    want("work on the same mount",
         enclosing_mount("/scratch/work", rows)[1], "/scratch")
    want("nested path resolves to the innermost mount",
         enclosing_mount("/mnt/x/a/b", rows)[1], "/mnt/x")
    # `/` contains every path, so the enclosing mount of an otherwise unmounted
    # path is the root mount itself - not None. That is the resolution the boot
    # arm relies on when it walks a lowerdir back to its mount.
    want("unmounted path resolves to /", enclosing_mount("/nowhere", rows)[1], "/")
    want("size option", option(upper_mount[3], "size"), "1048576k")
    want("size in MiB", kib_to_mib(option(upper_mount[3], "size")), 1024)
    want("size without suffix", kib_to_mib("1048576"), 1)
    want("absent size", kib_to_mib(""), -1)
    want("share mounts",
         [r[1] for r in rows if r[1] != "/" and r[2] in SHARE_FSTYPES],
         ["/cang-share"])
    want("one line", one_line("a b\nc d\n\n"), "a b|c d")
    want("escaped space",
         parse_mounts("/dev/x /a\\040b btrfs ro 0 0")[0][1], "/a b")
    stdout = "\n".join(["SELFCHECK ok=%d fail=%d" % (oks, fails)])
    sys.stdout.write(stdout + "\n")
    return 1 if fails else 0


def main():
    mode = "boot"
    argv = sys.argv[1:]
    while argv:
        head = argv.pop(0)
        if head == "--mode":
            mode = argv.pop(0) if argv else "boot"
        elif head == "--selfcheck":
            return selfcheck()
        elif head in ("-h", "--help"):
            sys.stderr.write(__doc__)
            return 0
        else:
            sys.stderr.write("unknown argument: %s\n" % head)
            return 2
    emit("probe_start", mode)
    emit("probe_pid", os.getpid())
    try:
        {"boot": mode_boot, "compose": mode_compose, "compare": mode_compare,
         "copyup": mode_copyup}[mode]()
    except Exception as exc:                      # a probe bug is not a pass
        emit("probe_error", "%s: %s" % (type(exc).__name__, exc))
    emit("probe_done", 1)
    sys.stdout.write("\n".join(OUT) + "\n")
    sys.stdout.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())
