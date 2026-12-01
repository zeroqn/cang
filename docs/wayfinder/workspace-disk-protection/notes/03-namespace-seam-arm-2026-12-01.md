# The namespace seam, armed on the charting host
2026-12-01, host `dev` (uid 1000, gid 993; `/etc/subuid` and `/etc/subgid` both
`dev:165536:65536`). Binary: `nix build .#cang` from this worktree, `cang 0.27.0`.
Script: `notes/arm-namespace-seam.sh` (this note records its output).

## What this arm is, and what it is not

It runs the **child** cang's parent builds - `<cang> internal workspace-disk-op
prepare <dir> <bytes>` - inside the keep-id namespace, because a workspace disk is
only ever prepared by a launch, and a launch needs an image and a VM (that is
`07`'s arm). The child's argv is pinned to cang's own by the unit test
`the_child_is_wrapped_in_the_same_keep_id_namespace_the_vm_steps_use`, which
compares `op_command`'s arguments with `KeepIdLauncher::namespace_args()`; this
script only mirrors `keep_id_ranges` for the ids above, so the two cannot drift
apart silently.

## Output

```
== 0. the ids this machine maps
   host uid/gid: 1000/993, subuid: 165536:65536
   uid inside the namespace: 0

== A1. the child creates the disk
workspace-disk created 268435456
   child exit: 0

== A2. what landed on the host
   /tmp/wd-arm.uFHDk4/proj/work uid=165536 gid=165536 mode=755 size=4096
   /tmp/wd-arm.uFHDk4/proj/work/workspace.raw uid=165536 gid=165536 mode=644 size=268435456
   filesystem: btrfs

== A3. the caller cannot write inside the directory
   create inside: touch: cannot touch '/tmp/wd-arm.uFHDk4/proj/work/x': Permission denied

== A4. rm -rf of the tree above it
   rm: cannot remove '/tmp/wd-arm.uFHDk4/proj/work/workspace.raw': Permission denied
   rm -rf exit: 1
   in-namespace: the image is still there

== A5. a second run reuses it
workspace-disk reused 268435456
   child exit: 0

== B1. control: a format that fails leaves the directory empty
   cang internal: failed to format new cang workspace disk '/tmp/wd-arm.uFHDk4/failed/work/workspace.raw' as btrfs: mkfs.btrfs failed for '/tmp/wd-arm.uFHDk4/failed/work/workspace.raw': ERROR: '/tmp/wd-arm.uFHDk4/failed/work/workspace.raw' is too small to make a usable filesystem
   ERROR: minimum size for each btrfs device is 114294784
   directory state: 0 entries, owner 165536

== B2. control: an empty directory is removable
   rm -rf exit: 0  (survives: no)

== C. reclaim (the documented escape hatch)
   reclaimed: yes
```

## What it establishes

- **A1/A2**: the operation, run as the id the namespace maps, creates the directory
  and the image both owned by `165536:165536` - the caller's first subordinate id,
  which is uid 0 inside cang's namespace. The image is a real btrfs filesystem.
  Neither `mkdir` nor `chown` appears anywhere in the seam: the ownership is a
  consequence of *who ran the code*.
- **A3**: the caller cannot create an entry inside the directory (`EACCES`), which
  is what makes `rm` of anything inside it impossible.
- **A4**: `rm -rf` of the tree above it exits **1**, with `Permission denied` on the
  image, and the image is still there when checked from inside the namespace (a
  caller-side `test -e` would answer `false` for a file it cannot reach - the trap
  the effort's standing preferences name).
- **A5**: the second run reuses the disk and reports `reused`, so the seam's result
  line is exercised on both branches.
- **B1/B2, the control**: a `mkfs` that fails removes the image and leaves the
  directory **empty**, and an empty directory is removable (`rm -rf` exits 0). That
  is ticket `02`'s hole, measured rather than argued: the protection is a
  non-empty directory, and the only way cang leaves one empty is the failed-format
  cleanup.
- **C**: `podman unshare rm -rf` reclaims everything - the escape hatch the map
  documents, not a defect.

## Limits

- No VM was launched, and no launch path was exercised end to end; the parent's
  exec is covered by the argv pin plus the result-line unit tests.
- `mkfs.btrfs` refuses anything below 114294784 bytes, so the arm's failure control
  needs no injection: 32 MiB is genuinely too small.
- The directory mode is cang's choice (`0755`, `UNIT_DIR_MODE`); ticket `02` owns
  whether that stays.

## Arm 2: the real CLI, end to end (recorded after the child arm)

The child arm above is the child; this one is the whole thing. `cang` was given a
directory that did not exist and a launch that stops before any interactive mount:

```
root=$(mktemp -d /tmp/wd-live.XXXXXX); cd "$root"
$CANG --workspace-disk work --workspace-size 256M -- true
```

What the parent did (no `mkdir`, no `chown` anywhere in cang):

```
drwxr-xr-x  2 165536 165536       4096  work
-rw-r--r--  1 165536 165536  268435456  work/workspace.raw
work                 uid=165536 gid=165536 mode=755
work/workspace.raw   uid=165536 gid=165536 mode=644 size=268435456
```

then, from the same shell:

```
$ rm -rf "$root"
rm: cannot remove '/tmp/wd-live.Ns5vsf/work/workspace.raw': Permission denied
rm -rf exit: 1
```

The launch itself failed **after** the disk was prepared, for a reason of the arm's
own making: 256 MiB is smaller than the magic-context store the guest seeds into a
new image, so `cang-guest-init` reported `cp: error writing
'/workspace/cargo/magic-context/...': No space left on device` and the supervisor
gave up at `vm-worker-exited-before-ready`. The disk was already on the host, owned
by the mapping, which is what this arm is about; a launch that completes is `07`'s.

The same run also shows the refusal path against a directory that exists and is
not cang's: `cang --workspace-disk /tmp/x` (a directory owned by uid 1000) ends in

```
cang: failed to prepare the cang workspace disk: ... workspace disk directory
'/tmp/x' is owned by uid 1000 and cang is writing as uid 0; hand it over with
`podman unshare chown -R 1:1 /tmp/x` and launch again, or name a directory that
does not exist yet and cang will create it
```

which is the message ticket `06` inherits, with both ids named.
