---
label: wayfinder:task
title: Frame delivery at 4K60/90 on both transports, from one pinned binary
status: open
blocked_by: ["01-console-port-carries-the-pty"]
claimed_by: ""
---

## Question

The swap must not cost frame delivery. Measure the requirement in its own units
on **both** transports, from one pinned binary + image, one out-dir per attempt:

- **4K60 and 4K90 paint**: p50/p95 arrival for a full-screen repaint, with the
  coalescer's cap in play (`ATTACHED_PTY_COALESCE_MAX_BYTES = 256 KiB`,
  `crates/cang-guest-init/src/guest_init/runtime/session.rs:36`) - the console
  port frames in 32-slot queues (`deps/libkrun/src/devices/src/virtio/console/mod.rs:16`),
  the vsock path in whatever credits the muxer allows
  (`unix_proxy/mod.rs:137-185`).
- **Sustained stream**: a redraw storm for a fixed window, reporting p50/p95 and
  the worst single gap, not throughput - the requirement is latency, and
  `scripts/cang-pty-benchmark.sh --require-guest-profile` already drives the host
  side of it.
- **Control-frame latency under backlog**: `Resize` and `Detach` must not queue
  behind megabytes of data. Today host stdin writes under one
  `Arc<Mutex<UnixStream>>` (`crates/cang/src/runtime/session/attach.rs:661-666`);
  report the measured delay on both transports before
  [06](06-host-attach-single-poll-set.md) changes anything.
- **Terminal-state restore**: the guest replays a normalized viewport on attach;
  confirm a coalesced 256 KiB batch does not change the replay's fidelity on the
  console port.

Deliverable: `notes/04-frame-delivery-parity.md`, one row per (transport,
requirement), raw log paths, and a verdict per requirement: console >= vsock,
console < vsock (with the number), or unmeasurable (with the reason). If a
requirement is missed on the console port, the map's Destination keeps that arm
open rather than relaxing it.


**Resolved on the frame path, 2026-12-02.** `cang attach` already sends its
terminal size as `Frame::Resize` immediately before `Attach`, and the pump applies
a pre-`Attach` resize (PTY winsize + terminal state) - now pinned by a VM-free test
(`a_resize_before_attach_reaches_the_pty_and_the_session_starts_attached`). The
`24 80` seen on the arm was the pre-attach default: that launch had no terminal to
read a size from. See [notes/04](../notes/04-initial-terminal-size.md).

Remaining: one live run with a real terminal, which the arm harness cannot provide
(the same gap [06](06-a-host-listener-the-cli-can-reach.md) records).
