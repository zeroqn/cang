---
label: wayfinder:grilling
title: What is writable, and where does each writable path go?
status: open
blocked_by: [01-pivot-vs-pid1, 08-tmpfs-overlay-upper]
claimed_by: ""
---

## Question

With the root a read-only image and a tmpfs upper (`05-write-regression-levers`),
the host no longer writes *anything* into the guest's root, and the guest's whole
writable surface is the upper. Today it is a host-composed directory: bind grafts
for every launch mount (`crates/cang/src/runtime/vm/prepared_root/mod.rs:113`),
boot-written `/etc` (`prepared_root/etc.rs:30`, with `:46` refusing an `/etc`
that is not a real directory because the image's `/etc` is a store symlink), and
`/.cang_config.json` written into the root (`runtime/launch/config/config/codec.rs:22`).

Decide, with bob in the room, the composition contract:

1. **What stays a graft** (host-side mounts the launch still performs):
   `/workspace`, `/nix`, `~/.cargo`, the cache mounts, the `--guest-init`
   override. Which of them must remain host-visible for `cang exec`, attach and
   the workspace relay to work at all, and which could become guest-side mounts.
2. **What goes on the upper**: `/etc` (hostname, hosts, passwd/group,
   `resolv.conf`), `/var`, `/root`, `$HOME`'s non-grafted parts, and the
   `/run/cang/*.status` files (see `04-host-postmortem-and-preserve-debug`).
   Which of these must survive the guest's death, and which are allowed to be
   RAM that vanishes?
3. **`/.cang_config.json`**: libkrun's init reads it *before* any pivot, from the
   bootstrap root, so it cannot live on the block image or the upper. Say where
   the bootstrap root keeps it and what happens after the pivot.
4. **`require_real_etc_dir`'s rule** (a real `/etc`, not the image's symlink):
   does the overlay make it moot, or does the guest still need the check on the
   *upper's* `/etc`?
5. **`redirect_dir`**: `08-tmpfs-overlay-upper` found that renaming a **lower
   directory** returns `EXDEV` at the default `redirect_dir=follow`, and only
   `redirect_dir=on` makes it work (by writing `trusted.overlay.redirect` into the
   upper). Decide whether the mount passes it: a root tree gets directory renames
   when a package manager moves `/usr/lib/x` or a build's `mv` crosses a
   directory that lives in the lower. Say which of the two, and what `on` costs
   (an extra xattr write per redirected rename, and the redirect's lifetime in
   the upper).
6. **The upper's cap rule**: a fraction of `--mem` (Q5 = b), with the `ENOSPC`
   message naming the cap. Pin the fraction, and say what the guest does when a
   mount (`/tmp`?) should have its own tmpfs instead of sharing the upper's.

Answer as the composition contract: what the bootstrap root holds, what the image
holds, what the upper holds, who mounts what in which order, and the refusal cang
prints when one piece is missing (never a guest booted on the wrong root).
