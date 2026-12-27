---
label: wayfinder:grilling
title: What exact `cang unshare` contract replaces `podman unshare`?
status: resolved
blocked_by: []
claimed_by: "pi (2026-12-27)"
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

## Answer

Settled with bob on 2026-12-27:

- **Name and grammar:** top-level public command `cang unshare -- <command>
  [args...]`. The `--` separates cang's arguments from the child argv; no shell
  string is parsed. Document examples include `cang unshare -- rm -rf PATH`,
  `cang unshare -- chown -R 1:1 PATH`, and `cang unshare -- cang disk resize
  --workspace-disk ./work 100G`.
- **Namespace:** reuse `KeepIdLauncher::namespace_args()` unchanged:
  `--user --mount --fork --kill-child --propagation private`, the full uid/gid
  maps (inner 0 -> caller subuid, caller uid identity, upper subuid range),
  `--setuid 0 --setgid 0 --keep-caps`. A nested `cang disk resize` detects the
  existing user namespace and skips its own wrap.
- **Execution:** direct exec of the child argv, no shell; inherit working
  directory, environment, stdin/stdout/stderr, and tty; forward SIGINT/SIGTERM
  to the child; exit with the child's status. `unshare --forward-signals` is
  available on this host and can carry signal forwarding.
- **Visibility and documentation:** public top-level command in `cang --help`,
  documented in README/usage/security, named in workspace-disk and image
  errors. Replace `podman unshare` in docs/usage.md:204-218,820,
  docs/security.md:69, docs/maintenance.md:550, the 2026-12-01 workspace-disk
  design note, `crates/cang-workspace-disk/src/workspace.rs:394,417,641`,
  `persistent_disks/workspace.rs:154,270`, and smoke remediation text. Add CLI
  parse tests and one live arm for reclaim, chown, and resize.
