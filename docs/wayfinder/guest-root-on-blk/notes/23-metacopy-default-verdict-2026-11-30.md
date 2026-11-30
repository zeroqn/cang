# Should `metacopy=on` be the workspace-disk upper's default? 2026-11-30

Short answer: **no**. It is a working feature on this kernel (measured in note 21:
`chmod` of a 100 MB lower file, upper `blocks=0`, no data copied) but as a cang
default it buys an operation a task almost never performs and costs three
constraints we currently rely on.

## What it would cost, each measured or documented

1. **It conflicts with `redirect_dir=nofollow`.** The `/nix` overlay mounts with
   `lowerdir=…,upperdir=…,workdir=…,redirect_dir=nofollow,uuid=on,userxattr`. The
   kernel's own overlayfs documentation: *"redirect_dir={off|nofollow|followdata|
   follow} and nfs_export=on mount options conflict with metacopy=on, and will
   result in an error."* So enabling metacopy means dropping a redirect policy the
   mount deliberately sets.
2. **It conflicts with `userxattr`.** Measured on this kernel:
   `overlayfs: conflicting options: userxattr,metacopy=on`.
   `userxattr` is mandatory when the upper is the rendezvous share (a virtio-fs
   share carries no `trusted.overlay.*`), so the mount shape would become per-arm:
   one option set for a btrfs upper, another for a share upper - the same overlay
   built two ways.
3. **The upper becomes non-self-describing.** A metacopied upper file is marked
   `trusted.overlayfs.metacopy` and contains no data (`blocks=0`) while its size is
   the lower's. Anything that inspects the upper out of band - a post-mortem, one of
   our own probes, `btrfs restore` of a workspace image - sees metadata whose bytes
   live in the lower.

And the kernel documentation's warning applies to exactly our shape: *"Do not use
metacopy=on with untrusted upper/lower directories … an attacker can create a
handcrafted file with appropriate REDIRECT and METACOPY xattrs, and gain access to
file on lower pointed by REDIRECT."* The workspace upper is guest-writable. Docker
shipped `overlay2.metacopy` and then dropped it; the surviving issue reports are
daemon-startup failures on kernels without the feature (`ENOTSUP`).

## What it would buy

Only **metadata-only copy-up**: `chmod`/`chown`/`setxattr` of a file that exists
only in the lower. In a cang guest:

- store objects are `0444`, and writing one in place already fails `EACCES` on both
  arms (note 19), so the "delayed data copy" is unreachable through a write;
- a build creates **new** store paths, so it performs no file copy-up at all - which
  is why the one row where the share upper is measurably worse (build 43.12 s vs
  14.96 s, note 22) is untouched by metacopy;
- the operations that *do* copy up metadata (`chmod` on a store file) are what my
  measurement used, and no task does them in practice.

## The lever with the real measured upside is a different one

Note 21's same-boot experiment: with the lower and the upper on **one btrfs**,
copy-up of 100 MB took **0.03 s** because overlayfs reaches `copy_file_range` and
btrfs turns it into an extent clone; with the upper on the share it was **4.21 s**
for the same bytes. That is ~140x, against metacopy's benefit on an operation nobody
performs.

So if copy-up ever shows up in a real workload, the question to ask is "can the
lower and upper share a filesystem?" - not "can we skip copying the data?". A
workspace-disk store that lives as a directory *on* the workspace btrfs (rather than
a separate content-keyed image on another device) would reflink; it would also stop
several images sharing one lower image, which is the price.

## If it is wanted anyway

The only defensible shape: an explicit experiment flag, arm B only, mounting with
`metacopy=on` and **without** `userxattr` or any `redirect_dir=`, plus a measurement
of a workload that actually copies up data (`chmod -R` over a store subtree, or an
in-place edit of a lower file after a chmod). It should not be a default: it changes
what the upper means on disk, and the row it would improve is not one a task
exercises.
