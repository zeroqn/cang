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

## 5. Correction, arm 6: the retry alone does not fix it

The control-rx retry (§3's second half) is now built into the measured binary
(fork branch `wayfinder/console-rx-retry`, commit `17e1f5c8`, reached through the
documented fork edit path, `nix build .#cang --override-input libkrun-src
"git+file://$PWD/deps/libkrun"`, which is the only way a submodule edit reaches a
`nix build` - `nix/pkgs/workspace-src.nix:20-23`). Re-run of the same probe:

- host->guest: still works, 30 bytes.
- guest->host: **still parks**, `wchan=wait_port_writable`, output file 0 bytes.

And that makes §3's causal story **wrong in at least one link**, because the arm
also shows the port's I/O threads *did* start: host->guest is delivered by the
fork's rx thread (`Port::start` is called only from
`console/device.rs:252-279`, on the guest's `PORT_OPEN`), so the guest's
`PORT_OPEN` reached `process_control_tx`, both threads exist, and the pending
`PORT_OPEN`->guest was delivered (the vport has its `name`, pushed immediately
after it). With `host_connected` therefore true, `will_write_block()` can only be
blocking on **`port->outvq_full`** (`virtio_console.c:758-767`) - i.e. the guest
has no free out-queue descriptor and the fork never returns a used one: the
tx thread is either parked without a kick reaching it, or it pops a head and
never completes it.

That is now the open question, and it is not answerable from source alone:
the next arm instruments the fork's console device (port start, every control
event, every tx pop/used-return) and boots once with `--preserve-debug`, instead
of inferring a third time. The retry commit stays (it removes a genuine stranding
path for a message pushed into an empty control queue) but it is **not** proven
to be the fix for this arm, and it must not be presented as one.

## 6. Arms 7-10: instrumented, and the handshake turns out to be launch-dependent

The fork's console device now carries a temporary `CANG_PROTO_CONSOLE_TRACE`
trace (port start, every control command, every control-rx outcome, every queue
kick, every tx head) - fork commit `c6e786b6`, still on
`wayfinder/console-rx-retry`, still **temporary**. The trace reaches the worker
only because `helper_env` passes `CANG_PROTO_CONSOLE_TRACE` through, and the fork
edit reaches the build only through the `--override-input libkrun-src` route
(§5). Arm 7/8 (`--preserve-debug`, `--log-level trace`) read the fork's own
log at `tasks/<task>/helper.stderr.log`.

What the trace proved, with the default console still attached (arms 9/10):

- Our port **does** start, both directions: `port start id=0 input=true
  output=true` - the only port in the launch with both halves.
- The guest's `PORT_READY` arrives (`control cmd id=0 event=3 value=1`) and the
  device pushes the open (`push open id=0 value=true`), so the device side of the
  handshake happens.
- **No `tx head` and no `Tx add used` line ever belongs to our port** - the
  guest's 23-byte write never enters the device; the guest blocks before it
  hands a descriptor over (`wchan=wait_port_writable`).

Then arm 10 removed the ambiguity the trace could not resolve - two console
devices share one VMM process, so a control payload or tx head cannot be
attributed to either - by attaching **only** the proto console device
(`configure_console` returns early when `CANG_PROTO_PTY_CONSOLE` is set). That
changed the result:

- `port start`: **no line at all** - the port's I/O threads never start.
- The guest **never sends `PORT_OPEN`**: the trace shows `DEVICE_READY` and
  `PORT_READY` only, no `event=6`.
- host->guest delivers **nothing** (the read returns no bytes).
- and the guest's write **returns `rc=0`** with nothing drained: the guest is
  told the host is connected, queues the bytes, and nobody ever serves the queue
  - a silent black hole rather than the earlier block.

So the same port code yields *three different* guest-visible behaviours
(blocked / silent-success) depending on how many console devices the launch
attaches, and the `PORT_OPEN` direction guest->host is not reliably delivered.
That is the open question, stated as a question and not as a cause:

> Why does a named data port on a dedicated console device get `PORT_READY` and
> a device->guest `PORT_OPEN`, but not the guest's own `PORT_OPEN`, while the
> same port on a launch that also carries the default console does get it?

Nothing in §5's reasoning should be quoted as settled. What *is* settled across
all four arms: a named port is addressable and unambiguous
(`/sys/class/virtio-ports/*/name`, §2), the vport is `0600 root` and
single-opener, and the guest's write path is gated on the guest's own
`host_connected` flag - which is why a data port can block *or* silently drop
depending on the handshake, whereas cang's existing console ports never can.

Raw logs: `notes/01-assets/` (arms 2, 3, 6) and the preserved task dirs
`/home/dev/disp/cang/cang-pty-console/tasks/cang-pty-console-{987079,987520,
998536,1008801}/`.

## 7. A repeat pair, and why the trace still cannot say who sent what

Two more boots (`ctl-A`, `ctl-B`, 2026-12-02 16:56, one binary,
`CANG_PROTO_PTY_CONSOLE` set, `CANG_PROTO_KEEP_DEFAULT_CONSOLE` **not** in that
binary yet, so both ran the skip shape):

| read-out | ctl-A | ctl-B |
|---|---|---|
| named port | `vport1p0 = cang-pty` | identical |
| host->guest 30 bytes | delivered | delivered |
| guest->host write | **blocked**, `wchan=wait_port_writable` | **blocked**, same |
| fork `port start id=0 input=true output=true` | present | present |
| `tx head` / `Tx add used` for our port | 0 / 0 | 0 / 0 |
| output file | 0 bytes | 0 bytes |

**So the guest->host block is reproducible, not flaky**: two consecutive boots
agree byte for byte on every read-out. The single divergence on record is arm 10
(`port start` absent, write returned `rc=0`), and two later boots of the same
shape did not reproduce it - one unreproduced anomaly, not a reliability story.

