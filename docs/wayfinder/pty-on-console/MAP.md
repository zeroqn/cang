---
label: wayfinder:map
title: The guest PTY on a virtio-console port instead of virtio-vsock
---

## Destination

cang's interactive PTY travels over a dedicated virtio-console data port instead
of the shared virtio-vsock attach channel (guest port 50 426). bob's stated
reason is that the PTY freezes and blocks on the vsock path; the map records
that premise as **unproven** (see Notes) and makes every arm run on both
transports, so the swap is decided on evidence rather than on the forecast.

Reached when all five hold, on live guests:

- **Transport**: on a default launch the PTY's frames cross a guest vport
  (`/dev/vport<dev>p<id>`), and the managed-session
  `krun_vsock_device_add_unix_port` on 50 426 is no longer registered - read off
  a live launch, not off a diff.
- **Pressure**: on the herdr + repaint-storm arm, keys and screen stay live
  through the burst, with the trace/profile naming no parked hop and the raw log
  path recorded - and the same arm run over the vsock attach port as the
  control.
- **Frame delivery**: p50/p95 for a 4K60 (and 4K90 where reachable) paint on
  both transports, from one pinned binary + image, recorded **before** the
  default flips.
- **Lifecycle**: attach, detach then re-attach, `cang attach --force` takeover
  and the readiness gate each observed live on the pipe.
- **Gate**: `cargo fmt --check`, `clippy --all-targets --all-features -D
  warnings`, `cargo deny check`, `cargo test` and the repository-invariant
  tests pass; `README.md` and a `docs/` topic describe the new transport.

"Reached" means live guests and a green gate, never a design document alone.

## Notes

- **Destination decisions (bob, 2026-12-02):**
  - **Destination: "Console is the default PTY"** - replace the 50 426 attach
    transport with a guest vport outright, accepting the connection-lifecycle
    redesign, over the transport-agnostic freeze fix this chart recommended.
  - **Levers in scope**: console port prototype, guest pump poll loop, host
    attach path. **Not selected**: fork vsock changes.
  - **Pressure arm**: herdr + repaint storm (herdr is baked into the image,
    `nix/image/layers.nix:441`; `scripts/cang-pty-benchmark.sh` drives a real
    PTY from the host with a measured `read_gap`).
  - **Read-outs**: `CANG_ATTACH_PROFILE` counters + `--pty=trace` directions,
    `/proc` wchan census, console-vs-vsock A/B, frame-delivery fps.

- **Lever decision (bob, 2026-12-02):** fork **console**-device edits are
  allowed. The vsock exclusion above stands; what is now permitted is
  `deps/libkrun/src/devices/src/virtio/console/` only, and the first edit is the
  control-rx retry that strands `PORT_OPEN`
  ([notes/01](notes/01-console-port-transport.md) §3). Nothing else in the fork
  opens up by this answer, and the retry lives on its own fork branch
  (`wayfinder/console-rx-retry`, commit `17e1f5c8`) rather than on the pin.

- **Reading of those decisions.** The swap is the destination, so a console port
  that merely *matches* the vsock path is still the thing being built; what the
  map refuses is the freeze being *attributed* to the transport before an arm
  measures it, because a console port keeps the same guest-side blocking write
  into a credit-gated fd. "Fork vsock changes" was not selected, so
  `deps/libkrun`'s vsock device, muxer and unix-port proxy are out of bounds and
  stay as this map's A/B control; cang-side plumbing, the guest pump and the
  console device's **existing** API are in. A fork edit to the *console* device
  was neither offered nor excluded - if one turns out to be needed it comes back
  as a lever question, not as an assumption (parked in Not yet specified).

- **Forecast, read before resolving any design ticket.** The freeze premise is
  contradicted by the starting facts below: the fork's vsock proxy never parks a
  thread, and the last freeze attribution put the parked write on cang's side.
  If [01](tickets/01-console-port-carries-the-pty.md)'s console arm freezes the
  way the vsock arm does, the swap keeps its transport purpose and **loses its
  stated reason**: say that in this map, and [02](tickets/02-who-accepts-the-host-clients.md)
  through [07](tickets/07-default-flip-and-retire-the-port.md) then serve a
  transport goal only. Do not document a failed arm away.

