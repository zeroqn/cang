---
label: wayfinder:prototype
title: Which live arms decide whether a block root ships?
status: open
blocked_by: [01-pivot-vs-pid1, 02-composition-contract, 03-image-build-and-reuse, 06-confinement, 09-copy-up-and-ram-arm]
claimed_by: ""
---

## Question

The measured arm proves a transport difference inside one guest. Shipping needs
arms that prove the *boot*: a real pivot (or PID-1) boot, confined, with the
store and the workspace in their real places. Design that arm set as a
`tools/` script in the style of `tools/nix-lower-cang-smoke` and
`tools/root-on-blk/run-boot.sh`, and say what each arm proves:

1. **Boot identity.** The guest boots on the *overlay* whose lower is the
   read-only block image and whose upper is a tmpfs - prove it from inside, not
   from cang's log: mountinfo showing `/` as overlayfs with those two sources,
   the image's device (`/proc/cmdline` is unchanged, so the device has to come
   from `/lower`'s mount), `stat -f` on `/` reporting the overlay's fstype, and
   that a write to `/` lands in `Shmem` rather than on any disk.
2. **The composition.** Everything ticket `02-composition-contract` decided is
   present and owned correctly: `/workspace`, `/nix`, `~/.cargo`, `/etc`,
   `/run/cang/*.status`, and `cang exec` / attach working.
3. **Confinement.** With `--seccomp` and `--landlock` at their defaults (the
   measured arm turned both off), plus the disk in the worker's rules.
4. **The comparison that decides it.** Cold metadata reads of the root's own
   tree (the 12.2x the arm measured) against today, the copy-up and cap costs
   from `09-copy-up-and-ram-arm`, and the task-start cost: the image is built
   once per digest, so the per-launch cost is a lock check and a read-only
   attach, not a copy.
5. **The refusal arms.** Missing/corrupt image, image on a non-btrfs state
   root, half-migrated root - each must print a named refusal rather than boot
   something wrong.

The answer is the arm script plus its scored checks, prepared and offline-tested
if a live run is not authorized yet - and an explicit list of what remains
unproven until it is.
