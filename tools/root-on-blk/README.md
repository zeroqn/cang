# root-on-blk probe

Prices the one question a root-on-block pivot has to answer before anyone
rebuilds the launch composition: **what does a root tree cost on virtio-fs that
it would not cost on a btrfs image over virtio-blk?**

The trick is that nothing about the boot changes. `prepare-images.sh` builds a
btrfs image of the image's root entries (`tree.raw`, label `CANG_PROTO_TREE`),
`run-boot.sh` boots an ordinary cang guest (optionally with `--workspace-disk`,
which is what puts `/nix` on the block lower), the guest mounts that image at
`/mnt/cang-proto`, and `probe.py` measures the same workloads against both views
of the same bytes inside that one guest. Same host, same boot, same bytes, so
what is left is the transport.

```sh
camp=/home/dev/disp/rootblk-$(date -u +%Y%m%dT%H%M%SZ)
mkdir -p "$camp"
prepare-images.sh "$camp" <materialized image rootfs>
# blk store (/nix on the block lower):
run-boot.sh "$camp" blkstore WSIMG
# virtio-fs store (/nix on the host overlay):
run-boot.sh "$camp" vfstore
```

`run-boot.sh` needs `CANG_BIN` (a cang from this worktree: the arm needs the
`CANG_PROTO_EXTRA_DISK` seam in `runtime/session/mod.rs`), `CONTAINERS_STORAGE_CONF`
(a btrfs graphroot holding `localhost/cang:latest`) and is happiest inside
`nix develop` (podman, script(1), buildah, mkfs.btrfs). Every launch runs with
`--seccomp=off --landlock=off --root`: the arms are compared with each other,
not with the shipped confinement.

The tree image is a **prototype seam, not a product surface**. `CANG_PROTO_EXTRA_DISK`
adds one read-write block disk to the launch and nothing else reads it.

Measured numbers, the arm-by-arm table, and what this does not establish live in
the campaign's `NOTES.md` (2026-11-28: `/home/dev/disp/rootblk-20261128T041752Z`).