**But attribution is still impossible, and this is the thing to fix next.** Two
readings of the trace are equally consistent and only a per-device tag separates
them:

1. the `event=6 value=1` / `value=0` pair in the trace is **ours**, the guest
   opened our port (so `port start`) and then closed it - `host_connected`
   returns to false, `will_write_block()` is true, and the block is explained
   entirely inside the guest; or
2. that pair belongs to the **managed kernel-log console device**, which shares
   the process and also has a port 0 whose `hvc` guest side opens and closes it -
   in which case `host_connected` never changed and the block is `outvq_full`
   with the fork's tx thread never seeing a descriptor.

The skip arm never gave isolation either: a managed launch attaches the
kernel-log console device **and** (`guest-kernel-console.log` in every task dir,
`launcher.rs:706-739`) that device survives the skip, so the census shows two
`device=0x0003` entries (`virtio0`, `virtio1`) and our port is `vport1p0`. The
next arm therefore has to label the trace per console device (pass the device's
port count or an index into `Console`/`ConsoleControl`), not remove devices.

## 8. Solved: the guest->host block was the fork mapping input EOF to `PORT_OPEN 0`

With the control trace tagged per console device (`dev=cang-pty:in=true:out=true`
vs the kernel-log device's `dev=<none>:in=false:out=true`), the ambiguous
`event=6` pair resolves: **it is ours** - the guest opens the port (value 1) and
later closes it (value 0). And one further change settled the whole thing: the
arm's input became a **FIFO held open by a writer** instead of a regular file.

| arm | input | `port start` | guest write | bytes in `cang-pty-out` |
|---|---|---|---|---|
| tag-1 | regular file | absent | blocked, `wait_port_writable` | 0 |
| fifo-1 | FIFO (writer held open) | **present** | **`rc=0`** | **`GUEST-WROTE-ON-CANG-PTY` (23 bytes)** |

Mechanism, from the fork's own code: the rx thread treats a host input read that
returns 0 as **EOF** and, after signalling, pushes `control.port_open(port_id,
false)` and returns (`console/process_rx.rs:59-70`). The guest honours that
(`virtio_console.c:1665-1673` sets `host_connected` from the message), so
`will_write_block()` becomes true (`:747-756`) and the guest's next write parks in
`wait_port_writable` - which is exactly what every file-backed arm measured.
A regular file always EOFs once its bytes are consumed, so the port was
"closed" by the host before the guest ever wrote. A FIFO with a writer alive
never EOFs, the port stays open, and the tx thread drains the guest's bytes into
the output fd.

So: **the transport is green in both directions, and the earlier block was an
arm defect (a file for a live channel), not a device defect.** Two consequences
worth carrying:

- The product's host side must be a long-lived duplex channel (unix socketpair /
  PTY / FIFO), never a file. That was always going to be true of a PTY carrier,
  and now it is measured rather than assumed.
- The EOF->`PORT_OPEN 0` mapping is *correct semantics* for a closed peer, so an
  attach client dying will close the guest port cleanly - which is the behaviour
  ticket 02 has to design around (close-as-detach becomes close-port-as-detach).

Unreproduced and out of scope for this conclusion: arm 10's `rc=0`-with-no-drain
(silent black hole) - its launch had no `port start` and its write never reached
the device, i.e. the same EOF close seen from the other side.

## 9. The freeze half: a console port stalls per direction, not per session

Arm `stall-3`, 2026-12-02. The host held the port's **output** end open but never
read it (fd kept, no `read()`), and the input end was a FIFO held by a writer
(§8's rule). The guest ran `probe-freeze.sh`: one long-lived `cat <&4` reader
logging into `/workspace`, a heartbeat process, and a writer pushing 4 KiB
chunks.

| phase | chunks the writer got through | guest heartbeat | markers delivered to the guest reader |
|---|---|---|---|
| 25 s with the sink undrained | **24** (~98 KiB, then parked) | 16 lines | `MARKER-1` (queued before launch) |
| `MARKER-2` written **while the writer was parked** | 24 (no progress) | ~22 lines | **`MARKER-2` arrived** |
| after the host drained **153,563 bytes** | **61** and continuing | alive | `MARKER-3` arrived |

So on a console data port:

- **Backpressure is real and per-port.** An undrained host sink parks the guest
  writer at ~98 KiB - the host FIFO (64 KiB) plus the in-flight tx descriptors -
  and the same writer resumes when the host drains. Nothing is dropped silently
  in this regime (contrast arm 10).
- **A parked writer does not park the guest.** The heartbeat process kept
  ticking through the stall; the VM and every other guest process ran.
- **A parked writer does not park the read direction.** `MARKER-2` was written
  into the host input *while the guest's writer was blocked* and the guest's
  reader received it. The two directions are separate guest queues driven by
  separate fork threads, so one direction's stall cannot back-pressure the
  other.
- Device side, same boot: `PORT_OPEN` arrives once and **no close** follows while
  the host input stays open (the §8 EOF rule, seen from the other side), the
  port starts, and the tx thread popped 215 descriptors across the stall and the
  drain - i.e. it retried and re-queued rather than dropping.

**Why this matters for the map:** the attach path's freeze is a property of *one
shared stream* (control and 60 fps frames multiplexed on the vsock connection's
`FrameSink`/`ControlSink`, notes 02/03), where one blocked hop stops everything.
A console port gives each direction its own virtqueue and its own fork thread
per port, so the coupling that makes the vsock path freeze whole-frame is
structurally absent. What is *not* measured yet is the vsock A/B under the same
stall arm - that needs the pump on the port (tickets 02/05) and is the honest
remaining gap, not a claim.
