# Keep-id namespace rootfs / overlay / btrfs probe

**Date:** 2026-12-27
**Ticket:** Can cang extract an OCI rootfs and compose the host path in its
keep-id namespace without Buildah?
**Type:** throwaway prototype, scratch only; no production code changed.
**Scratch path:** `/home/dev/disp/.wf-keep-id-probe-20261227` (created on the
host btrfs mount, cleaned inside the namespace after the probe; no longer
exists). Raw logs: `02-keep-id-rootfs-probe.inside.log` and
`02-keep-id-rootfs-probe.outside.log`.

## Assumption and falsifier

Assumption: an extracted rootfs owned by cang's keep-id namespace supports the
required whiteout, ownership, btrfs snapshot, and host `/nix` overlay
operations without Buildah's storage namespace.

Falsifier: any required arm fails without Buildah-specific storage. The arms
below are all OK; the gate passes for the kernel operations tested. The final
extractor still has to implement the OCI whiteout/xattr rules.

## Method

Ran the exact namespace shape from
`crates/cang/src/runtime/session/supervisor/identity.rs:118-137` on the
charting host (`uid=1000(dev)`, `gid=993(dev)`, `/etc/subuid` and
`/etc/subgid` `dev:165536:65536`):

```text
unshare --user --mount --fork --kill-child --propagation private   --map-users 0:165536:1000 --map-users 1000:1000:1   --map-users 1001:166536:64536   --map-groups 0:165536:993 --map-groups 993:993:1   --map-groups 994:166529:64543   --setuid 0 --setgid 0 --keep-caps -- bash probe inside <root>
```

The host's `/home` is ext4; `/home/dev/disp` is the btrfs mount
(`user_subvol_rm_allowed`, `space_cache=v2`). The probe created btrfs
subvolumes under a temporary directory there. It used GNU tar for a layer-like
archive and shell commands for the whiteout/opaque translation. It did not use
Buildah, and it did not use a production cang binary.

## Arm results

| Arm | Result | Raw read-out |
|---|---|---|
| Namespace identity and capabilities | **OK** | Inside: `uid=0(root) gid=0(root)`; maps `0 165536 1000`, `1000 1000 1`, `1001 166536 64536` (gid equivalent); `CapEff=000001ffffffffff`. |
| btrfs subvolume create | **OK** | `btrfs subvolume create` on three directories returned `rc=0`. |
| Whiteout char device `0:0` | **OK** | `mknod hidden c 0 0` returned `rc=0`; `stat` showed character special `0:0`. |
| Arbitrary device node | **Expected refusal** | `mknod null c 1 3` failed `Operation not permitted` (`rc=1`). The extractor must skip non-fifo special files in userns, as Kiri does. |
| FIFO | **OK** | `mkfifo` returned `rc=0`; visible in overlay. |
| xattrs: `user.*` and file capability | **OK** | `setfattr user.demo=value` `rc=0`; `setcap cap_net_bind_service=ep` `rc=0`; `getfattr` and `getcap` read both. |
| `trusted.overlay.opaque` | **Expected refusal** | `setfattr trusted.overlay.opaque=y` failed `Operation not permitted` (`rc=1`). Use `user.overlay.opaque` with the overlay's `userxattr` option. |
| `user.overlay.opaque` | **OK** | `setfattr user.overlay.opaque=y` `rc=0`; `getfattr` showed it. |
| Ownership rewrite ids | **OK** | Inside `chown 0:0`, `1:1`, `1000:1000`, and `0:30000` all returned `rc=0`. Outside: inner `0` -> host `165536:165536`; inner `1` -> host `165537:165537`; inner `1000` -> host `1000`; `/nix/store` gid `30000` -> host gid `195535`, mode `1775`. |
| GNU tar extraction | **OK for the tested entries** | Extracted regular file, symlink, hardlink, FIFO; numeric owner `0:0`; `user.demo="tar"`; `security.capability` and `getcap cap_net_bind_service=ep` preserved (`rc=0`). |
| btrfs snapshot / delete | **OK** | `btrfs subvolume snapshot source snapshot` `rc=0`; snapshot file owner inside `1:1`, outside `165537:165537`; `btrfs subvolume delete` `rc=0` (with a `WARNING: cannot read default subvolume id: Operation not permitted`; deletion still succeeded). |
| Overlay mount with `userxattr` | **OK** | `mount -t overlay overlay -o lowerdir=lower2:lower1,upperdir=upper,workdir=work,userxattr merged` `rc=0`. `merged/keep` showed `lower2`; `merged/hidden` (char `0:0` in lower2) was absent; `merged/dir` showed only `new` (`user.overlay.opaque=y` hid `old` and `old2`); `merged/fifo` was visible; `merged/devnode` was absent because mknod failed; write through `merged/written` landed in `upper/written`; `umount merged` `rc=0`. |
| Outside `rm -rf` control | **OK as expected** | Outside `rm -rf protected` (a subuid-owned directory with a child) failed with `Permission denied`, `rm_rc=1`, directory remained `165536:165536`. |
| Cleanup inside namespace | **OK** | `btrfs subvolume delete` and `rm -rf` inside the same keep-id namespace removed the scratch root; outside `ls` confirmed it absent. |

## What this proves and does not prove

Proven on this host: cang's keep-id namespace has the capabilities and id
mapping needed for rootfs ownership (`0:0`, `1:1`, `/nix/store` `0:30000`),
btrfs subvolume create/snapshot/delete, whiteout `0:0` nodes, FIFO creation,
`user.*` and `security.capability` xattrs, `user.overlay.opaque`, and an
overlay mount with `userxattr`. The host `/nix` overlay's current option
string already includes `userxattr` (`crates/cang/src/runtime/session/nix_overlay.rs:960-967`).

Not proven: a production layer extractor's exact OCI `.wh.` translation,
PAX `SCHILY.xattr` parsing, hardlink/symlink confinement, and ownership
normalization; those are ticket 06's implementation and tests. The probe used
GNU tar and shell commands, not the final Rust extractor. The probe did not
run cang's VM worker or libkrun, and it did not test a btrfs state root under
`$XDG_STATE_HOME` (the host's `/home` is ext4).

## Recommendation for the gate

**OK to proceed without Buildah's storage namespace.** Ticket 06 can design
extraction and the host path around cang's keep-id namespace, with these
required rules:

- translate `.wh..wh..opq` to `user.overlay.opaque=y` and whiteouts to char
  `0:0` nodes; filter `trusted.*` from image PAX xattrs;
- skip non-FIFO device entries when `mknod` returns `EPERM` in userns;
- run extraction, ownership rewrite, btrfs snapshot/delete, and overlay mount
  in the keep-id namespace;
- update the stale `buildah unshare` diagnostics in `nix_overlay.rs` and
  `task/mod.rs`.

No falsifier arm failed. The prototype is throwaway; do not ship its shell
script.
