# Copy-up and the tmpfs cap: the live arm, 2026-11-29

Evidence for `tickets/09-copy-up-and-ram-arm`. Question: with the root as a
read-only btrfs image on virtio-blk composed as overlayfs over a per-guest tmpfs
upper, what do copy-up and the upper's `size=` cap actually cost a task?

Live, four boots in one guest shape. The fork has no overlay step yet
(`deps/libkrun/init/init-binary/src/fs.rs:152` is still the plain
`mount`-`MS_MOVE`-`chroot` pivot), so **the composition was done inside an
ordinary cang guest**, on top of the campaign's extra block disk
(`CANG_PROTO_EXTRA_DISK`, the `tools/root-on-blk` prototype seam). Nothing here
is a statement about the init sequence or the pivot - that is `tickets/01`'s arm.

## Recipe

Host, all under `/home/dev/disp/rootblk-20261128T041752Z/ovl/`:

- `prepare-ovl.sh` - builds `lower.raw` (1 GiB, label `CANG_OVL_LOWER`, btrfs,
  `buildah unshare mkfs.btrfs --rootdir=`): a copy of the campaign's `farm/`
  root entries (17 MB, 4 792 store symlinks) **plus** purpose-built fixtures
  - `/ovl/big1m` (1 MiB), `/ovl/big100m`, `/ovl/big100m-b` (100 MiB each,
    pseudo-random), `/ovl/many/` (1 000 files + subdir + neighbour),
    `/ovl/ren/{a,b}`, `/ovl/dirA/{f1,f2,sub/f3}`, `/ovl/hl/{x,y}` (one inode).
- `ovl-boot.sh` - one boot, same launch shape as `tools/root-on-blk/run-boot.sh`:
  `--mem 4 --root --seccomp=off --landlock=off --no-workspace-relay`, the fixture
  image via `CANG_PROTO_EXTRA_DISK`, `-v $camp/guest-ovl:/mnt/cang-ovl:ro`, guest
  command `python3 /mnt/cang-ovl/ovlprobe.py "$(blkid -L CANG_OVL_LOWER)"`.
- `ovlprobe.py` - all arms; every arm mounts its **own** overlay on its **own**
  upper/work directories under one shared tmpfs, so no arm inherits another's
  upper and nothing has to unmount a shared mount.
- `ovlprobe-cold.sh` + `ovlprobe-cold.py` - the same shape with `echo 3 >
  /proc/sys/vm/drop_caches` (guest) before **every** arm, so a copy-up starts
  with an empty guest page cache.

cang under test: `/nix/store/d6zdgva5ry88vvllbz2mkxn5rzkb1ayx-cang-0.26.3`
(`= $camp/result-cang`, the `proto/root-blk` build carrying
`CANG_PROTO_EXTRA_DISK`), image `localhost/cang:latest`, graphroot
`/home/dev/disp/cang-rel-0.26.1-nixlower/d4b01bc9/container-storage`.

Boots: `ovl1` (pilot, first fixture - one superseded sheet), `ovl2` and `ovl3`
(two replicates of the full probe on the final fixture), `ovl4` (cold-cache
reference arms, 3 reps each). Consoles:
`/home/dev/disp/rootblk-20261128T041752Z/logs/ovl-ovl{1,2,3,4}.console` (401, 494,
494 and 130 `RESULT` lines). `ovl1` is a pilot: it emitted every row up to the
cap's recovery line and then died on a probe bug (a `len()` of an `int`), fixed
before `ovl2`. `ovl2`-`ovl4` reached `probe_done=1`, and the two full probe boots
report `failures=none`.

## 1. The composition works, and `df /` is the cap

Identical in all boots (`ovl2` quoted):

