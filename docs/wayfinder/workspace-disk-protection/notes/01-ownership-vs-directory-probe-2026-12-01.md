# Ownership vs. directory: what actually stops `rm`, probed on the charting host
2026-12-01, host `dev` (uid 1000), `/etc/subuid` + `/etc/subgid` = `dev:165536:65536`.
No `cang` user or group exists on this host (`getent passwd cang` / `getent group
cang` -> none), so "owned by `cang:cang`" had no id to resolve to at charting time.

## Why this probe exists

The originating request was "make the workspace disk owned by `cang:cang` so a
mistaken `rm` needs sudo". Ownership is not the permission `rm` consults, so the
probe measured the two candidates separately: file ownership, and directory
ownership.

## Commands and raw results

All under one throwaway directory; `podman unshare` supplies a userns whose inner
1 is outer 165536 (`podman unshare chown 1:1` therefore produces `165536:165536`).

### 1. File owned by the subuid, inside a user-owned directory

```
touch dirA/f && podman unshare chown 1:1 dirA/f
stat  -> 165536:165536 mode=644
echo x >> dirA/f   -> "Permission denied"      (rc=1)
rm -f  dirA/f      -> rc=0, file gone
```

**Ownership does not protect from deletion.** Only the parent directory does.

### 2. Directory owned by the subuid, mode 0700, one child inside

```
podman unshare chown 1:1 dirB; podman unshare chmod 700 dirB
podman unshare touch dirB/x
touch dirB/y   -> "Permission denied"            (rc=1)
rm -rf dirB    -> "rm: cannot remove 'dirB': Permission denied"  (rc=1), dir survives
```

### 3. The same directory, mode 0755

```
rm -rf foo     -> "rm: cannot remove 'foo/bar/xxx.raw': Permission denied" (rc=1)
                  bytes survive; `stat`/`ls` of the entry still work
```

0755 blocks the *unlink inside* (no `w` on the directory) while leaving the
directory traversable and listable. 0700 hides the directory's whole contents,
including from the owner of the process that is only a member of the parent.

### 4. `rm -rf foo` where `foo` is user-owned and `bar` (= the image's directory) is 165536:165536 mode 0700

```
rm -rf foo  -> "rm: cannot remove '.../foo/bar': Permission denied" (rc=1)
podman unshare test -e foo/bar/xxx.raw  -> present, intact
test -e foo/bar/xxx.raw (as the user)   -> false (EACCES), which is NOT "deleted"
```

A non-empty directory cannot be unlinked, and cannot be emptied without `w` on
itself, so the image survives even though every ancestor is user-owned. The user
also cannot *see* it: an existence check from the user's shell answers "gone"
while the bytes are intact - a diagnostic trap (see the map's ticket on
diagnostics).

### 5. An **empty** subuid-owned directory is not protected

```
bar 0700 165536:165536, empty -> rm -rf foo : rc=0, bar removed
```

`rmdir` of an empty directory needs only `w` on the parent. The protection is
"non-empty directory whose children the user cannot unlink"; anything that leaves
the directory empty (a `reset --force` that deletes before recreating, a
create-then-`mkfs` failure path) reopens the hole.

### 6. A directory cannot be renamed out, a file can

```
mv foo/bar stolen/   -> "Permission denied" (rename of a directory also needs
                        write on the directory itself, for its ".." entry)
```

A *file* would have moved (rename needs only `w` on both parents), which is
another reason the directory, not the file, is the unit.

### 7. The escape hatch exists and is cheap

```
podman unshare rm -rf dirB  -> rc=0, gone
```

Any user can re-enter the mapping, so this is an accident barrier, not a
boundary against the owner. Recorded as the limit in the map's Destination.

## What this implies for cang

- The protected unit is a directory cang owns from its keep-id namespace; a
  chown of the image file alone buys nothing (probe 1).
- cang's worker already runs as inner 0 = outer subuid
  (`crates/cang/src/runtime/session/supervisor/identity.rs`, `namespace_args` +
  `keep_id_ranges`), so a file or directory created in that namespace lands on
  the host owned by the subuid with no `chown` at all.
- Mode is a decision with a diagnostic price: 0755 keeps `stat`/`ls` working for
  the user and still blocks `rm`; 0700 hides everything.
