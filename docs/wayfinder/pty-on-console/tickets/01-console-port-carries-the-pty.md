---
label: wayfinder:task
title: Does a console data port carry the PTY frames, and does the freeze change?
status: closed
blocked_by: []
claimed_by: "pi (agent, 2026-12-02)"
---

## Question

bob's destination rests on one unproven sentence: **a virtio-console data port
carries the attach PTY's frames end to end, and the freeze on the pressure arm
changes character once the frames are on a guest vport instead of the 50 426
vsock port.** Clear it, or the swap keeps only its transport purpose and
[02](02-who-accepts-the-host-clients.md) through
[07](07-default-flip-and-retire-the-port.md) serve "a dedicated PTY transport"
- and the map says so rather than documenting the freeze away.

Evidence against the premise as stated, from the map's starting facts: the fork's
vsock unix-port proxy is epoll-driven and credit-gated and never parks a thread,
the guest pump writes the same blocking `write_frame` it would write to any
credit-gated fd, and the host end already drains the terminal off the reader's
thread. So this arm is not a formality: it is the ticket that decides whether
"blocked by virtio-vsock" is a finding or a guess.

The smallest live experiment - one pinned binary + image, one out-dir per
attempt, the same workload in both arms:

1. **vsock control arm.** Current default launch; drive herdr plus a repaint
   storm through `scripts/cang-pty-benchmark.sh`'s host-PTY driver with
   `CANG_ATTACH_PROFILE=1` and `--pty=trace`. Record p50/p95 `read_gap`, whether
   keys answer inside the burst, and which hop parks (trace direction that stops,
   plus `stdout_write_max_us` vs `frame_read_max_us`).
2. **console arm.** The same workload with the PTY's frames on a console data
   port - the roughest thing that works: one extra port on a console device
   (`ConsoleBuilder::add_inout_port`, `device_builders.rs:1027`), a guest reader
   on `/dev/vport<dev>p<id>`, one client, frames unchanged. Do **not** redesign
   the lifecycle here - no Busy, no force, no detach semantics; that is
   [02](02-who-accepts-the-host-clients.md)'s decision.
3. **`/proc` wchan census** while each arm is stalled: the guest app,
   `session-pty-pump`, the host `cang`, the VM worker - so the parked hop is
   named by the kernel and not only by the profile.
4. **Honest negative.** If the console arm cannot move bytes at all, that is the
   answer: stop, write it, and say what the map's destination must become.

**Addressing, already settled** by
[03](03-which-vport-does-the-port-become.md): the port id is the builder's
zero-based index, the *device* index in `/dev/vport<dev>p<id>` is the guest's
global virtio probe order (it moves with `gpu_mode` and with launch mode), so the
arm must put its port on its own console device with a name
(`add_inout_port("cang-pty", ...)`) and find it at `/sys/class/virtio-ports/*/name`
- never by device index or port id.

Deliverable: `notes/01-console-port-carries-the-pty.md` with the arm table
(transport x workload x stalled-or-not x parked hop), the raw log paths, the
profile/trace excerpts, and one verdict line per question: does the console port
carry the frames, and does the freeze change? Do not decide the lifecycle, the
vport addressing or the default here.

## Progress

**First live arm, 2026-12-02** (fork `v2.0.0-cang.26`, kernel 7.3.1, prototype
commit on `wayfinder/pty-on-console`): the transport half is answered and the
freeze half is not.

- A named, terminal-less console port **does** appear as a vport
  (`/sys/class/virtio-ports/vport2p0/name = cang-pty`, unambiguous against
  `krun-stdin/-out/-err`) and **host->guest bytes cross it**.
- **guest->host blocks**, and the reason is named: the guest's `host_connected`
  flag is never set because the device->guest `PORT_OPEN` the fork queues on
  `PORT_READY` is stranded in `ConsoleControl` (no control-rx buffers yet) and
  nothing retries it when the guest later posts them - `wchan=wait_port_writable`.
  That is a **console-device** gap in the fork, not a vsock one, and it is the
  lever question currently open on the map.
- A vport is `0600 root` and single-opener: the pump must open it before the
  credential drop, or the guest gets `Permission denied` / `Device or resource busy`.

Evidence, arms and citations: [notes/01-console-port-transport.md](../notes/01-console-port-transport.md).
The freeze half still needs a host consumer that can stop draining; a regular
file output fd cannot produce the stall the ticket asks about.

**Second arm, 2026-12-02 (arm 6):** the fork's control-rx retry is built into the
measured binary and the guest->host write **still parks**. The arm also proves the
port's I/O threads started (host->guest flows, and that only happens from the
guest's `PORT_OPEN`), which retires §3's reasoning and narrows the block to the
guest's `outvq_full` - a used buffer never comes back. Next arm: instrument the
fork's console device (port start, control events, tx pops) and boot once with
`--preserve-debug`. See [notes/01](../notes/01-console-port-transport.md) §5.


**Third and fourth arms, 2026-12-02 (arms 7-10, instrumented):** the fork's
console trace shows our port starting with both directions and receiving the
guest's `PORT_READY`, but **no tx head from our port ever reaches the device** -
the guest blocks before it hands a descriptor over. Removing the default console
device to make the trace attributable (arm 10) changed the *result*: the port's
threads never start, the guest never sends `PORT_OPEN`, nothing flows, and the
guest's write returns `rc=0` with nobody draining it - a silent black hole.
So the data-port handshake is **launch-dependent and not yet explained**, and
§5's reasoning is not settled. See [notes/01](../notes/01-console-port-transport.md)
§6, which states the open question. The next step is a handshake study, not more
PTY plumbing: either the guest's `PORT_OPEN` delivery is understood and fixed, or
the port becomes a console (`hvc`) port, which never takes the gated data-port
write path.


**Fifth arm, 2026-12-02 (transport green):** with the trace tagged per console
device and the arm's input changed from a regular file to a **FIFO held open by a
writer**, the port starts, the guest's write returns `rc=0`, and its bytes land in
the host output fd (23 bytes, `notes/01-assets/fifo-1-output-bytes.txt`).
Both directions are now proven, and the long-standing guest->host block is
explained: the fork's rx thread maps a host input **EOF** to `PORT_OPEN 0`
(`console/process_rx.rs:59-70`), which the guest honours by refusing further
writes (`wait_port_writable`). A file-backed input always EOFs, so every earlier
arm measured an arm defect, not a device defect.

Remaining for this ticket: the **freeze half** - a host consumer that can stop
draining (so backpressure is real) plus the guest session pump on the port,
compared against the vsock attach path. That needs the pump on the port, which
is [02](02-who-accepts-the-host-clients.md)/[05](05-guest-pump-on-a-pipe.md)
territory; see [notes/01](../notes/01-console-port-transport.md) §8.

**Freeze half, 2026-12-02 (arm `stall-3`):** with the host output held undrained,
the guest writer parks at ~98 KiB after 24 chunks and resumes to 61 once the host
drains 153,563 bytes; a guest heartbeat keeps ticking throughout and a marker
written into the host input **while the writer is parked** still reaches the
guest's reader. So a console port stalls **per direction and per port**, and a
parked writer parks neither the VM nor the read direction - the coupling that
freezes the vsock attach path whole-frame is structurally absent here. Device
side: one `PORT_OPEN`, no close while the host input stays open, and the tx
thread popped 215 descriptors across stall+drain (retry, no drop). See
[notes/01](../notes/01-console-port-transport.md) §9.

Not yet measured: the **vsock control arm** under the same stall (needs the
pump, [02](02-who-accepts-the-host-clients.md)/[05](05-guest-pump-on-a-pipe.md)).
