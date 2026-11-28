#!/usr/bin/env python3
"""Compare one root tree served two ways inside a single guest.

Arm `root` reads the tree with the launched root filesystem (virtio-fs);
arm `blk` reads the same bytes from a btrfs image on a virtio-blk disk,
mounted at /mnt/cang-proto. The two arms are the SAME tree, so any difference
is the transport. Every workload alternates the arms within an iteration so a
warming cache hits both alike.

The point of the comparison: each cang task boots a fresh guest, so every
lookup below is cold on a new VM. It prints `RESULT key=value` lines only, so
the host can score the console without reading the guest's disk.
"""

import os
import sys
import time

# The image's own root entries. `home`, `root` and `tmp` are deliberately out:
# in the guest they hold the launch's bind mounts (so a walk there would measure
# shares and tmpfs, not the root tree), and the arms' copies of them are empty.
FARM_DIRS = [
    "bin", "lib", "libexec", "share", "etc", "include", "sbin", "usr",
    "dri", "nix-support", "resource-root", "var", "models",
]
ARMS = [("root", "/"), ("blk", "/mnt/cang-proto")]
REPEATS = 3
EXECS = 60
SMALL_WRITES = 200
BIG_WRITES = 40
BIG_BYTES = 64 * 1024

out = []


def emit(key, value):
    out.append("RESULT %s=%s" % (key, value))


def timed(fn):
    start = time.monotonic()
    value = fn()
    return (time.monotonic() - start) * 1000.0, value


def farm_paths(base):
    return [os.path.join(base, d) for d in FARM_DIRS
            if os.path.lexists(os.path.join(base, d))]


def walk(base, do_lstat, do_readlink):
    entries = 0
    links = 0
    for top in farm_paths(base):
        stack = [top]
        while stack:
            current = stack.pop()
            try:
                with os.scandir(current) as it:
                    for entry in it:
                        entries += 1
                        if do_lstat:
                            try:
                                entry.stat(follow_symlinks=False)
                            except OSError:
                                pass
                        if do_readlink:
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
                pass
    return entries, links


def bin_names(base):
    """The names a PATH resolution would probe, read once per arm."""
    names = []
    try:
        with os.scandir(os.path.join(base, "bin")) as it:
            for entry in it:
                names.append(entry.name)
    except OSError:
        return []
    return sorted(names)[:200]


def stat_names(base, names):
    ok = 0
    for name in names:
        try:
            os.stat(os.path.join(base, "bin", name))
            ok += 1
        except OSError:
            pass
    return ok


def spawns(base, exe):
    done = 0
    for _ in range(EXECS):
        try:
            pid = os.posix_spawn(os.path.join(base, exe), ["x", "-c", ":"],
                                 dict(os.environ))
            os.waitpid(pid, 0)
            done += 1
        except OSError:
            try:
                pid = os.posix_spawn(os.path.join(base, exe), ["x"],
                                     dict(os.environ))
                os.waitpid(pid, 0)
                done += 1
            except OSError:
                pass
    return done


def small_writes(base):
    root = os.path.join(base, "var", "probe-small")
    os.makedirs(root, exist_ok=True)
    payload = b"x" * 4096
    count = 0
    for index in range(SMALL_WRITES):
        path = os.path.join(root, "f%04d" % index)
        with open(path, "wb") as handle:
            handle.write(payload)
            handle.flush()
            os.fsync(handle.fileno())
        count += 1
    for index in range(SMALL_WRITES):
        os.unlink(os.path.join(root, "f%04d" % index))
    try:
        os.rmdir(root)
    except OSError:
        pass
    return count


def big_writes(base):
    root = os.path.join(base, "var", "probe-big")
    os.makedirs(root, exist_ok=True)
    payload = b"y" * BIG_BYTES
    count = 0
    for index in range(BIG_WRITES):
        path = os.path.join(root, "b%03d" % index)
        with open(path, "wb") as handle:
            handle.write(payload)
            handle.flush()
            os.fsync(handle.fileno())
        with open(path, "rb") as handle:
            handle.read()
        count += 1
    for index in range(BIG_WRITES):
        os.unlink(os.path.join(root, "b%03d" % index))
    try:
        os.rmdir(root)
    except OSError:
        pass
    return count


