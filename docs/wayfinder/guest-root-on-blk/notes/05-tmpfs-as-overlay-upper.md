# tmpfs as an overlayfs upper: the 7.3.6 source audit, 2026-11-29

Evidence for `tickets/08-tmpfs-overlay-upper`. Question: does the kernel line this
repo boots accept a **tmpfs upperdir** (plus workdir) for the read-only-image
overlay root, and what does mounting it cost?

**Verdict: yes.** tmpfs passes every probe `ovl_make_workdir()` makes, none of
which is close after the audit - no probe degrades the mount to `noxattr`, no
`userxattr` is required, and the only `-EINVAL` in the sequence is the
"remote upper" rule, which tmpfs does not trip. What tmpfs *does* change is where
the writable layer lives (guest RAM, `Shmem`), what happens when it fills
(`ENOSPC` on `write(2)`, `SIGBUS` on an mmap fault, never a filling disk), and
that `fsync(2)` is a no-op - so overlayfs's copy-up fsync is free.

## Sources

- Kernel tree: `linux-7.3.6.tar.xz` from
  `https://cdn.kernel.org/pub/linux/kernel/v7.x/linux-7.3.6.tar.xz`,
  sha256 `8183d475a76a0faffa92d6cd500af421f589dfd0300a0f1060bb875e11d45723`,
  extracted at `/home/dev/disp/rootblk-20261128T041752Z/kernel/linux-7.3.6`
  (NOT in the repo). Every `fs/...`, `mm/...`, `include/...`, `Documentation/...`
  path below is relative to that tree.
- The pin: `deps/libkrunfw/Makefile:1` `KERNEL_VERSION = linux-7.3.6`,
  `:4` `KERNEL_HARDENED_VERSION = v7.3.6-hardened1`; submodule HEAD `dff0fff`
  "kernel: rebase onto linux-7.3.6 + linux-hardened v7.3.6-hardened1".
  The ticket/MAP still say **7.3.1**; `deps/libkrunfw/tarballs/` still holds a
  cached `linux-7.3.1.tar.xz` (sha256 `fa595aad...`). Both trees were compared
  (see §6): the 7.3.1 -> 7.3.6 stable delta touches none of the code cited here,
  so every answer below holds for either pin.
- Firmware configs: `deps/libkrunfw/config-libkrunfw_x86_64` (+ `-lto`, `-kvm`,
  `-kvm-lto`, `aarch64`).
- Init/pivot code: `deps/libkrun/init/init-binary/src/fs.rs`, `main.rs`.
- Upstream provenance for dates: `git.kernel.org` commit/log pages (URLs in §6).

## 1. `ovl_make_workdir()`'s probes, in order

`fs/overlayfs/super.c:682-822`. Each row is the probe, whether tmpfs satisfies
it, and the citation. "fatal?" is what the probe does when it fails.

