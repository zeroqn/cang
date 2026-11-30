# Can the btrfs upper's COW be removed? And is arm B overlayfs too? 2026-11-30

Two questions, answered in one boot by composing the overlays by hand inside the
guest (same lower, three uppers, one clock), plus the three replicates each arm got
before that.

## Both arms are overlayfs; only the upper's filesystem differs

`/proc/mounts` in a block launch:

```
overlay /nix overlay rw,relatime,lowerdir=/run/cang/nix-lower,
  upperdir=/cang-share/nix-upper/upper,workdir=/cang-share/nix-upper/work-guest,
  redirect_dir=nofollow,uuid=on,userxattr
```

Arm A puts that upper on the rendezvous share (**fuse**, st_dev 55), arm B inside
the workspace disk's tree (**btrfs**, st_dev 54). So arm B is not "overlayfs
instead of COW" - it is overlayfs *plus* btrfs's own COW, checksums and journal
commits for the bytes overlayfs copies into it. Two layers, not one.

## Removing each layer

**btrfs COW (`chattr +C`, i.e. nodatacow): no measurable effect.** 256 MB
urandom + fsync into a default directory: 60.0 MB/s; into a `chattr +C` directory:
57.9 MB/s. (A 256 MB `dd` into /workspace/.cang/nix — a 27-42 MB/s write path —
also showed no benefit from the same treatment.)

**Overlayfs's *data* copy (`metacopy=on`): works on btrfs, refused on the share.**
Same 100 MB file, same boot, three uppers:

| upper | copy-up of a 100 MB file (chmod u+w) | upper after |
|---|---|---|
| the share (fuse) | **4.21 s** | 104857600 bytes |
| the workspace disk (btrfs), same filesystem as the lower | **0.03 s** | 104857600 bytes |
| the workspace disk with `chattr +C` | **0.03 s** | 104857600 bytes |

The 0.03 s rows are **reflink, not a copy**: with lower and upper on one btrfs,
`ovl_copy_up_file` reaches `copy_file_range`, which btrfs turns into an extent
clone. That is why `chattr +C` changed nothing there, and it is *not* what arm B
does in a real launch (its lower is the block image on another device, so the copy
is real - 15.71 s for 167 MB in the one boot where the file was absent from the
upper).

`metacopy` is the lever that removes the *data* copy on a metadata-only change, and
the guest refuses it exactly where cang needs it:

```
M[metacopy=on]                        OK   chmod 0.02 s, upper_size=104857600, blocks=0
M[metacopy=on,userxattr]              REFUSED  overlayfs: conflicting options: userxattr,metacopy=on
M[metacopy=on,redirect_dir=on,userxattr] REFUSED  conflicting options: userxattr,redirect_dir=on
```

`blocks=0` is the point: with metacopy the upper gets a metadata-only inode and the
data stays in the lower until the first write. But cang's `/nix` overlay must pass
`userxattr` (the share carries no `trusted.overlay.*`), and this kernel refuses
metacopy and `redirect_dir=on` together with it - so **metacopy is available to arm
B only**, and only if the overlay is mounted without `userxattr`, which a btrfs
upper allows.

## Replicates

Arm A, three boots, a fresh state root each (so the upper starts empty):

| row | 1 | 2 | 3 | median |
|---|---|---|---|---|
| copy-up 167.6 MB (s) | 9.15 | 9.46 | 7.63 | **9.15** |
| write 512 MB fsync (MB/s) | 99.0 | 80.6 | 117.7 | **99.0** |
| read 167 MB from the block lower (s) | 0.30 | 0.89 | 0.13 | 0.30 |
| read the same from the upper (s) | 0.03 | 0.05 | 0.02 | 0.03 |
| `nix build`, 256 MiB output (s) | 47.54 | 43.12 | 42.46 | **43.12** |
| `nix-store --verify-path` on it (s) | 0.19 | 0.23 | 0.20 | 0.20 |

**The build's 43 s is not hashing** - the post-build verification of the same output
is 0.20 s - and it is not write throughput either, since a raw 512 MB write is
99 MB/s. It is the build itself inside the daemon's sandbox on this upper, and
nothing measured here separates that from the shell's own cost.

Arm B's replicates are **not independent and are reported as such**: the upper lives
in the workspace tree, so the guest seeds each new generation by cloning the
previous one, and from the second boot on the file being "copied up" and the build
output were already there (`before=yes`, `build256=0.14 s`). Only rep 1 is a valid
number: write 512 MB = 27.1 MB/s, build 256 MiB = 17.12 s. A clean arm B series
needs a fresh workspace image per boot.

## What this means for the design

- Arm B's COW is **two** costs, and the btrfs half is not the one that matters:
  `chattr +C` bought nothing measurably.
- The overlayfs half *can* be deferred on arm B (`metacopy=on`, `blocks=0`) and
  **cannot** on arm A, because `userxattr` and metacopy conflict on this kernel.
- So the honest next lever, if copy-up on the share ever matters in practice, is
  not COW tuning: it is either a btrfs upper with metacopy (arm B) or accepting the
  share's real copy.