| read-out | value |
|---|---|
| lower mount | `/dev/vdb btrfs ro,relatime,discard=async,noacl,space_cache=v2,subvolid=5,subvol=/` |
| upper/work tmpfs | `tmpfs tmpfs rw,relatime,size=1572864k,mode=755` (one mount, two subdirs) |
| overlay mount | `overlay overlay rw,relatime,lowerdir=/mnt/lower,upperdir=/scratch/upper/proof,workdir=/scratch/work/proof,uuid=on` |
| `stat -f /mnt/ovl/proof` | `Type: overlayfs`, `Blocks: Total: 393216` x 4096 = **1 610 612 736 B = the tmpfs `size=`** |
| `statvfs(/mnt/ovl/proof)` | total 1 610 612 736, free 1 610 612 736 |
| `df -h /mnt/ovl/proof` | `overlay 1.5G 0 1.5G 0% /mnt/ovl/proof` |
| write immediately after mount | ok, 0.58-0.88 ms, readback `hello`; free blocks 393216 -> 393215; **no remount step** |
| lower write attempt | `EROFS(30)` |
| `stat -f /` | `Type: fuse` - the guest root is still virtio-fs in this arm |
| `btrfs filesystem df` of the lower, before vs after every copy-up | byte-identical (`Data used=201.07MiB`, `Metadata used=3.53MiB`) |

The `uuid=on` in the mount line is `uuid=auto` upgrading itself on a fresh upper,
exactly as `notes/05` §2 predicted. Because `/` in the real design *is* this
mount, `df /` will report the tmpfs cap and its fill, not the image size
(`fs/overlayfs/super.c` `ovl_statfs` -> `mm/shmem.c:3838-3856`), and `statfs("/")`
reports `OVERLAYFS_SUPER_MAGIC` - which is what breaks the exit-code carrier
(`notes/03` §1.3a).

## 2. Copy-up: a full data copy, and its cost is the file's bytes

`Shmem` before/after is the upper's own accounting (`notes/05` §4: upper pages are
`NR_SHMEM`); `upper_blocks` and `upper_size` agree with it. Every row below is a
whole-file copy: **`metacopy` is off at this pin**
(`fs/overlayfs/params.c:41` + `CONFIG_OVERLAY_FS_METACOPY` unset,
`deps/libkrunfw/config-libkrunfw_x86_64-kvm-lto:2906`), so a `chmod`/`chown` copies
the data too, and `fs/overlayfs/copy_up.c:282` tries `vfs_clone_file_range`
first, which cannot succeed from btrfs to tmpfs - so it always falls into the
1 MiB-chunk copy loop (`copy_up.c:23`, `:298`).

`ovl4` = guest page cache dropped before each arm, image pages warm in the host's
page cache (what every guest after the first one sees). Medians of 3.

| scenario | wall time | Shmem growth | bytes into the upper |
|---|---|---|---|
| rewrite one byte of a **1 MiB** lower file | **2.6 ms** (2.45-2.69) | 928-976 kB | 1 048 576 |
| `chmod` a **1 MiB** lower file | **2.7 ms** (2.58-3.15) | 872-1 068 kB | 1 048 576 |
| rewrite one byte of a **100 MiB** lower file | **38.7 ms** (36.9-47.9) | 102 236 kB | 104 857 600 |
| `chmod` a **100 MiB** lower file | **37.1 ms** (36.4-40.9) | 102 236-102 416 kB | 104 857 600 |
| reference: plain read of the same 100 MiB from the ro lower | **20.4-27.7 ms** | - | - |
| reference: plain read of the same 1 MiB from the ro lower | **2.2-3.0 ms** | - | - |

So copy-up costs roughly *read the bytes + write the bytes* - ~2 ms fixed and
~0.2 ms/MiB here - and it is the same for a data write and for a metadata change.

That is with the image warm on the host. With the **host** page cache also cold
(the first guest after the image was written, i.e. the boot-order arms in
`ovl2`/`ovl3`), the same copies cost seconds:

| row (`ovl2`, `ovl3`) | wall time | note |
|---|---|---|
| cold 100 MiB, write copy-up | **3 159 / 1 712 ms** | first touch of that file in that boot |
| cold 100 MiB, `chmod` copy-up | **1 951 / 219 ms** | first touch of *its* file (`big100m-b`) |
| warm 100 MiB, write copy-up | 264 / 250 ms | file already read once by this boot |
| warm 100 MiB, `chmod` copy-up | 52 / 27 ms | likewise |
| 1 MiB write copy-up, 3 reps x 3 boots | 0.46-1.23 ms (median 0.61) | cache state makes no difference at this size |
| 1 MiB warm variant, 3 reps x 3 boots | 0.45-0.88 ms (median 0.56) | - |

**Which rows are page cache, not copy-up.** The milliseconds-to-seconds spread in
the 100 MiB rows is the *lower's* bytes, not the upper's: the guest reads them
from btrfs over virtio-blk, and the further down the ladder the bytes are (host
page cache of `lower.raw` -> guest btrfs -> the copy), the more it costs. The
upper's own share is the tmpfs write, which is cheap and constant. Concretely,
`ovl4` reads the same 100 MiB in 20-28 ms and copies it up in 37-39 ms, while
`ovl3` copied it up in 1 712 ms and read it back in 672 ms. Nothing here is
dominated by overlayfs bookkeeping: an unlink in a 1 000-entry directory is
sub-millisecond (§3).

The root tree's own shape matters more than any of this: the farm is 4 792
symlinks and 17 MB. A symlink copy-up is a symlink - touching a store symlink
through the merged view took **0.20-0.25 ms** and put 1 symlink and 1 directory
in the upper, 0 regular files (§7).

## 3. `unlink` inside a 1 002-entry lower directory: the directory is not copied

| arm | first unlink | second unlink (same dir, already in the upper) | new file in that dir | append to a neighbour |
|---|---|---|---|---|
| medians, `ovl1/2/3` | **0.61 / 0.65 / 0.61 ms** (rep 0) | 0.42-0.46 ms | 0.45-0.54 ms | 0.47-0.58 ms |
| later reps, same boots | 0.14-0.25 ms | - | - | - |

What lands in the upper: an **empty** `ovl/many/` directory plus one char 0/0
whiteout per removed name - `upper_big_rep0_whiteout_list=ovl/many/f0600:0:0,
ovl/many/f0500:0:0`, `upper_big_rep0_files=2` only because the arm also appended
to the neighbour. `upper_big_rep1_files=0`, `whiteouts=1`,
`upper_dir_entries=f0500`. The merged listing went 1002 -> 1001 and
`still_present=0`; no `c 0,0` entry is visible through the mount. **Overlayfs
creates the directory in the upper empty and whiteouts the name**, so a
1 000-entry directory costs one `mknod`+`link`, not 1 000 copies.

## 4. `rename`: over a lower file fine, of a lower directory `EXDEV` unless `redirect_dir=on`

| scenario | wall time (`ovl1/2/3`) | errno | upper contents |
|---|---|---|---|
| `mv` over an existing **lower file** (`ren/a` -> `ren/b`) | 0.31-0.38 ms | `-` | 1 file (1 024 B, md5 == the lower `a`'s), 1 whiteout `ovl/ren/a:0:0`, Shmem delta 0 |
| `mv` a **lower directory** (`dirA` -> `dirC`), default options | 0.04-0.10 ms | **`EXDEV(18)`** | empty upper |
| same with `-o redirect_dir=on` | 0.21-0.27 ms | `-` | 2 dirs (`dirC`, `dirC/sub`), 0 regular files |
| rename it back with `redirect_dir=on` | 0.01 ms | `-` | listing preserved |

With `redirect_dir=on` the moved directory stayed usable through the merge
(`f1` 4 096 B, `sub/f3` 4 096 B), and the directory's own files were **not**
copied (0 regular bytes in the upper) - overlayfs stored a redirect xattr and
found them in the lower. That is the default-`follow` fault `notes/05` §5b names,
reproduced: `EXDEV` at the pin's default (`CONFIG_OVERLAY_FS_REDIRECT_ALWAYS_FOLLOW=y`,
`…-kvm-lto:2903`; `fs/overlayfs/dir.c:1170-1173`).