| # | probe (7.3.6) | tmpfs | citation | fatal? |
|---|---|---|---|---|
| 0 | `ovl_get_upper`: mount not read-only | pass (init mounts it rw) | `super.c:521-526` | `-EINVAL` |
| 1 | `ovl_get_upper`: `ovl_setup_trap` on upper root | pass (allocates an overlay-sb inode; no fs feature) | `super.c:532-535`, `463-479` | `-ELOOP`/`-ENOMEM` |
| 2 | `ovl_get_upper`: `clone_private_mount(upperpath)` | pass | `super.c:537`, `508-512` | `-E…` |
| 3 | `ovl_get_upper`: `ovl_inuse_trylock(upper root)` | pass - an in-memory inode flag (`I_OVL_INUSE`), no file lock, no fs feature | `super.c:562-568`, `util.c:1023-1036` | warns, or `-EBUSY` if `index=on` (it is off) |
| 4 | `ovl_get_workdir`: workdir and upperdir on the **same mount** | must be one tmpfs mount | `super.c:831-834` | `-EINVAL` |
| 5 | `ovl_get_workdir`: `ovl_workdir_ok` (separate subtrees) | pass (two dirs in one mount) | `super.c:835-838`, `458-461` | `-EINVAL` |
| 6 | `ovl_workdir_create`: mkdir `$workdir/work`, strip inherited POSIX ACL xattrs, clear mode bits | pass (tmpfs has `CONFIG_TMPFS_POSIX_ACL=y`, `simple_set_acl`) | `super.c:311-395` (`369-375`), `mm/shmem.c:5241-5259` | warns + **mounts read-only** |
| 7 | `mnt_want_write(upper)` | pass | `super.c:693-695` | error |
| 8 | `ovl_check_d_type_supported(workdir)` | pass - tmpfs emits `fs_umode_to_dtype(inode->i_mode)` per entry, and the check runs *after* `work/` was created inside the workdir, so it sees `DT_DIR` | `super.c:704-720`, `fs/libfs.c:494-500`, `567-573` | warn only (`super.c:719-720`) |
| 9 | `ovl_do_tmpfile(workdir)` (O_TMPFILE) | pass - `shmem_tmpfile` exists | `super.c:722-728`, `mm/shmem.c:3904-3931`, `5287` | warn only; `ofs->tmpfile=false` forces staging via a temp name |
| 10 | `ovl_check_rename_whiteout`: create a temp file in the workdir, `RENAME_WHITEOUT` it, look the whiteout up, `ovl_upper_is_whiteout` (char device 0/0 or `overlay.whiteout` xattr), clean up | pass - tmpfs supports `RENAME_WHITEOUT` *and* creates the char 0/0 | `super.c:579-634` (`597` flags, `609-613`), `mm/shmem.c:4049` (flag allowed), `4065-4073` -> `4018-4031` (`S_IFCHR|WHITEOUT_MODE`, `WHITEOUT_DEV`), `3116-3120` -> `init_special_inode` so `i_rdev=0`; `include/linux/fs.h:245-246`, `2176-2177` (`IS_WHITEOUT`), `util.c:640-655` | **`-EINVAL` -> treated as "not supported"** (`super.c:610-611`), other errors fatal |
| 11 | xattr: `ovl_setxattr(workdir, trusted.overlay.opaque(or user.), "0")`, then remove it | pass - tmpfs has `trusted.*`, `user.*` and `security.*` handlers under `CONFIG_TMPFS_XATTR` | `super.c:743-776`, `mm/shmem.c:4355-4378` (`4361` trusted, `4367` user), `5090-5092` | **non-fatal**: sets `ofs->noxattr`, drops index/metacopy/redirect/xino/uuid (`super.c:744-773`) |
| 12 | "remote upper" strictness: `ovl_dentry_remote(workdir) && (!d_type \|\| !rename_whiteout \|\| noxattr)` -> `-EINVAL` | pass vacuously - remote now means the real dentry carries `DCACHE_OP_REVALIDATE`; tmpfs sets no `d_revalidate` | `super.c:778-788`, `util.c:164-167` | `-EINVAL` |
| 13 | `ovl_is_volatile` -> create `work/incompat/volatile/dirty` | n/a (don't pass `volatile`) | `super.c:790-800` | `-EINVAL` |
| 14 | `ovl_can_decode_fh(workdir->d_sb)` (file handles) | pass - `shmem_export_ops` encodes `FILEID_INO32_GEN` (`*len = 3`, returns 1) | `super.c:802-812`, `mm/shmem.c:4473-4484`, `5034` | warn + `index=off` (`:804-807`) |
| 15 | 32-bit inode numbers | pass - `CONFIG_TMPFS_INODE64 is not set` so `full_inums=false` | `super.c:810-812`, `mm/shmem.c:5028-5029` | affects `xino` only (already off) |

Firmware config, all four x86_64 variants + aarch64
(`config-libkrunfw_x86_64:2944-2947`, `-kvm-lto:2947-2950`, and the same lines in
`-lto`/`-kvm`/`aarch64`):

```
CONFIG_TMPFS=y
CONFIG_TMPFS_POSIX_ACL=y
CONFIG_TMPFS_XATTR=y
# CONFIG_TMPFS_INODE64 is not set
CONFIG_SHMEM=y            (config-libkrunfw_x86_64:272)
CONFIG_OVERLAY_FS=y       (:2898)
# CONFIG_OVERLAY_FS_INDEX is not set        (:2901)
# CONFIG_OVERLAY_FS_XINO_AUTO is not set    (:2902)
# CONFIG_OVERLAY_FS_METACOPY is not set     (:2903)
CONFIG_OVERLAY_FS_REDIRECT_ALWAYS_FOLLOW=y  (:2900)
# CONFIG_OVERLAY_FS_REDIRECT_DIR is not set (:2899)
CONFIG_OVERLAY_FS_UNPRIVILEGED=y            (:2905)  <- see note below
```

Note: `CONFIG_OVERLAY_FS_UNPRIVILEGED` **is not a symbol in 7.3.6's**
`fs/overlayfs/Kconfig` (which ends at `OVERLAY_FS_DEBUG`), so kconfig silently
drops that line; the capability it named now exists unconditionally as
`.fs_flags = FS_USERNS_MOUNT | FS_ALLOW_IDMAP` (`fs/overlayfs/super.c:1606`).
Nothing in the audit depends on it: cang's guest mounts as real root.

Two facts about the tree that make this cheap rather than risky:
`mm/shmem.c:5233` (`shmem_file_operations.fsync = noop_fsync`) and
`mm/shmem.c:4018-4031` (`shmem_whiteout`) are both present in **v6.12** too
(`mm/shmem.c:4828`, `3708-3770` at tag `v6.12`), so this is not a 7.x-only
capability - tmpfs has been a viable overlay upper for years (§6).

## 2. Which xattr namespace, and the `userxattr` question

- Overlayfs writes `trusted.overlay.*` by default and `user.overlay.*` only when
  the mount carries `userxattr` (`fs/overlayfs/util.c:881-896`: the two-entry
  table is `[false] = OVL_XATTR_TRUSTED_PREFIX x`, `[true] = user.…`), flipped in
  `fs/overlayfs/params.c:696-698`.
- tmpfs stores **both** namespaces (`mm/shmem.c:4361-4371`), so the probe result
  in row 11 does **not** differ between the two: `trusted.*` and `user.*` both
  succeed on a tmpfs inode.
- `trusted.*` needs `capable(CAP_SYS_ADMIN)` in the **initial** user namespace
  (`fs/xattr.c:148-152`; `capable()` is `ns_capable(&init_user_ns, …)`). This is
  harmless for the design because *every* overlay xattr access to the upper runs
  under the **creator creds** stashed at mount time, not the caller's:
  `overlayfs.h:455-461` (`with_ovl_creds`/`ovl_creds`), `xattrs.c:65-72`, and the
  mount itself lowers only `CAP_SYS_RESOURCE` from those creds
  (`super.c:1529-1530` "Never override disk quota limits or use reserved space").
  So a non-root guest task that unlinks a lower file still gets its whiteout
  created with root's caps: `dir.c:946-993` (`with_ovl_creds` at `967`),
  `dir.c:658-699` (`scoped_class(override_creds_ovl, …)` for create/mknod).
- **Conclusion: `userxattr` is NOT required, and should not be passed.** init is
  real root in `init_user_ns` before the pivot. Passing it would only move
  overlay's own metadata into `user.overlay.*`, which is (a) readable and
  writable by any guest task that can write the file — the interface the option
  exists for, unprivileged mounting (`Documentation/filesystems/overlayfs.rst:880-886`)
  — and (b) it turns on the `-EPERM -> try userxattr` hint path
  (`super.c:771-772`) instead of the privileged namespace.
- Positive mount-time evidence that xattrs work on a fresh tmpfs upper, without
  a live arm: `uuid=auto` (the default) finds no `trusted.overlay.uuid` and no
  `trusted.overlay.impure` on a brand-new upper root, **upgrades itself to
  `uuid=on` and writes `trusted.overlay.uuid` onto that directory**
  (`util.c:798-855`, write at `841-844`; docs
  `Documentation/filesystems/overlayfs.rst:789-799`). If the set failed it would
  warn and fall back to `uuid=null` (`util.c:850-854`) - i.e. the same mount also
  prints the verdict. Consequence to expect in a live arm: a **new random
  overlay `s_uuid`/`fsid` every boot** (a fresh tmpfs has no stored uuid), which
  is what `statfs(2)` reports (`super.c:290-291`) and what `df` shows as the
  device identity.

## 3. `MS_MOVE` of the composed root: verdict "accepted"

The pivot is `mount_block_root_device()` at
`deps/libkrun/init/init-binary/src/fs.rs:152-182`: mount the device at
`/newroot` (`:163-169`, `MsFlags::empty()`), `chdir("/newroot")` (`:171`),
`mount(".", "/", NULL, MS_MOVE)` (`:173-174`), `chroot(".")` (`:176`), then
re-mount `/dev` `/proc` `/sys` inside the new root (`:179`).

- **overlayfs does not object.** Nothing in `fs/overlayfs/` participates in
  `MS_MOVE`; the move path is filesystem-agnostic:
  `do_move_mount()` `fs/namespace.c:3765-3837` -> `attach_recursive_mnt()`
  (`:3836`, defined `:2634`). The only checks are directory-shape
  (`:3776-3777`), source detachable and not `MNT_LOCKED` (`:3786-3787`),
  source's *parent* not shared (`:3789`), target in our namespace (`:3792`),
  no unbindable mount in the tree over a shared destination (`:3829-3830`),
  `:3833-3834` `ELOOP` (`mount_is_ancestor`, `:3642-3647` - false here: the
  target `/` has no parent), and `:3831` nsfs check.
- **The overlay keeps working after the move** because it holds *private
  clones* of the upper and lower mounts, not the namespace's mounts:
  `super.c:537` `ovl_clone_private_mount(upperpath)` and the same for **each**
  lower layer (`super.c:1115`), whose cloned mounts are then forced read-only
  (`super.c:1123-1130`). So the composed root does not depend on
  `/newroot/{lower,upper}` staying reachable, or even mounted, after the pivot.
- **`/` ends up with the overlay's own superblock**: after the move the process
  root is the moved mount, `chroot(".")` makes it the root, and with the base
  image mounted read-only as `lowerdir` the whole tree resolves through
  `ovl_*`. `statfs("/")` reports `f_type = OVERLAYFS_SUPER_MAGIC` with
  `f_blocks/f_bfree` taken **from the upper's tmpfs**
  (`super.c:276-295` -> `mm/shmem.c:3832-3852`), i.e. `df /` will show the
  tmpfs `size=` cap, not the image size.
- **Ordering constraint the current code already satisfies:** the shared-parent
  check at `fs/namespace.c:3789` returns `-EINVAL` if the moved mount's parent is
  shared, and `main.rs:79-80` calls `mount_block_root_device()` *before*
  `mount_shared_root()` (which does `MS_REC|MS_SHARED` on `/`,
  `fs.rs:184-193`). Any tmpfs/overlay mounting must therefore be inserted
  **before** `mount_shared_root()` too. (Inference from those two files, not a
  measured failure.)
- Two mechanically necessary consequences of doing it this way:
  1. upper and work must live on **one** tmpfs mount (`super.c:831-834`), so one
     `size=` covers both;
  2. that tmpfs mount is inside the *old* root when the move happens, so after
     `chroot` it is **not reachable by path** from the guest's `/`. `df`,
     `mount -o remount` and `umount` on the upper are then only possible through
     the overlay (which offers none of them), and `/proc/mounts` will list a
     mount whose mountpoint is outside the process root. Nothing in the audit
     breaks because of this (`deps/libkrun/init/init-binary/src/fs.rs:81-93`
     matches `/proc/mounts` by mountpoint string; guest-init's own
     `/proc/mounts` consumer is keyed on `/tmp`,
     `crates/cang-guest-init/src/guest_init/runtime/cang.rs:656-689`), but it is
     the arm's first surprise and worth asserting on.

## 4. What tmpfs costs as an upper

**Mount cost: effectively zero.** `shmem_fill_super()` allocates one
`shmem_sb_info`, one percpu counter, one root inode and a dentry - and nothing is
pre-reserved for `size=` (`mm/shmem.c:5002-5127`; the size cap is only *checked*
at allocation time, `:223-254`). A 512 MiB `size=` costs no memory until written.

**Where the bytes are accounted.** Upper pages are shmem pages, not page cache in
the usual sense: `shmem_add_to_page_cache()` bumps `NR_FILE_PAGES` **and**
`NR_SHMEM` (`shmem_update_stats`, `mm/shmem.c:887-893`), so
- `/proc/meminfo` `Shmem:` = `si_meminfo()`'s `sharedram` =
  `global_node_page_state(NR_SHMEM)` (`mm/show_mem.c:76-85`,
  `fs/proc/meminfo.c:105`) - **this is the line the upper shows up in**;
- `Cached:` also includes it (`NR_FILE_PAGES - swapcache - bufferram`,
  `fs/proc/meminfo.c:48-51`, `:64`);
- `ShmemHugePages:`/`ShmemPmdMapped:` stay 0 - THP for tmpfs is `huge=never`
  here (`config-libkrunfw_x86_64:1008`,
  `Documentation/filesystems/tmpfs.rst:117`).

**A `size=` cap, hit.** `shmem_inode_acct_blocks()` returns `-ENOSPC` when
`used_blocks` would pass `max_blocks` (`mm/shmem.c:223-254`), and:
- `write(2)`/`splice` -> `-ENOSPC`: `shmem_write_begin` propagates it
  (`mm/shmem.c:3310-3312`), after one retry that tries to reclaim by splitting
  large folios (`:2049-2075`);
- **page fault on an mmap -> SIGBUS**, not OOM: `shmem_fault()` ->
  `vmf_error(err)` (`mm/shmem.c:2774-2777`), and `vmf_error` maps anything that
  is not `-ENOMEM`/`-EHWPOISON` to `VM_FAULT_SIGBUS`
  (`include/linux/mm.h:4829-4836`). The comment at `mm/shmem.c:202-207` states
  the intent ("so that a failure on a sparse tmpfs mapping will give SIGBUS not
  OOM");
- `statvfs`/`df` show it: `shmem_statfs` reports `f_blocks = max_blocks`,
  `f_bfree = max_blocks - used_blocks` (`mm/shmem.c:3845-3852`), surfacing
  through `ovl_statfs` (`fs/overlayfs/super.c:276-295`);
- the inode budget is separate and also yields `-ENOSPC`
  (`shmem_reserve_inode`, `mm/shmem.c:354-364`, `:3081-3088`), default
  `min(nr_pages - highmem, nr_pages/2)` (`:153-159`), and **xattrs eat that
  budget** (`Documentation/filesystems/tmpfs.rst:100-101`;
  `mm/shmem.c:4250-4266`, `:4324-4334`). Every copied-up inode carries at least
  one `trusted.overlay.*` key.

**`fsync(2)`.** tmpfs's file `fsync` is `noop_fsync`, which returns 0
(`mm/shmem.c:5233`; `fs/libfs.c:1638-1641`), and its dir `fsync` too
(`simple_offset_dir_operations`, `fs/libfs.c:567-573`). Overlayfs forwards it and
does not substitute anything:
- `ovl_fsync()` (`fs/overlayfs/file.c:442-466`) returns 0 for a lower-only or
  merged-read file without touching the lower ("Don't sync lower file for fear of
  receiving EROFS error", `:454-457`), and otherwise calls
  `vfs_fsync_range(upperfile, …)` (`:464-465`) -> `noop_fsync` -> 0.
- `ovl_flush()` forwards only if the upper's `->flush` exists
  (`file.c:632-647`); tmpfs has none.
- Copy-up's own fsync is `vfs_fsync` on the new upper file
  (`copy_up.c:243-256`, `:358-360`; metadata fsync only under `fsync=strict`,
  `overlayfs.h:664-672`) - free on tmpfs. So the copy-up "atomicity" fsync that
  costs on a journaled upper costs nothing here, and **nothing a task fsyncs on
  the root is durable in any sense**: it is RAM, and `fsync` returning 0 is the
  whole answer.
- `fsync=volatile` (`Documentation/filesystems/overlayfs.rst:852-877`,
  `fs/overlayfs/params.c:693-695`) only adds the `work/incompat/volatile/dirty`
  marker and error-stickiness; it buys nothing over `auto` on tmpfs and creates
  a marker that would refuse a *reused* upper - irrelevant for a fresh tmpfs, and
  a trap if the upper ever became persistent.

**Swap.** tmpfs pages are swap-backed and may be swapped out unless `noswap`
(`Documentation/filesystems/tmpfs.rst:103-109`; `mm/shmem.c:3112-3113` makes the
mapping unevictable only under `noswap`; `VM_BUG_ON_FOLIO(folio_test_swapbacked)`
in `shmem_add_to_page_cache`, `mm/shmem.c:909`). The guest has zram swap, so an
upper's pages are compressible rather than fatal - how far that goes is
`tickets/09-copy-up-and-ram-arm`, not this audit.

**One performance footnote, not a correctness issue:** tmpfs superblocks set
`sb->s_d_flags |= DCACHE_DONTCACHE` (`mm/shmem.c:5056`), so upper dentries are
dropped eagerly; overlay's own dentry cache is separate, but upper-side lookups
re-hash more often. Unmeasured.

## 5. The mount option set the fork's init must pass

Two mounts, in this order, all before `MS_MOVE` and before
`mount_shared_root()` (`main.rs:79-80`).

**a) the tmpfs (one mount, both dirs):**

```
mount("tmpfs", "/newroot/scratch", "tmpfs", <flags>, "size=<cap>,mode=0755")
mkdir /newroot/scratch/upper
mkdir /newroot/scratch/work
```

- `size=` is the only option the design must supply; `--mem` -> cap is the spec's
  arithmetic, not this audit's. Omitted, the default is 50 % of RAM
  (`mm/shmem.c:148-151`, `Documentation/filesystems/tmpfs.rst:75-92`), which is
  exactly the wrong failure mode. `size=0` means *unlimited* - never.
- `mode=0755`, uid/gid 0: init is root (`mm/shmem.c:5065-5068`, `:5122-5123`).
- `nr_inodes=` default is fine (`:153-159`); it is also the pool xattrs draw on
  (`Documentation/filesystems/tmpfs.rst:100-101`).
- `noswap` should be left off (see §4).
- `huge=` defaults to `never` (`config-libkrunfw_x86_64:1008`).
- `MS_NODEV` on this mount does not break whiteouts: overlayfs only ever reads a
  whiteout's inode type and `i_rdev` (`util.c:640-645`), never opens it, so
  `may_open_dev()` (`fs/namei.c:4259-4260`) is never reached for it.
- `MS_NOEXEC` on this mount would not block exec of copied-up files either:
  `path_noexec()` tests the flags of the mount the file was **opened through**
  (`fs/exec.c:117-125`, `fs/namei.c:4268`), which is the overlay, not the upper.

**b) the overlay (the exact string):**

```
mount(NULL, "/newroot/merged", "overlay", MsFlags::empty(),
      "lowerdir=/newroot/image,upperdir=/newroot/scratch/upper,workdir=/newroot/scratch/work")
```

Nothing else is required, and everything else already resolves to the pinned
defaults (`fs/overlayfs/params.c:31-42`, `:822-828`, `:102-125`):

| option | value at this pin | why |
|---|---|---|
| `index` | **off** (`CONFIG_OVERLAY_FS_INDEX` unset, `params.c:31`, `config-libkrunfw_x86_64:2901`) | lower hardlinks are **not** preserved across copy-up (`fs/overlayfs/Kconfig:56-57`); no index dir is created |
| `metacopy` | off (`config:2903`) | a metadata change copies the **whole file** up |
| `xino` | off (`config:2902`) | `st_ino` is per-layer, so numbers can repeat between upper and lower objects |
| `redirect_dir` | `follow` (`REDIRECT_ALWAYS_FOLLOW=y`, `params.c:120-125`) - **not `on`** | `ovl_redirect_dir()` is false (`overlayfs.h:638-641`), so `ovl_can_move()` refuses a lower-only **directory** (`dir.c:1012-1016`) -> **`rename(2)` of a lower directory returns `EXDEV`** (`dir.c:1169-1174`) |
| `uuid` | `auto` -> `on` on first mount of a fresh upper | writes `trusted.overlay.uuid` (§2) |
| `fsync` | `auto` | no-op on tmpfs (§4) |
| `nfs_export` | off | requires index |
| `userxattr` | **absent** | not needed; §2 |
| `volatile` | **absent** | buys nothing, adds a refuse-to-remount marker |

`redirect_dir=on` is the one option with a behavioural consequence worth naming
in the spec rather than defaulting silently: without it, any `rename(2)` of a
directory that exists only in the read-only lower fails `EXDEV` - which is
exactly what a package manager does when it moves `/usr/lib/<pkg>` around.

## 6. What 7.3.6 changed vs 6.x: nothing that matters here

- tmpfs `RENAME_WHITEOUT` (with `shmem_whiteout()` creating the char 0/0) is
  `46fdb794e3f52ef18b859ebc92f0a9d7db21c5df` "shmem: support RENAME_WHITEOUT"
  (Miklos Szeredi, **2014-10-24**,
  `https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/commit/mm/shmem.c?id=46fdb794e3f52ef18b859ebc92f0a9d7db21c5df`).
  Present at tag `v6.12` as `mm/shmem.c:3708-3770`.
- tmpfs generic xattr support (including the `trusted.*` handler that overlay's
  default namespace needs) is `b09e0fa4b4ea66266058eead43350bd7d55fec67`
  "tmpfs: implement generic xattr support" (Eric Paris, 2011-05-25); `user.*`
  on tmpfs for unprivileged writers is `2daf18a7884dc03d5164ab9c7dc3f2ea70638469`
  "tmpfs,xattr: enable limited user extended attributes" (Hugh Dickins,
  2023-08-10, i.e. v6.6). Both handlers are present at `v6.12`
  (`mm/shmem.c:4049-4063`).
- `ovl_make_workdir()`'s probe sequence is **byte-for-byte the same shape** at
  `v6.12` (`fs/overlayfs/super.c:635-741` at that tag) as at 7.3.6
  (`super.c:682-788`): same order, same warnings, same "remote upper" strictness
  (`v6.12:736-741`), same `try userxattr` hint (`v6.12:724-725`). The 7.3.6
  additions are the `fsync=auto|strict|volatile` knob
  (`params.c:690-695`, docs `overlayfs.rst:836-849`), the
  `overlay.whiteout`-xattr whiteout form (`util.c:781-792`,
  `overlayfs.rst:147-163`), `uuid=`/`protattr`, and the `.fs_flags =
  FS_USERNS_MOUNT` move; none of them changes tmpfs's verdict.
- **7.3.1 -> 7.3.6** (the ticket's stated pin vs the actual one): `fs/overlayfs/`
  differs by 101 diff lines in `super.c` (largest hunk:
  `ovl_clone_private_mount()` wrapping `clone_private_mount` in
  `current_real_cred()`, `super.c:500-511`; plus `ovl_lookup_or_create` gaining
  an `is_dir` argument, `super.c:636-658`), and `mm/shmem.c` by 24 hunks / 390
  diff lines - **none of them touching** whiteout, rename, xattr, fsync or block
  accounting (grep of the diff for those words: no hits). So the answer is the
  same for both pins.

## 7. Failure modes a live arm must hit first

Source says all of these are supported; they are exactly the paths where a
read-only lower plus a RAM upper behaves differently from today's writable
virtio-fs root, so each needs one assertion in the arm.

1. **whiteout on `unlink` of a lower file** - `ovl_do_remove` ->
   `with_ovl_creds` (`dir.c:946-993`) -> `ovl_cleanup_and_whiteout`
   (`dir.c:117-156`) -> `ovl_whiteout`: a char 0/0 created in the *workdir* and
   **hard-linked** into place (`dir.c:81-115`). Touches tmpfs mknod + hardlink +
   shared-whiteout inode accounting (`mm/shmem.c:3954-3983`, `:3967-3971`
   reserves an inode per link; `EMLINK` at 65 000 falls back to unshared
   whiteouts, `dir.c:98-111`). Probe: unlink a lower file, confirm it is gone and
   `ls -la` shows no `c 0,0` entry in the merged dir.
2. **`rename` of a lower file over an existing name** - the `RENAME_WHITEOUT`
   branch (`dir.c:1182-1190` -> `shmem_rename2`'s whiteout arm,
   `mm/shmem.c:4065-4073`). Probe: `mv lower-a lower-b`, both lower-only.
3. **`rename`/`rmdir` of a lower *directory*** - `RENAME_EXCHANGE` whiteout
   (`dir.c:131-132`, `mm/shmem.c:4052-4054`) for the removal, but a plain
   directory `rename` **fails `EXDEV`** with `redirect_dir` at the pinned
   default (`dir.c:1169-1174`, `overlayfs.h:638-641`). Probe both, and decide
   `redirect_dir=on` in the spec (`§5b`).
4. **copy-up of a file with a hard link in the lower** - with `index=off` the
   links are **broken**: each name gets its own independent upper file
   (`fs/overlayfs/Kconfig:56-57`; no index dir is created, `super.c:1491-1499`
   is skipped). Probe: two lower names to one inode, chmod one, check the other's
   `st_ino`/mode. Also probe the `trusted.overlay.nlink` reporting of a merged
   dir (`inode.c:985-1045`).
5. **`chown`/`chmod`/`setxattr` on a lower file** - a **full data** copy-up at
   this pin: metacopy defaults off (`params.c:41`, `config:2903`) and nothing
   turns it on, so the whole file is copied, staged through `O_TMPFILE`
   (`copy_up.c:860-875`) with one `vfs_fsync` before the rename
   (`copy_up.c:358-360`). Probe: `chown` on a large lower file and watch `Shmem`
   grow by the file's size.
6. **`ENOSPC` from the `size=` cap** - fill the upper past the cap and assert
   `write(2)` = `ENOSPC` and a faulted mmap = `SIGBUS` (§4), then that
   `statvfs("/")`/`df` reported the cap before it happened. This is the arm's
   *designed* failure, so it should be a passing assertion, not a crash.
7. **`fsync(2)` on an upper file returns 0 with no barrier** (§4) - assert it
   returns 0 and that nothing is durable across a guest reboot; do not build any
   guest-status durability on it.
8. **`st_ino` identity across copy-up** with `xino=off` (the pin: `params.c:102-105`,
   `fs/overlayfs/Kconfig:93-110`): the same path can report one inode before
   copy-up and another after, and numbers may collide between the upper and the
   lower. Probe: a tool that keys on `st_ino` (a build cache, `find -inum`)
   before/after touching a lower file.
9. **`/proc/mounts` / `df` shape after the pivot** - the upper tmpfs is outside
   the new root (§3); assert what `findmnt`, `df /` and `/proc/mounts` actually
   say, since the guest's own diagnostics read them
   (`crates/cang-guest-init/src/guest_init/runtime/cang.rs:656-689`).
10. **A new overlay `fsid` every boot** from `uuid=auto` on a fresh upper (§2) -
    assert `statfs("/").f_fsid` differs across two boots, and that no guest
    component treats it as stable.

## Limits

- **Nothing here is a live measurement.** No VM was booted for this ticket (no
  `/dev/kvm` budget), so: no assertion that the init's mount(2) sequence actually
  succeeds, no number for copy-up cost or upper RAM, no evidence about
  `statvfs` numbers, `/proc/mounts` shape or `fsid` across boots. Those are
  items 6-10 of §7, for `tickets/09`'s arm and `07-acceptance-arms`.
- The `size=` cap rule ("capped from `--mem`") is a design input, not a finding:
  nothing in this audit says what fraction of `--mem` survives the guest's own
  `Shmem` use, its zram swap, or the fact that the same tmpfs also holds the
  workdir's transient files (`#NNNN` staging names, `dir.c:60-75`, and copy-up
  staging through `O_TMPFILE`, `copy_up.c:860-875`).
- `MountOps`/`crates/cang-libkrun` exposure and the libkrun
  `set_root_disk_remount` delta are out of scope here (`MAP.md` "Notes"); this
  audit only settles what the *guest kernel* accepts and what the init must pass.
- I did not verify that the pinned firmware actually builds with these kconfig
  lines *taking effect* beyond reading the config files; `kvm-lto`/`-lto` were
  read line-by-line and agree with the plain variant on all symbols cited here.
- Whether the shipped firmware in a release artifact is 7.3.1 or 7.3.6 was not
  checked from a built `.so`; §6 shows the answer does not depend on it.