- **Starting facts (verified 2026-12-02, HEAD `45a74767`, this checkout):**
  - The host attach path already drains the terminal off the reader's thread:
    bounded `OutboundQueue` + writer thread
    (`crates/cang/src/runtime/session/attach.rs:717-912`, shipped `e4f8bbd9`),
    so the *host* end is no longer the depth-4-channel problem.
  - Host stdin still writes under one `Arc<Mutex<UnixStream>>`
    (`attach.rs:409-424`, `:661-666`), so `Resize`/`Detach` queue behind any
    blocked data write.
  - The guest pump writes blocking into the attach connection
    (`crates/cang-guest-init/src/guest_init/runtime/session.rs:1321,1341`) and is
    fed by `mpsc::sync_channel(ATTACHED_PTY_READER_QUEUE_DEPTH = 4)`
    (`session.rs:34`, `:898`); the coalescer caps one frame at
    `ATTACHED_PTY_COALESCE_MAX_BYTES = 256 KiB` (`session.rs:36`).
  - `write_frame` is three blocking `write_all` plus `flush`, used by both ends
    (`crates/cang-attach-protocol/src/lib.rs:68-78`).
  - The fork's vsock unix-port proxy is epoll-driven and credit-gated
    (`RecvPkt::WaitForCredit`,
    `deps/libkrun/src/devices/src/virtio/vsock/unix_proxy/mod.rs:137-185`); the
    managed attach port is registered `listen = true` on the one vsock device
    (`crates/cang/src/runtime/vm/libkrun/launcher.rs:969-984`).
  - The fork's console is multiport with a per-port rx/tx queue pair
    (`2 + 2*ports`; port 1 -> queues 4/5,
    `deps/libkrun/src/devices/src/virtio/console/port_queue_mapping.rs`),
    `QUEUE_SIZE = 32` (`console/mod.rs:16`), and a port is any dup'd fd pair via
    `ConsoleBuilder::add_inout_port`
    (`deps/libkrun/src/libkrun/src/api/device_builders.rs:1027`).
  - cang already attaches two console devices per managed launch - a kernel-log
    output port, then the stdio default
    (`launcher.rs:701-758`) - so a further port or device is cang-side wiring,
    not new mechanism.
  - The pinned guest kernel supports it today: `CONFIG_VIRTIO_CONSOLE=y` and
    `CONFIG_HVC_DRIVER=y` (`deps/libkrunfw/config-libkrunfw_x86_64:1801,1797`);
    ports appear as `/dev/vport<dev>p<id>` (`drivers/char/virtio_console.c:add_port`)
    and the fork emits the vport handshake (`PORT_ADD`/`PORT_NAME`/`PORT_OPEN`,
    `console_control.rs`) and handles `PORT_READY` (`console/device.rs:200-240`).
  - A **second virtio-vsock device is impossible** in this kernel
    (`virtio_vsock_probe` -> `-EBUSY`, "Only one virtio-vsock device per guest",
    `net/vmw_vsock/virtio_transport.c:800-815`), which is the whole reason the
    console route exists rather than a second vsock device.

- **Tracker: local markdown**, this directory. Land through `main`. This effort
  lives on branch `wayfinder/pty-on-console` in worktree `../cang-pty-console`;
  a worktree carries no `deps/*` submodules, so a session that builds there must
  `git submodule update --init --recursive` first, or build in the main checkout
  and keep this one for the effort's markdown and patches.

- **One ticket per session**, except research tickets, which may run in
  parallel. A session claims a ticket by filling `claimed_by` before any work.
  **Frontier after charting**: [01](tickets/01-console-port-carries-the-pty.md) (the
  gate, `blocked_by: []`) and [03](tickets/03-which-vport-does-the-port-become.md)
  (source-only research, fired in parallel under the corpus rule: it launches
  nothing and decides no design). Every other ticket is blocked by 01, so no
  design ticket can be resolved before the gate closes.

