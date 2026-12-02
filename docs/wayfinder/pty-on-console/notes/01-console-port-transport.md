---
label: wayfinder:note
ticket: 01-console-port-carries-the-pty
---

# The console arm, live: the named port exists and carries host->guest, and guest->host blocks on the guest's own `host_connected` flag

Partial answer to [ticket 01](../tickets/01-console-port-carries-the-pty.md).
Four live arms, one pinned binary (`result-proto/bin/cang`, built from this
worktree's prototype commit), image `ghcr.io/zeroqn/cang:latest`, btrfs graphroot
at `/home/dev/disp/storage`. Nothing here was measured on the vsock control arm
yet: this note settles the *transport* half of the gate, not the freeze half.

## 1. Prototype: what was attached

An env-gated console device (`CANG_PROTO_PTY_CONSOLE=<dir>`, mirroring
`CANG_PROTO_EXTRA_DISK`) adds one console device with one **named, terminal-less**
port, `cang-pty`, whose two fds are regular files
(`<dir>/cang-pty-in`, `<dir>/cang-pty-out`) - read-only-once input, append output.
No CLI surface, no host harness, no session change: a launch without the variable
is byte-identical, and Landlock's retained-fd inventory had to learn the two files
(they are opened during device build, before the inventory runs).

## 2. Arm table

| arm | shape | result |
|---|---|---|
| 1 | proto launch, default identity | **Landlock refused the arm**: `refuses unexpected retained fd 11 -> …/cang-pty-in`; the device had attached (`krun_console_builder_add_inout_port: proto PTY complete`) and the sandbox killed the launch. Fixed by classifying those two fds. |
| 2 | same, profile probe as `dev` (uid 1000) | port **found**: `/sys/class/virtio-ports/vport2p0/name = cang-pty` (siblings `vport1p1..3` = `krun-stdin/-out/-err`); open failed `Permission denied` - the kernel creates vports `crw------- root root`, so a credential-dropped workload cannot open one. |
| 3 | same, `--root` | **host->guest works**: the 30 canned bytes of `cang-pty-in` arrive in-guest through `/dev/vport2p0` (`0000000 H E L L O - F R O M …`); **guest->host does not**: `printf >&3` parks forever, the output file stays 0 bytes. |
| 4 | same, writer in a background subshell | **the parked syscall is named**: `wchan=wait_port_writable`, `State: S (sleeping)`; a second opener gets `Device or resource busy` (one opener per vport, kernel `port_fops_open`). |

Raw: [notes/01-assets/arm3-guest-stdout.log](01-assets/arm3-guest-stdout.log),
[notes/01-assets/arm3-host-stderr.log](01-assets/arm3-host-stderr.log),
`notes/01-assets/arm2-guest-stdout.log`; the launch's own work dir was
`.scratch/pty-console/arm{2,3}` in this worktree.

## 3. Why guest->host blocks: the guest never learns the host opened the port

Read off the pinned sources (fork `v2.0.0-cang.26`; kernel from
`deps/libkrunfw/tarballs/linux-7.3.1.tar.xz`):

- A **data** port's `write()` is gated on the guest's own `host_connected` flag:
  `will_write_block()` returns `true` whenever `!port->host_connected`
  (`virtio_console.c:747-756`), and `port_fops_write` waits there - which is
  exactly the `wchan=wait_port_writable` the arm shows. **Console ports** never
  take that path (hvc writes call `send_buf` directly), so cang's existing
  console ports could not have revealed this.
- `host_connected` is set **only** by a device->guest `VIRTIO_CONSOLE_PORT_OPEN`
  control message (`virtio_console.c:1665`). The fork does queue one when the
  guest reports `PORT_READY` for a nameless-console-less port
  (`console/device.rs:221-225` -> `control.port_open(id, true)`).
- **The message is stranded.** The guest sends `PORT_READY` from inside its
  per-port init loop, *before* it fills the control rx queue
  (`virtio_console.c:2261-2271` then `2283`), so when the fork's
  `process_control_rx` runs there is no head to write into - and it pops payloads
  only `while let Some(head) = control_rx.queue.pop(mem)`
  (`console/device.rs:136-142`). The pending `PORT_OPEN` stays in
  `ConsoleControl`'s deque.
- Nothing retries it: the guest posting buffers on the device->guest control
  queue (its kick) reaches only
  `else if source == control_rxq { raise_irq |= self.read_queue_event(CONTROL_RXQ_INDEX, event) }`
  (`console/event_handler.rs:135-137`) - `process_control_rx()` runs **only** on
  the `ConsoleControl` eventfd, which fires when a message is *pushed*
  (`console/event_handler.rs:132-134`). A message pushed into an empty queue
  waits for the next push, which may never come.

So the arm's block is a **fork-side gap in the console device's control-rx
retry**, not a transport limitation: the same virtual queue carried
host->guest in 30 bytes and would carry guest->host the moment the guest's
`host_connected` is set.

## 4. What this means for the map

- **Transport half: half-proven.** A named console port appears as a vport with
  an unambiguous sysfs name (`cang-pty`, device index 2 on this launch: the
  console devices are numbered by attach order and this was the third device
  attached), and host->guest bytes cross it. Guest->host needs the one-line retry
  above (or an equivalent: retry on the queue kick) before the port is usable as
  a PTY byte pipe in both directions.
- **The needed edit is in the fork's console device**, not its vsock device.
  bob's lever list excluded *fork vsock changes* on 2026-12-02 and never offered
  *fork console changes* either way; the map parked that case in "Not yet
  specified", so it comes back as a question rather than as an assumption.
- **The freeze half is untouched.** A regular-file output fd never applies
  backpressure, so this arm cannot say anything about stalls; that needs a host
  consumer that can stop draining (FIFO or a listener) and the guest session
  pump on the port, which is the ticket's next arm.