def proof():
    """Where each arm's bytes actually come from: the mount table, verbatim."""
    try:
        with open("/proc/mounts") as handle:
            for line in handle:
                fields = line.split()
                if len(fields) >= 3 and fields[1] in ("/", "/mnt/cang-proto"):
                    key = "dir_mount" if fields[1] == "/" else "dir_mount_blk"
                    emit(key, "%s|%s" % (fields[0], fields[2]))
    except OSError:
        pass
    for label, base in ARMS:
        try:
            emit("dir_blocks_%s" % label, int(os.statvfs(base).f_bsize))
        except OSError:
            emit("dir_blocks_%s" % label, "unavailable")



STORE = "/nix/store"


def store_walk(do_lstat, collect):
    """The store's own tree: what a root holds if the store comes with it."""
    entries = 0
    stack = [STORE]
    picked = []
    while stack:
        current = stack.pop()
        try:
            with os.scandir(current) as it:
                for entry in it:
                    entries += 1
                    if do_lstat:
                        try:
                            entry.stat(follow_symlinks=False)
                        except OSError:
                            pass
                    if collect[0] and entry.is_file(follow_symlinks=False):
                        try:
                            if entry.stat(follow_symlinks=False).st_size >= 1024 * 1024:
                                picked.append(entry.path)
                                if len(picked) >= 400:
                                    collect[0] = False
                        except OSError:
                            pass
                    try:
                        if entry.is_dir(follow_symlinks=False):
                            stack.append(entry.path)
                    except OSError:
                        pass
        except OSError:
            pass
    return entries, picked


def store_read(paths):
    """Read the same files in both boots: the pick is sorted, then capped."""
    total = 0
    for path in sorted(paths)[:20]:
        try:
            with open(path, "rb") as handle:
                while True:
                    chunk = handle.read(64 * 1024)
                    if not chunk:
                        break
                    total += len(chunk)
        except OSError:
            pass
    return total


def main():
    emit("probe_pid", os.getpid())
    for arm, base in ARMS:
        if not os.path.isdir(base):
            emit("arm_%s_missing" % arm, "1")
    proof()

    for arm, base in ARMS:
        emit("arm_%s_dirs" % arm, len(farm_paths(base)))

    names = {}
    for arm, base in ARMS:
        names[arm] = bin_names(base)
        emit("arm_%s_names" % arm, len(names[arm]))

    for repeat in range(REPEATS):
        order = ARMS if repeat % 2 == 0 else list(reversed(ARMS))
        for arm, base in order:
            tag = "r%d_%s" % (repeat, arm)
            ms, value = timed(lambda b=base: walk(b, True, True))
            emit("walk_%s_ms" % tag, round(ms, 2))
            emit("walk_%s_entries" % tag, value[0])
            emit("walk_%s_links" % tag, value[1])

            ms, value = timed(lambda b=base: stat_names(b, names[arm]))
            emit("stat_%s_ms" % tag, round(ms, 2))
            emit("stat_%s_ok" % tag, value)

            ms, value = timed(lambda b=base: spawns(b, "bin/sh"))
            emit("execsh_%s_ms" % tag, round(ms, 2))
            emit("execsh_%s_ok" % tag, value)

            ms, value = timed(lambda b=base: small_writes(b))
            emit("wsml_%s_ms" % tag, round(ms, 2))
            emit("wsml_%s_ok" % tag, value)

            ms, value = timed(lambda b=base: big_writes(b))
            emit("wbig_%s_ms" % tag, round(ms, 2))
            emit("wbig_%s_ok" % tag, value)

    if os.path.isdir(STORE):
        collect = [True]
        ms, walked = timed(lambda: store_walk(True, collect))
        emit("store_walk_ms", round(ms, 2))
        emit("store_walk_entries", walked[0])
        emit("store_walk_picked", len(walked[1]))
        emit("store_read_files", min(20, len(walked[1])))
        picked = walked[1]
        ms, bytes_read = timed(lambda: store_read(picked))
        emit("store_read_ms", round(ms, 2))
        emit("store_read_bytes", bytes_read)
        ms, bytes_read = timed(lambda: store_read(picked))
        emit("store_read2_ms", round(ms, 2))
        emit("store_read2_bytes", bytes_read)

    emit("probe_done", 1)
    sys.stdout.write("\n".join(out) + "\n")
    sys.stdout.flush()


if __name__ == "__main__":
    main()
