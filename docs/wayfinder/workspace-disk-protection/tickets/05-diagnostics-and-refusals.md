---
label: wayfinder:grilling
title: Which diagnostics and refusals survive the image becoming owner-only?
status: open
blocked_by: ["03-what-the-path-contract-becomes"]
claimed_by: ""
---

## Question

Several messages and read-outs today assume the caller can open the image. Walk
each one and decide what it becomes, with the exact new text where it changes:

- `raw_btrfs.rs:272` - the too-small refusal tells the user to `truncate -s ...`,
  which cannot work on a file they cannot open. It must name `cang disk resize`.
- `raw_btrfs.rs:257` `validate_existing`'s size report, and
  `workspace_grow.rs:168` `validate_for_report` - both stat the image to print a
  size; say whether that stays a plain-`stat` read (only possible at 0755, per
  `02`) or moves into the namespace.
- `workspace_grow.rs:242` `grew_line` / `:260` `refused_line` - the auto-grow
  messages, including the host-headroom refusal, which must keep naming real
  numbers.
- `cang disk resize` (`disk_resize.rs:154`) - what it prints before, during and
  after a grow it cannot verify from the caller's side.
- `cang workspace status` / `cang ps` - do they touch the image at all, or only
  the lease and the per-task records?
- `--preserve-debug` and any post-mortem copy: does anything copy or read the
  image from the host after a guest dies?
- The trap in probe 4: the caller's `test -e` returns false for an intact image.
  Nothing cang prints may say "missing" for a path it merely could not reach -
  say which error (EACCES vs ENOENT) each message is keyed on.
