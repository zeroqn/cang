---
label: wayfinder:grilling
title: What replaces host-side access to a dead guest's statuses and root?
status: closed
blocked_by: [02-composition-contract]
claimed_by: "bob + pi (2026-11-29)"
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

1. **Which statuses must outlive the guest**, and through which channel. Four
   candidates now, the last one new and cheapest:
   - a host-side pull over vsock while the guest is alive (`cang exec`/attach
     already reach it) - costs nothing, but reports nothing about a guest that
     died;
   - a per-task scratch disk (a new block device - the "fewer blk" rule applies);
   - "none: a dead guest's statuses are gone";
   - **a host-visible subdirectory in the rendezvous share**
     (`02-composition-contract`'s mechanism): the guest writes its statuses
     through the same virtio-fs export it already mounts, and the host reads them
     from the per-task directory afterwards - no new device, no new channel, and
     it works after a dead guest because the file lives on the host. Say what it
     costs (a write per status update over FUSE, and a host directory per task).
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

## Resolution (2026-11-29, bob + pi)

**1. Statuses outlive the guest through the rendezvous share (Q14 = a).** Every
`/run/cang/*.status` (and the small logs that go with them) is written through the
same virtio-fs export the guest already mounts, into a **host-visible per-task
subdirectory**, so the host reads them from the task state dir after the guest is
dead. No new block device, no new channel, and `/run` stays an ordinary tmpfs
(`02-composition-contract`). Cost: one FUSE write per update - the files are tens of
bytes, written once (`scx.rs:29` `STATUS_PATH`) or periodically - against the
3.5-5.4 ms FUSE fsync measured in `notes/07`, and nothing needs an fsync because a
status is not a durability record.

The mechanism is worth stating because it is *why* this is cheap: the share is the
one thing in the design that is host-visible by construction
(`02-composition-contract`'s rendezvous directory), so "make a guest artifact
readable by the host" stops being a per-artifact integration problem.

**2. `--preserve-debug` keeps what still exists (Q15 = a).** It keeps the task
state dir, the console log and the host-visible statuses, and its help text is
rewritten to say exactly that. It does **not** materialise the tmpfs upper: that
would make every exit pay the upper's bytes and would add a failure mode to
teardown, which is where cang's cleanup has been most fragile. A task that died
with unflushed work in its root loses it - by design, and the docs say so.

**3. A dead guest's root is inspected offline, not at runtime (Q16 = c).** The farm
is read-only and identical for every task, so "look inside a dead guest's `/`" is
"look inside the image", which is reproducible from the build recipe
(`03-image-build-and-reuse`, `notes/06`) without a VM. Extending the
maintenance-VM shape (`runtime/maintenance/disk_resize.rs`, `workspace grow`) to
mount a root image stays available if a real need appears, but it is not built for
the debugging it would buy.

**4. The refusal names the alternatives (Q17 = a).** A request for something the
composition cannot preserve prints a named refusal listing what *is* preserved and
where (state dir, console log, status directory), rather than a warning or
silence: silence reads as success, and a preserved-nothing that looks preserved is
the failure this ticket exists to prevent.

**What this leaves unmeasured:** that the host-visible status writes actually land
where the host reads them (an arm in `07`), and what a status write costs when the
share is busy. Both belong to `07`'s acceptance set rather than to this decision.
