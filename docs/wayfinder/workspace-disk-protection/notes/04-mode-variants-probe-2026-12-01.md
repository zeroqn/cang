# Mode variants, measured on the charting host
2026-12-01. Probe: `notes/probe-mode-variants.sh`. Every combination is created
**inside** the keep-id namespace, so the directory and image are owned by
`165536:165536` exactly as the seam creates them; the caller (uid 1000, gid 993) is
then measured against them from a plain shell.

## Output

```
== dir 700 / image 644
stat: cannot statx '/tmp/wd-modes.qEZ5t3/700-644/work/workspace.raw': Permission denied
stat: cannot statx '/tmp/wd-modes.qEZ5t3/700-644/work/workspace.raw': Permission denied
   modes: dir 700, image    owners: 165536:165536 / 
   caller ls dir:            EACCES
   caller stat image:        EACCES
   caller blkid (opens+r):   fails
   caller create inside:     EACCES
   in-ns image present:      OK
   caller rm -rf parent:     exit 1; image after: 268435456 (was 268435456)
   directory survives:       yes

== dir 700 / image 600
stat: cannot statx '/tmp/wd-modes.qEZ5t3/700-600/work/workspace.raw': Permission denied
stat: cannot statx '/tmp/wd-modes.qEZ5t3/700-600/work/workspace.raw': Permission denied
   modes: dir 700, image    owners: 165536:165536 / 
   caller ls dir:            EACCES
   caller stat image:        EACCES
   caller blkid (opens+r):   fails
   caller create inside:     EACCES
   in-ns image present:      OK
   caller rm -rf parent:     exit 1; image after: 268435456 (was 268435456)
   directory survives:       yes

== dir 750 / image 644
stat: cannot statx '/tmp/wd-modes.qEZ5t3/750-644/work/workspace.raw': Permission denied
stat: cannot statx '/tmp/wd-modes.qEZ5t3/750-644/work/workspace.raw': Permission denied
   modes: dir 750, image    owners: 165536:165536 / 
   caller ls dir:            EACCES
   caller stat image:        EACCES
   caller blkid (opens+r):   fails
   caller create inside:     EACCES
   in-ns image present:      OK
   caller rm -rf parent:     exit 1; image after: 268435456 (was 268435456)
   directory survives:       yes

== dir 750 / image 600
stat: cannot statx '/tmp/wd-modes.qEZ5t3/750-600/work/workspace.raw': Permission denied
stat: cannot statx '/tmp/wd-modes.qEZ5t3/750-600/work/workspace.raw': Permission denied
   modes: dir 750, image    owners: 165536:165536 / 
   caller ls dir:            EACCES
   caller stat image:        EACCES
   caller blkid (opens+r):   fails
   caller create inside:     EACCES
   in-ns image present:      OK
   caller rm -rf parent:     exit 1; image after: 268435456 (was 268435456)
   directory survives:       yes

== dir 755 / image 644
   modes: dir 755, image 644   owners: 165536:165536 / 165536:165536
   caller ls dir:            OK
   caller stat image:        OK (268435456 bytes)
   caller blkid (opens+r):   OK (btrfs)
   caller create inside:     EACCES
   in-ns image present:      OK
   caller rm -rf parent:     exit 1; image after: 268435456 (was 268435456)
   directory survives:       yes

== dir 755 / image 600
   modes: dir 755, image 600   owners: 165536:165536 / 165536:165536
   caller ls dir:            OK
   caller stat image:        OK (268435456 bytes)
   caller blkid (opens+r):   OK ()
   caller create inside:     EACCES
   in-ns image present:      OK
   caller rm -rf parent:     exit 1; image after: 268435456 (was 268435456)
   directory survives:       yes

== reclaim
   reclaimed: yes
```

## Reading it

| directory | image | caller `ls`/`stat` | caller `blkid` | create inside | `rm -rf` of the parent |
|---|---|---|---|---|---|
| 0700 | 0644 | `EACCES` | fails | `EACCES` | exit 1, survives |
| 0700 | 0600 | `EACCES` | fails | `EACCES` | exit 1, survives |
| 0750 | 0644 | `EACCES` | fails | `EACCES` | exit 1, survives |
| 0750 | 0600 | `EACCES` | fails | `EACCES` | exit 1, survives |
| **0755** | **0644** | OK, real size | **OK: btrfs** | `EACCES` | exit 1, survives |
| 0755 | 0600 | OK, real size | **OK, but empty** | `EACCES` | exit 1, survives |

Three things this settles:

1. **Protection does not depend on the mode.** Every row survives `rm -rf` of the
   parent with exit 1, because the caller never has write on the directory. The mode
   only decides what the caller may *read*.
2. **0750 is 0700 in disguise here**, and would be for any caller whose gid is not
   the mapping's: "other" bits are what apply, so it buys nothing over 0700 while
   looking more permissive.
3. **Image mode 0600 makes `blkid` lie.** At 0755/0600 `blkid` still exits 0 and
   prints nothing, which `probe_fs_type` reads as "no filesystem" - so a perfectly
   good image would be refused as "has filesystem type 'unknown', expected btrfs".
   At 0644 the same call answers `btrfs`. The file's mode buys no protection (the
   directory already gates content), so 0600 would only break a read-out.

The directory is where the protection lives, and the only mode that keeps cang's
in-process read-outs honest is the one that leaves the directory traversable and
the image readable.

## Confirmed through the real CLI, after the change

`cang --workspace-disk work --workspace-size 256M -- true` in a fresh directory,
with the modes now set explicitly in `cang-workspace-disk`:

```
work                 uid=165536 gid=165536 mode=755
work/workspace.raw   uid=165536 gid=165536 mode=644
rm -rf <root>              exit 1
podman unshare rm -rf      reclaimed
```
