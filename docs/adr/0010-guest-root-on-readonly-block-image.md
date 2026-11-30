# Guest root on a read-only block image over a tmpfs upper

Status: accepted and **implemented as the launch default** (2026-11-30).
`--no-block-root`, or `[root] block = false`, asks for the previous virtio-fs
root; there is no silent fallback, so a root image that cannot be built or
validated fails the launch with a refusal naming the flag. One part of this ADR
is **not** implemented yet: statuses are not yet written through the share (see
"Statuses" below), so a block-root launch leaves no `/run/cang/*.status` behind
after the guest exits.

The guest root is served as a **read-only btrfs image on virtio-blk**, shared by
every concurrent guest, composed by the guest as overlayfs over a **per-guest
tmpfs upper** capped at 25 % of `--mem`. The overlay is built by libkrun's init
during the pivot it already performs; it is not a new boot loader.

Everything the guest must see from the host reaches it through **one rendezvous
virtio-fs share** - the bootstrap root - which the init re-exposes inside the new
root so `cang-guest-init` can bind-mount `/workspace`, `/nix` and the `$HOME` and
cache paths into place. `/etc` is written by the guest on the upper from the
launch's values; `/.cang_config.json` stays on the bootstrap root and is never
copied. `/tmp` and `/run` are each their own tmpfs, and guest statuses are written
through the share into a host-visible per-task directory so a dead guest remains
inspectable.

The image carries the image's **root entries only** (the "farm", 7.74 MiB), not the
`/nix` store: the store keeps its own content-keyed read-only image, which is
`/nix`'s lower today.

## Context

The root was one host-composed directory exported over virtio-fs and mounted as
`/`: the task rootfs snapshot bind-grafted in, every launch mount grafted at its
target, and `/etc` plus `/.cang_config.json` written into it by the host at
launch.

A live A/B arm on an ordinary guest measured the same tree both ways. Cold
metadata is expensive over virtio-fs because each entry is a FUSE request: a walk
of the root's own tree with `lstat` and `readlink` cost **3 907 ms** over the
share against **320 ms** for the same bytes on a block image (761 against 62 us
per entry), 200 PATH stats 18.4 against 2.8 ms, and a 72 897-entry store walk
7 755-8 735 against 4 793-5 014 ms. The share's cold cost is the reason this
decision exists; warm, the two converge, so it is a per-task boot cost, which is
what a task VM pays.

A **writable** block root was measured first and rejected: `fsync` on it costs
1.7-2.1x a share fsync (all of it in the fsync/commit path - the same 200 creates
without an `fsync` are 24x *faster* on the block image), and it does not improve
under the host's own mount policy or `nodatacow`. A read-only image with a tmpfs
upper removes that path entirely instead of tuning it.

Three further facts bounded the options:

- the pinned kernel (linux-7.3.6) accepts a tmpfs `upperdir`: every overlayfs
  mount-time probe passes, `trusted.*` needs no `userxattr`, `MS_MOVE` carries the
  overlay, and the cap fails as a local `ENOSPC`/`SIGBUS` rather than through the
  OOM killer;
- carrying the store inside the root image was priced at 278.60 MiB and 41 s per
  image generation (against 7.74 MiB and 0.48 s for the farm), and it would move
  every store write into the root's volatile upper;
- a task-shaped workload writes about **0.35 kB** to the root's own tree and
  megabytes to `/workspace`, so a volatile root upper costs a task almost nothing
  while a writable block root would have charged it per fsync.

## Consequences

- The root's writes are RAM. A task that dies mid-write loses them, and a task
  that fills the cap gets `ENOSPC` (or `SIGBUS` from a faulted mmap) - named, local,
  and recoverable, but not durable. Build output belongs on `/workspace`.
- Copy-up costs the file's bytes: 2.6 ms for 1 MiB, 38.7 ms for 100 MiB, and
  `chmod` costs the same as a write. A root of store symlinks and small `/etc`
  files is nearly free to write; a large file rewritten per boot is not.
- Renaming a directory that lives in the lower needs `redirect_dir=on`; a
  copied-up file gets a new `st_ino`, so nothing may key on inode identity across
  a copy-up.
- A launch has at most three block devices (root image, container store, `/nix`
  lower). Carrying the store in the root image is the two-device fallback, at the
  costs above.
- Host-side post-mortem of a dead guest's root is gone: the farm is identical for
  every task, so the image is inspected offline, and what a task actually changed
  (its upper) is gone by design. **Statuses are meant to survive by being written
  to the host through the share - that half is not built yet**, so today a
  block-root launch leaves no `/run/cang/*.status` after the guest exits, and
  `--preserve-debug` keeps the state directory and the console log only.
- The share does not disappear; it becomes the rendezvous directory and the thing
  that makes host-visible guest artifacts cheap.