- **Skills every session should consult**:
  `cang-live-guest-evidence-harness` (boot, delegate an arm, fresh-log check,
  kill strays), `evidence-capture-reliability` (arm discipline, counters vs
  causes), `cang-interactive-latency-and-attach-frame-delivery` (the five
  blocking hops, `--pty=trace`, the freeze arms), `cang-vsock-shared-device-and-channel-port-map`
  (which channel owns which port), `cang-cli-flag-surface-migration` (section 7,
  retiring a subsystem's surface), `cang-wayfinder-corpus-work` (this corpus).

## Decisions so far

- [Which vport does the PTY port become, and how does the guest address it?](tickets/03-which-vport-does-the-port-become.md): the port id is the builder's zero-based index and the device index is the guest's global probe order (launch-mode dependent), so the only stable handle is a **named** port discovered at `/sys/class/virtio-ports/*/name`; recommendation is a dedicated console device with one port named `cang-pty` attached before the balloon.

## Not yet specified
- **The data-port handshake itself is now the frontier, not the PTY**: a named
  data port gets `PORT_READY` and a device->guest `PORT_OPEN` but not reliably
  the guest's `PORT_OPEN`, and the guest-visible result differs by how many
  console devices a launch attaches (blocked vs silent-success) -
  [notes/01](notes/01-console-port-transport.md) §6. Either that is explained and
  fixed in the fork's console device, or the PTY port becomes a **console
  (`hvc`) port**, which never takes the gated data-port write path
  (`virtio_console.c:747-756`) and so never blocks there. Both routes are now
  candidates; which one the destination uses is a decision, not an assumption.

- **Open lever question (measured 2026-12-02)**: the fork's console device is
  **not** enough as it is. Guest->host on a named data port blocks in
  `wait_port_writable` because the device->guest `PORT_OPEN` queued on
  `PORT_READY` is stranded - `process_control_rx` runs only on the `ConsoleControl`
  eventfd and pops only while the guest has control-rx heads
  (`console/device.rs:136-142`, `console/event_handler.rs:132-137`). The fix is a
  retry of `process_control_rx()` on the control-rx queue kick (a console-device
  edit in `deps/libkrun`, ~one line). bob excluded *fork vsock* changes and never
  ruled on *fork console* changes, so this is a lever question, not an assumption:
  [notes/01-console-port-transport.md](notes/01-console-port-transport.md) §3.


- Whether the readiness gate can keep its `Hello` handshake
  (`runtime/session/supervisor/managed_ready.rs`) through a host-side listener,
  or readiness needs an out-of-band answer - after
  [02](tickets/02-who-accepts-the-host-clients.md) says who accepts.
- Whether `cang attach --force` remains a user surface when one pipe has one
  client - after 02.
- Whether `DEFAULT_ATTACH_PORT = 50 426`, `CANG_ATTACH_PORT` and
  `ManagedSessionConfig::guest_port` are retired or repurposed - after 02 and
  [07](tickets/07-default-flip-and-retire-the-port.md).
- Whether a repaint storm can reach the app-blocked shape on a console port at
  all, since it has its own backpressure and no vsock credits - after 01.

## Out of scope

- Any change to `deps/libkrun`'s virtio-vsock device, muxer or unix-port proxy:
  bob's lever list excluded "fork vsock changes" (2026-12-02). The vsock path
  stays exactly as it is and is this map's A/B control arm.
- Any change to the pinned guest kernel or firmware: `CONFIG_VIRTIO_CONSOLE` is
  already on (`deps/libkrunfw/config-libkrunfw_x86_64:1801`), and a kernel change
  belongs to the `libkrunfw-kernel-rebase` map, not this one.


- **Accept model (bob, 2026-12-02):** host-side accept (ticket 02). The worker
  owns the port fds and runs the listener at the task-dir socket, demultiplexing
  clients onto the one port; `Busy`/`ForceAttach` move host-side; a client socket
  close becomes `PORT_OPEN 0`, which the guest pump observes as `POLLHUP`; the
  guest pump stays byte-transparent (no attach-protocol header change);
  `CANG_ATTACH_PORT` / `DEFAULT_ATTACH_PORT = 50 426` / `guest_port` retire.
  Measured basis: the port is single-opener (`-EBUSY`, live `ebusy-4`) and
  detach shows up as a zero-length read (`:782-792`) and as `POLLHUP`
  (`virtio_console.c:1012-1013`).
- **Relay landed (2026-12-02):** the worker binds `<task>/pty-port.sock` and pumps
  `client <-> port` byte-transparently; `managed_ready` hands the socket to the
  caller; in the port arm the CLI's attach socket *is* that socket, so its attach
  code is unchanged. One boot measured the whole chain (the CLI's stdout carried
  the pump's `bash-5.3# … logout`, `cang` exited 0) - see
  [08](tickets/08-host-listener-the-cli-can-reach.md) and
  `notes/06`. Still open at that layer: `Busy`/`ForceAttach`/takeover, and
  interactive input through the CLI (needs a terminal).
