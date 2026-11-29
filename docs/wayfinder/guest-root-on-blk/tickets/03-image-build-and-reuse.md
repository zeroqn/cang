---
label: wayfinder:prototype
title: How is the shared read-only root image built, keyed and published?
status: open
blocked_by: []
claimed_by: ""
---

## Question

The root image is now **one read-only artifact per image digest**, shared by
every concurrent guest and written by none (`05-write-regression-levers`: bob's
"rootfs images is readonly in root blk"). That removes the per-task image copy
the first draft of this ticket assumed, and leaves a build problem:

1. **Which tree goes in.** The image's rootfs is a 4 792-symlink farm into
   `/nix/store` (17 MB) plus an 8.2 GB store. Does the root image carry the store
   (one artifact, no `/nix` overlay at all) or only the farm, leaving the store
   to the existing block lower (`persistent_disks/nix_lower.rs`)? This decides
   whether "fewer blk" is satisfied by *collapsing* the two block disks into one
   or by keeping them separate - the map's standing rule says a new block disk
   must displace work, so state which displacement this is.
2. **The build recipe.** `mkfs.btrfs --rootdir --reflink --shrink` inside
   `buildah unshare` (as `nix_lower.rs` does for the lower, and
   `tools/root-on-blk/prepare-images.sh` does for the arm). Where does the image
   live (state root, which must be btrfs), how big is it for each choice in (1),
   and how long does the build take cold and warm?
3. **Crash-safe publish.** A build writes a temporary image and renames it into
   place, under a lock that keeps a live VM's image from being replaced (the
   lower already has `ImageLock` because a rebuild under a live VM corrupted
   reads). Say what the root image inherits from that, including what happens
   when two launches race on the same digest.
4. **Keying and reuse.** Keyed by image digest (the task rootfs cache) or by the
   *content* of the store/tree (the `/nix` lower keys on sorted store names)?
   Which one survives an image rebuild that changes nothing relevant, and what
   does `cang` do when the image is present but stale?
5. **Where the image is allowed to live.** `06-confinement` found the image's
   `ReadOnly` Landlock rule is only real if no ancestor grants read-write: inside
   the per-task state dir (`landlock.rs:275-282`) it would be writable in fact
   while reporting `MountEnforced`. The image is shared by every guest, so it
   cannot live in a task dir at all - decide the directory, its permissions, and
   what proves the rule (a Landlock audit, not a config read).
6. **Read-only enforcement.** The image is attached read-only in the fork
   (`fs_device_new`'s sibling `block_device_new(&disk.id, &disk.path, read_only)`)
   and mounted `-o ro`; say what proves at the guest that it is *not* writable,
   and what the launch does when the host path is a symlink or a device.

Answer as a recipe with numbers (bytes, seconds) and the two keys, feeding
`02-composition-contract` for the store question.
