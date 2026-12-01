---
label: wayfinder:prototype
title: Which modes do the image directory and file take, and does the empty-directory hole need code?
status: open
blocked_by: ["01-where-the-namespace-boundary-goes"]
claimed_by: ""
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
3. **The empty-directory hole** - whether it needs code at all. Sequence the two
   writers: `recreate_with_runner` deletes then recreates (`raw_btrfs.rs:164`),
   and the `mkfs` failure path removes the file it just made (`:244`), so the
   directory can exist with nothing in it. The image is what protects the
   directory and the directory is what protects the image, so say plainly what is
   lost if the caller removes an empty directory (cang recreates it? a refusal?
   nothing?) and record that as the answer rather than inventing a keeper file
   unless the answer needs one.

Deliver the probe (a script under the effort's notes, `podman unshare`-based, in
the shape of probe 1's commands and raw output) and the decision written into the
ticket.
