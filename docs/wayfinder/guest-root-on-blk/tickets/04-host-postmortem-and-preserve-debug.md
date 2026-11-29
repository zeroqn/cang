---
label: wayfinder:grilling
title: What replaces host-side access to a dead guest's statuses and root?
status: open
blocked_by: [02-composition-contract]
claimed_by: ""
---

## Question

`05-write-regression-levers` redrew the root as a **read-only shared image plus a
tmpfs upper**, which changes what a dead guest leaves behind:

- the image is shared and never written, so there is nothing a task's root can
  show that a fresh task would not;
- everything a task wrote lives in the tmpfs upper and dies with the VM;
- and a finding from that grill: **`/run` is not a tmpfs in the guest today**.
  libkrun's init mounts `/dev`, `/proc`, `/sys`, `/sys/fs/cgroup`, `/dev/pts`,
  `/dev/shm` only (`deps/libkrun/init/init-binary/src/fs.rs:24-70`), and
  guest-init creates `/run/cang` on the root
  (`crates/cang-guest-init/src/guest_init/components/env.rs:9`). So
  `scx.status`, `nix-prep.status`, `podman-prep.status`, `fd-pressure.status`
  and `responsive.status` currently land on the task's root snapshot - a *host
  directory* the host can read after the guest is dead - and on a tmpfs upper
  they would land in RAM and vanish.

Decide:

1. **Which statuses must outlive the guest**, and through which channel: a small
   tmpfs mounted at `/run` plus a host-side pull over vsock (`cang exec`/attach
   already reach a live guest), a per-task scratch disk (a new block disk - the
   "fewer blk" rule applies), or "none: a dead guest's statuses are gone, and the
   host only ever sees what it streamed".
2. **What `--preserve-debug` means now** (`crates/cang/src/cli/mod.rs:281`,
   cleanup at `runtime/session/mod.rs:521`): keep nothing, keep the console log
   only, or materialise the upper's contents somewhere before teardown (and who
   can afford that at every exit).
3. **What replaces a host `find`/`read` over a dead root** for debugging, given
   an unprivileged host cannot loop-mount a raw image: a maintenance VM
   (`runtime/maintenance/disk_resize.rs` is the existing shape), root, or a
   documented "not supported".
4. **The refusal.** What cang prints when a user asks for a preserved root that
   the new composition cannot give them.

Answer with the chosen channel per status class, the new meaning of
`--preserve-debug`, and the one live check that proves a dead guest's statuses
are readable.
