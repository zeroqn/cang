---
label: wayfinder:grilling
title: What exact `cang unshare` contract replaces `podman unshare`?
status: open
blocked_by: []
claimed_by:
---

## Question

Settle the user-facing contract that replaces `podman unshare`. The 2026-12-27
destination decision chose a new cang command, but its grammar and guarantees
need bob's decisions. Inspect the existing keep-id launcher
(`crates/cang/src/runtime/session/supervisor/identity.rs:114-137`) and the
current re-entry recipes in `docs/usage.md:204-218,820` and
`crates/cang-workspace-disk/src/workspace.rs:394,417,641`.

Decide:

- command name and placement (`cang unshare`, another top-level name, or a
  hidden/internal command), usage and help text;
- argv grammar: `cang unshare -- <command> [args...]` versus a shell string;
  working directory, environment inheritance, stdin/stdout/stderr and tty
  handling, signal forwarding, and child exit status;
- namespace shape: the same user/mount mapping as cang's keep-id launcher, or a
  narrower mapping; whether mount propagation and `--keep-caps` are included;
  whether `cang unshare -- cang disk resize ...` nests correctly;
- exact examples that replace the documented reclaim, chown, and resize
  recipes, and what error text tells users to run when they lack permission;
- whether the command is documented in `README.md`, `docs/usage.md`, and
  `docs/security.md`, and whether it is covered by a unit test and a live arm.

Record the decision in this ticket; do not implement it here.
