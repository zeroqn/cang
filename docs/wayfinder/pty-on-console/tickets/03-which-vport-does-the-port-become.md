---
label: wayfinder:research
title: Which vport does the PTY port become, and how does the guest address it?
status: open
blocked_by: []
claimed_by: "pi research child vport-address (agent, 2026-12-02)"
---

## Question

A console port has no name the guest can guess: the guest sees
`/dev/vport<dev>p<id>`, where `<dev>` is the virtio-console **device** index and
`<id>` is the port id within that device. cang already attaches two console
devices per managed launch (`crates/cang/src/runtime/vm/libkrun/launcher.rs:701-758`),
and the fork's `add_inout_port` returns a zero-based port index
(`deps/libkrun/src/libkrun/src/api/device_builders.rs:1027`).

Answer from sources (fork tag, kernel 7.3.1), not from memory:

- For each console device cang attaches today, what port ids exist and in what
  order, and what `/dev/vport…` node does each become? Which device index does
  the *third* device (or the second port on an existing device) get, and does
  the guest kernel number `vport` per device or globally?
- Does `PORT_NAME` (`console/console_control.rs`) reach the guest before or after
  the port's char device is created, and does an unnamed port still get a node
  (`drivers/char/virtio_console.c:add_port`)?
- Is there a stable handle other than the node name - a sysfs `name` attribute,
  a `/dev/vport…` symlink - so cang can verify it opened the *PTY* port and not
  the kernel-log port? Quote the exact path and the driver line that creates it.
- What must the host pass the guest so it can address the port (device index,
  port id) and what is the least a launch config needs to carry it?

Deliverable: `notes/03-vport-addressing.md` with the device/port/node table for
this launch's console devices, the quoted driver and fork sites, and one
recommendation (place the PTY port on the existing kernel-log device, or on its
own device) with its trade-off. Read `deps/libkrun` and `deps/libkrunfw/tarballs`
in the **main checkout** (`/home/dev/cang/cang`) - this worktree has no
submodules - and launch nothing.