## 5. Metadata change = whole-file copy (no metacopy)

| scenario | wall time | Shmem growth | upper |
|---|---|---|---|
| `chmod 0640` a 1 MiB lower file | 0.59-0.93 ms | +976 kB | 1 048 576 B |
| `chown 1234:1234` a 1 MiB lower file | 0.50-0.53 ms | +976 kB | 1 048 576 B |
| `chmod 0640` a 100 MiB lower file, warm | 27-52 ms | +102 072 kB | 104 857 600 B |
| `chown 1234:1234` a 100 MiB lower file (`ovl1`) | 89 ms | +102 148 kB | 104 857 600 B |
| `utime` a lower **symlink** (a store symlink) | 0.20-0.25 ms | 0 | 1 symlink + 1 dir |

`chmod` on a 100 MiB root file costs a full copy-up - in `ovl1` that was
**1 923 ms** the first time those bytes were touched. `metacopy=on` would have
made that a metadata-only update; it is off at this pin by config, so any code
that `chmod`s or `chown`s a large file in the image pays its size in RAM and
time. Nothing in the census (`notes/02` §3, 289 B written per task) does that, but
`/etc/{passwd,group}` rewrites, `systemd` tmpfiles-style `chown -R`, and package
managers do.

## 6. The cap: `ENOSPC` from `write(2)`, `SIGBUS` from a faulted `mmap`, no OOM

A second tmpfs, `mount -t tmpfs -o rw,mode=0755,size=64M tmpfs /captest`.
`MemTotal` = 4 015 984 kB (`--mem 4`), `Shmem` at probe start 0.

| read-out | value |
|---|---|
| `write(2)` 1 MiB at a time until it fails | **67 108 864 B written, then `ENOSPC(28)`** (all three boots); 15.7-48.7 ms total |
| `oom_kill` in `/proc/vmstat` across it | **0** |
| `Shmem` growth | +65 336-65 392 kB (= the whole cap) |
| `df -k /captest` after | `65536 65536 0 100%` |
| delete the file, write 1 MiB again | 1 048 576 B, no error - **the cap is recoverable in place** |
| `ftruncate` a file to 96 MiB on that mount | succeeds (`cap_mmap_ftruncate_size=100663296`) - sparse, not charged |
| fork, `mmap` it, fault one byte per 4 KiB page | pages fault to **66 060 288 B (63 MiB), then the child dies `SIGBUS`** (`cap_mmap_signaled=1`, `cap_mmap_signal=SIGBUS`) in both boots |
| parent (the guest) after the killed child | alive, `MemAvailable` 3 569 784-3 573 840 kB, `oom_kill` still 0, `df` still 100% |

Same cap as an **overlay's upper** (`size=64M` tmpfs, same composition):
a 100 MiB `write(2)` into the merged view stopped at **67 108 864 B with
`ENOSPC(28)`**; `df -k` of the merged mount reported `65536 65536 0 100%`; the
partial file is 67 108 864 B and readable; `unlink` freed it.

Everything in this stage matches the source audit in `notes/05` §4:
`shmem_inode_acct_blocks` returns `-ENOSPC` at the cap (`mm/shmem.c:223-255`), a
faulted page maps any error but `-ENOMEM`/`-EHWPOISON` to `VM_FAULT_SIGBUS`
(`mm/shmem.c:2777`, `include/linux/mm.h:4829-4836`), the inode/xattr budget is
separate, and `shmem_statfs` shows `f_blocks = max_blocks` (`mm/shmem.c:3838-3856`).
**The failure is a clean, local, recoverable disk-full - never an OOM kill** -
because `size=` makes the allocation accounting fail instead of letting shmem
eat the guest's RAM.

## 7. `fsync`, `st_ino`, hard links

