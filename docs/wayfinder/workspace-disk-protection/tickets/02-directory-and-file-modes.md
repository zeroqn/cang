---
label: wayfinder:prototype
title: Which modes do the image directory and file take, and does the empty-directory hole need code?
status: closed
blocked_by: ["01-where-the-namespace-boundary-goes"]
claimed_by: "pi (2026-12-01)"
---

## Question

The probe (`notes/01-ownership-vs-directory-probe-2026-12-01.md`) measured three
relevant facts: 0700 hides the directory's whole contents from the caller,
including `stat`; 0755 blocks the unlink of children and their content while
leaving the directory listable and statable; an **empty** subuid-owned directory
is removable by the caller (rc=0), because `rmdir` needs only write on the
parent.

Decide, with a probe that shows the result rather than argues it:

1. **The directory's mode** - 0700, 0750, or 0755. The trade is diagnostic: at
   0755 a `stat` of the image still works for the caller (so size read-outs and
   "the image is there" survive without a namespace trip), while permission to
   unlink inside is gone either way. At 0700 every read-out must go through the
   namespace, and the caller's `test -e` answers false for an image that is
   intact (probe 4) - say whether that trap is worth the extra hiding.
2. **The image's mode** - 0600 or 0640. The user cannot read it either way (the
   directory decides traversal, the file decides content), so state what 0640
   buys, if anything.
3. **The empty-directory hole** - whether it needs code at all. Nothing deletes a
   workspace image: cang has no delete path for one (`03`'s resolution;
   `recreate_with_runner` belongs to the container store,
   `persistent_disks/mod.rs:34`). The only way the directory exists empty is the
   failed-`mkfs` cleanup at `workspace.rs:282-290`, which removes the file it just
   made. Say plainly what is lost if the caller removes such an empty directory
   (cang recreates it on the next launch? a refusal? nothing?) and record that as
   the answer rather than inventing a keeper file unless the answer needs one. The
   arm in `notes/03` (2026-12-01) measures it: a `mkfs` that fails removes the image
   and leaves the directory empty, and an empty subuid-owned directory is removable
   by the caller (`rm -rf` exits 0). `04` left the mode at `0755`
   (`cang-workspace-disk`'s `UNIT_DIR_MODE`) for this ticket to confirm or change.

Deliver the probe (a script under the effort's notes, `podman unshare`-based, in
the shape of probe 1's commands and raw output) and the decision written into the
ticket.

## Resolution (2026-12-01)

Bob's three answers, all backed by the probe in
`notes/04-mode-variants-probe-2026-12-01.md` (script:
`notes/probe-mode-variants.sh`):

1. **Directory `0755`, image `0644`.**
2. **`0644` set explicitly**, so the caller's `umask` cannot change behaviour.
3. **No code for the empty-directory hole.**

### What the probe measured

Six combinations, each created inside the keep-id namespace so the owner is
`165536:165536` as the seam produces it:

| directory | image | caller `ls`/`stat` | caller `blkid` | create inside | `rm -rf` of the parent |
|---|---|---|---|---|---|
| 0700 | 0644 | `EACCES` | fails | `EACCES` | exit 1, survives |
| 0700 | 0600 | `EACCES` | fails | `EACCES` | exit 1, survives |
| 0750 | 0644 | `EACCES` | fails | `EACCES` | exit 1, survives |
| 0750 | 0600 | `EACCES` | fails | `EACCES` | exit 1, survives |
| **0755** | **0644** | OK, real size | **`btrfs`** | `EACCES` | exit 1, survives |
| 0755 | 0600 | OK, real size | **OK, but empty** | `EACCES` | exit 1, survives |

Three findings decided it:

- **The protection is the directory's write bit, not the mode's privacy.** Every row
  survives `rm -rf` of the parent; the mode only governs what the caller can read.
- **`0750` is `0700` in disguise** for any caller whose gid is not the mapping's -
  "other" bits are what apply - so it buys nothing while looking more permissive.
- **Image `0600` makes `blkid` lie.** At `0755`/`0600` `blkid` still exits 0 and
  prints nothing, which `probe_fs_type` reads as "no filesystem": a healthy image
  would be refused as "has filesystem type 'unknown', expected btrfs". `0644` is the
  only image mode under which every cang read-out stays honest.

So the choice is the one that keeps cang's reads in the CLI: no read-out moves into
the namespace helper, and `05` can fix the messages without adding a second exec.

### What changed

- `cang-workspace-disk` gained `IMAGE_FILE_MODE = 0o644`, applied with
  `fs::set_permissions` immediately after the file is created (so before `mkfs`,
  and regardless of `umask`); `UNIT_DIR_MODE = 0o755` stands, and both carry the
  reasoning in their doc comments.
- The failed-format cleanup now records the hole decision where the code does it: a
  failed `mkfs` leaves the directory **empty**, an empty subuid-owned directory is
  removable (measured, `notes/03`), and that costs nothing - an empty directory
  holds no image, and the next launch fills it.
- A new crate test pins both modes and both constants
  (`the_directory_and_the_image_get_the_modes_the_decisions_name`), so a later
  refactor cannot quietly hand the protection back.

### Why no keeper file

A marker inside the directory would make it never-empty, and would also redefine
"an empty directory is cang's to fill" - which `04` relies on (an empty directory is
accepted and filled) and `workspace_seed` relies on (a disk that a launch has not
created yet is the ordinary pre-launch state). The window a keeper file would close
is opened only by a failed `mkfs`, and closing it protects an empty directory.