- `fsync` on an upper file: **median 0.001 ms** (5 samples, worst 0.051 ms) -
  `noop_fsync` (`mm/shmem.c:5233`, `fs/libfs.c:1638-1642`). Control arms in the
  same guest: the same 4 KiB file on the **guest root (virtio-fs)** cost
  **3.5-5.4 ms** median, and on the raw tmpfs 0.001 ms.
- `st_ino` across a copy-up of a single-link file: **unchanged** (1 264 -> 1 264
  in both boots) and `ino_before_is_lower=1` - the merged inode keeps reporting
  the *lower's* number while the real upper inode is 189. So a tool keying on
  `st_ino` sees stability here; with `xino=off` (the pin:
  `CONFIG_OVERLAY_FS_XINO_AUTO` unset, `…-kvm-lto:2905`) numbers are per-layer,
  so upper and lower objects can still collide.
- A lower file with a **second link** is the exception: after copy-up `x` moved
  from the lower's inode 1271 to the upper's 76 while `y` stayed 1271, and
  `nlink` went `2/2 -> 1/2` - **`index=off` breaks the link** (one upper copy per
  name), and the merged inode number for that name changed. Anything that keys a
  cache on `st_ino` (build caches, `find -inum`) must not rely on either
  behaviour.

## 8. What this settles for the design

- The composition is a plain 3-mount sequence with one `size=` on one tmpfs, and
  it is usable the moment it is mounted: no post-composition remount, and the
  upper is invisible to the merged view.
- Copy-up is **whole-file, always** (no metacopy, no cross-fs clone), so the
  upper's RAM is `sum of the distinct lower files a task modifies`, and the time
  is `read those bytes + write them`. For a task that writes ~0.35 kB to the root
  (`notes/02` §3) that is nothing; for a package manager or a `chown -R` it is the
  size of the tree it touches.
- The cap fails as `ENOSPC`/`SIGBUS`, kills nobody, and is recoverable. `df /`
  reads the cap, so the failure is legible to the tool that caused it.
- `redirect_dir` is a real decision: without `on`, `rename(2)` of a lower
  directory is `EXDEV` (`tickets/02`'s question, answered live here).

## Limits

- **No pivot.** The overlay was mounted inside an ordinary guest; the guest root
  stayed virtio-fs. Nothing here tests the init's mount ordering, `MS_MOVE` of a
  composed root, the exit-code carrier, or `/run` (all `tickets/01`/`06`).
- **`--seccomp=off --landlock=off`** on every boot, like the arm it reuses. The
  guest-side mounts need nothing from cang's policy (`notes/04` §2), but the arm
  does not prove it under confinement.
- **The 100 MiB rows are not a stable cost.** The same copy measured 37 ms
  (`ovl4`, guest cache dropped, image warm on the host), 37-264 ms (`ovl2`/`ovl3`
  warm arms) and 219-3 159 ms (guest-cold, image-cold). Quote a range, not a
  number; the trustworthy statements are (a) it is the file's size, (b) at
  ≤1 MiB it is sub-millisecond to a few ms, (c) it is bounded by the transport's
  read speed for the image, which this campaign did not measure on its own
  (prior campaigns put blk store reads at 30-100 MB/s cold, ~5 GB/s warm).
- `Shmem` deltas are ±5 % of the file size (976 kB for a 1 024 kB file, 102 388 kB
  for 102 400 kB): `Shmem` is a whole-guest counter and other pages move during
  the arm. The `st_blocks`/file-size read-outs are the exact ones.
- The fixture is synthetic: a 1 000-entry directory, not the real root's tree
  shape, and a 100 MiB file, not one the image actually has. The real image's
  root entries (`farm/`) are 17 MB, so no copy-up a real task does comes near the
  100 MiB rows - they are there to price the mechanism.
- Nothing was measured with concurrent guests sharing the image (the design's own
  claim, `MAP.md` Notes). One guest at a time.
