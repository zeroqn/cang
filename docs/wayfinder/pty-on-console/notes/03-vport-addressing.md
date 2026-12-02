---
label: wayfinder:note
ticket: 03-which-vport-does-the-port-become
---

# Which vport the PTY port becomes: the port id is the builder's zero-based index, the device index is the guest's global virtio probe order, and the port *name* in sysfs is the only stable handle

Answer to [ticket 03](../tickets/03-which-vport-does-the-port-become.md). Sources, no VM
launched and nothing built:

- **fork tag `v2.0.0-cang.26`** (`git -C /home/dev/cang/cang/deps/libkrun describe --tags`,
  rev `8bb3eb6147ccdfc18354f231157accd541a51861`). Every `deps/libkrun` citation below
  is that tag; a citation without the tag is a cang or kernel cite.
- **guest kernel** extracted from `deps/libkrunfw/tarballs/linux-7.3.1.tar.xz`
  (`tar -xJf … --wildcards 'linux-7.3.1/drivers/char/virtio_console.c' -O`). Kernel cites
  are paths under `linux-7.3.1/`. **Discrepancy recorded, not resolved**:
  `deps/libkrunfw/Makefile:1` says `KERNEL_VERSION = linux-7.3.6` and the checkout has no
  7.3.6 tarball, so the shipped firmware is built from a tree this note did not read; the
  ports/cdev/sysfs machinery below has the same shape in both (it is untouched by the
  hardened patch set), but a citation to "the pinned kernel" is 7.3.1 here.
- **cang** at the main checkout's HEAD, read-only.

## 1. The table: this launch's console devices, ports and nodes

cang attaches, in this order and unconditionally
(`crates/cang/src/runtime/vm/libkrun/launcher.rs:447-457`, body `:701-759`):

| # | device, in attach order | cang call | port id | port name | console port? | guest node | sysfs name file |
|---|---|---|---|---|---|---|---|
| 1 | **kernel-console device** (managed launches only) | `add_inout_port("", None, Some(console_log))`, `launcher.rs:723-731` | 0 | `""` → none | **no** | `/dev/vport0p0` | absent |
| 2 | **default console device** | `add_default_console(0, 1, 2)`, `launcher.rs:747-751` | 0 | `""` → none | **yes** (hvc0) | `/dev/vport1p0` exists but is **unopenable** (`ENXIO`) | absent |
| 2 | ” | ” | 1 | `krun-stdin` | no | `/dev/vport1p1` | `/sys/class/virtio-ports/vport1p1/name` |
| 2 | ” | ” | 2 | `krun-stdout` | no | `/dev/vport1p2` | `…/vport1p2/name` |
| 2 | ” | ” | 3 | `krun-stderr` | no | `/dev/vport1p3` | `…/vport1p3/name` |

Read that table with four qualifiers, all of them load-bearing:

- **The device numbers 0 and 1 are this launch's, not the console's.** They are the
  guest's global virtio device indices (§2), so they are `0` and `1` only because
  `gpu_mode` defaults to `Off` (`runtime/launch/plan.rs:597`) and the GPU device is the
  only thing cang attaches before the consoles (`launcher.rs:447-454`). With
  `--gpu drm` the two console devices are indices **1 and 2**, and every number in the
  table shifts by one. The rest of a default launch, in attach order (`launcher.rs:546-576`):
  virtio-fs rootfs, one virtio-blk per disk (the root image is one), vsock, net (only when
  `network_mode == Passt`, and the default is `Tsi`, `runtime/launch/plan.rs:595`), rtc,
  balloon.
- **Ports 1..3 of device 2 exist only when the worker's stdio are not terminals.**
  `add_default_console` appends `krun-stdin`/`-stdout`/`-stderr` only for a non-tty fd
  (`deps/libkrun/src/libkrun/src/api/device_builders.rs:1159-1171`); a managed launch
  gives the worker `/dev/null` stdin and two log *files* (`runtime/session/supervisor/command.rs:92-100`),
  so the 4-port shape is what a managed guest gets, while an interactive `cang run` in a
  terminal gets the 1-port shape.
- **Device 1's port 0 is a console port and therefore is not usable as a data port**:
  the guest driver refuses `open()` on it (`virtio_console.c:1068-1075`, quoted in §6),
  and the guest reaches it as `/dev/hvc0` instead.
- **The two options this ticket compares**, on the same launch:
  a second port on device 1 becomes **`/dev/vport0p1`** (port id 1, name whatever cang
  passes); a third console device appended *immediately before the balloon* becomes a
  device with the launch's highest console index — 5 on the default launch above (GPU off,
  TSI networking, no extra disk), plus one per extra disk and plus one with a passt net
  device — so `/dev/vport5p0` as this launch stands, and it shifts no existing device index. A third console device inserted next to the others
  instead becomes index 2 and shifts the rootfs, every disk, vsock, net and rtc by one;
  §8 explains why that is the one placement to avoid.

## 2. Where the `<dev>` in `vport<dev>p<id>` comes from

Both halves of the name are fixed by one line in the driver:

```c
	port->dev = device_create(&port_class, &port->portdev->vdev->dev,
				  devt, port, "vport%up%u",
				  port->portdev->vdev->index, id);
```
`drivers/char/virtio_console.c:1432-1434` (the `add_port` body, `:1385-1492`).

`vdev->index` is a **per-guest, global virtio device index**, not a console index and not
a per-driver index:

```c
	/* Assign a unique device index and hence name. */
	err = ida_alloc(&virtio_index_ida, GFP_KERNEL);
	…
	dev->index = err;
	err = dev_set_name(&dev->dev, "virtio%u", dev->index);
```
`drivers/virtio/virtio.c:546-552` (`register_virtio_device`). One `ida` for every virtio
device, allocated at the end of a successful probe, so the number is the device's **probe
order among all virtio devices**. The guest kernel numbers `vport` per device for the
`<dev>` part and per port for the `<id>` part, and the pair is unique in the guest — there
is no global port counter.

Consequence for cang: the `<dev>` of a console device is a function of (a) cang's attach
order and (b) whether the GPU was attached, and **nothing in the fork can report it back**
(§7). Any design that wants the guest to compute `vport<dev>p<id>` itself is guessing.

How the order survives into the guest: the fork emits one ACPI device per virtio-mmio
device, in attach order, named `VR00`, `VR01`, … with `_UID = i`
(`deps/libkrun/src/arch/src/x86_64/acpi.rs:97-110`), and cang already treats that order as
a boot contract — `launcher.rs:1073-1076` ("It is attached last on purpose: the MMIO
device manager numbers devices (and their IRQs) in registration order, and the guest's
boot contract already depends on that order") and the test that pins the balloon last
(`runtime/vm/libkrun/tests.rs:812-818`). **Inference, unverified:** that the kernel's
`virtio_mmio` probe completes in DSDT order, so that `vdev->index` equals the attach
index. It is the assumption cang's existing comments already rely on; it has not been
read off a live guest in this ticket (one read-out would settle it: `cat
/sys/class/virtio-ports/*/uevent` plus `ls /sys/bus/platform/devices/VR*`).

## 3. Where the `<id>` comes from: the builder's zero-based port index

The fork never renumbers ports. `add_inout_port` returns the index it is about to store,
and that index *is* the port id:

```rust
    pub fn add_inout_port(
        &mut self,
        name: &str,
        input_fd: Option<BorrowedFd<'a>>,
        output_fd: Option<BorrowedFd<'a>>,
    ) -> Result<u32, VmmError> {
        let index = self.ports.len() as u32;
```
`device_builders.rs:1028-1034` (the push is `:1051-1056`, `terminal: None` at `:1055`).

`build()` hands the vector to `Console::new`, which zips the *position* into the port id:

```rust
        let ports: Vec<Port> = zip(0u32.., ports)
            .map(|(port_id, description)| Port::new(port_id, description))
            .collect();
```
`deps/libkrun/src/devices/src/virtio/console/device.rs:87-88`. It also publishes the count
as `max_nr_ports`:

```rust
        let config = VirtioConsoleConfig::new(cols, rows, ports.len() as u32);
```
`device.rs:95`. On `VIRTIO_CONSOLE_DEVICE_READY` the host offers every port id:

```rust
                    for port_id in 0..self.ports.len() {
                        self.control.port_add(port_id as u32);
                    }
```
`device.rs:205-207`, and the guest takes the id verbatim — `add_port(portdev, virtio32_to_cpu(vdev, cpkt->id))`,
`virtio_console.c:1629`, rejecting anything `>= max_nr_ports` at `:1620-1628`.

So **the port set is fixed at `build()` time** and the third device's `max_nr_ports` is
its own port count — a port cannot be added to a live device, only to a builder before
`define_device`.

The queue layout agrees, which is the check that `<id>` means the same thing on both
sides: the fork maps port 0 to queues 0/1 and port `i>=1` to `2+2i`/`2+2i+1`, with the
control pair at 2/3 (`console/port_queue_mapping.rs:7-17`, `device.rs:28-29`), and the
guest builds exactly that — port 0 from `vqs[0]/vqs[1]`, control from `vqs[2]/vqs[3]`, and
port `i>=1` from `vqs[2+2i]` (`virtio_console.c:1932-1945`). `QUEUE_SIZE = 32`
(`console/mod.rs:16`), so each port costs a 32-slot in/out pair.

## 4. When the char device appears, relative to `PORT_NAME` (ticket question 2)

The cdev and the class device are created **before the port is announced to the host at
all**, in `add_port`, in this order:

```c
	port->cdev = cdev_alloc();
	…
	devt = MKDEV(portdev->chr_major, id);
	err = cdev_add(port->cdev, devt, 1);
	…
	port->dev = device_create(&port_class, &port->portdev->vdev->dev,
				  devt, port, "vport%up%u",
				  port->portdev->vdev->index, id);
```
`virtio_console.c:1417-1434`, and only then, at the end of the same function:

```c
	/*
	 * Tell the Host we're set so that it can send us various
	 * configuration parameters for this port (eg, port name,
	 * …
	 */
	send_control_msg(port, VIRTIO_CONSOLE_PORT_READY, 1);
```
`virtio_console.c:1478-1483`. `PORT_NAME` is handled much later and creates nothing but a
sysfs attribute group:

```c
	case VIRTIO_CONSOLE_PORT_NAME:
		…
		/*
		 * Since we only have one sysfs attribute, 'name',
		 * create it only if we have a name for the port.
		 */
		err = sysfs_create_group(&port->dev->kobj,
					 &port_attribute_group);
		…
			kobject_uevent(&port->dev->kobj, KOBJ_CHANGE);
```
`virtio_console.c:1685-1725`.

So: **the node exists first, before `PORT_READY`, long before `PORT_NAME`** — and **an
unnamed port still gets a node**, because `device_create` runs unconditionally. What an
unnamed port does *not* get is the `name` attribute (no `PORT_NAME` is ever sent for it:
the fork sends one only when the name is non-empty, `device.rs:227-231`), which is why
`/sys/class/virtio-ports/vport0p0/` has no `name` file while `vport1p1/` does.

The node is populated by devtmpfs, which the pinned kernel mounts itself
(`deps/libkrunfw/config-libkrunfw_x86_64:1417-1418`, `CONFIG_DEVTMPFS=y` +
`CONFIG_DEVTMPFS_MOUNT=y`); no udev is needed and none is assumed.

## 5. The stable handle: `/sys/class/virtio-ports/vport<dev>p<id>/name`

The class is `virtio-ports` (`virtio_console.c:56-58`, `static const struct class port_class = { .name = "virtio-ports" }`),
and the class device's name is the same string as the node:

| path | what it holds | created by |
|---|---|---|
| `/sys/class/virtio-ports/vport<dev>p<id>` | the class-device dir, basename == the `/dev` node name | `device_create(…, "vport%up%u", vdev->index, id)`, `:1432-1434` |
| `…/vport<dev>p<id>/name` | the `PORT_NAME` string plus `\n` | `sysfs_create_group`, `:1712-1713`; reader `show_port_name`, `:1303-1313` (a NULL name prints `(null)`) |
| `…/vport<dev>p<id>/uevent` | the standard device uevent | the driver core |

That is the handle cang wants: **give the PTY port a name and let the guest find it by
name**, then take the class dir's basename as the node name. It removes `<dev>` from the
guest's problem entirely, and it distinguishes the PTY port from the unnamed kernel-log
port by construction. Two caveats, both cheap to handle in the guest:

- the `name` file appears only after the host answers `PORT_READY` with `PORT_NAME`, i.e.
  slightly *after* the node exists, so a guest-side probe must poll for the name and not
  conclude "absent" on the first pass;
- the string is the name cang passed to `add_inout_port`, byte for byte, and a name
  collision would be cang's own doing (nothing in the driver enforces uniqueness —
  **inference, unverified**: I did not find a uniqueness check, so cang must not rely on one).

## 6. What the guest can open, and what it cannot

```c
	/*
	 * Don't allow opening of console port devices -- that's done
	 * via /dev/hvc
	 */
	if (is_console_port(port)) {
		ret = -ENXIO;
		goto out;
	}

	/* Allow only one process to open a particular port at a time */
	…
	if (port->guest_connected) {
		…
		ret = -EBUSY;
```
`virtio_console.c:1068-1083` (`port_fops_open`), with `is_console_port()` = "has an hvc"
(`:337-342`). Opening the node tells the host the port is live:
`send_control_msg(filp->private_data, VIRTIO_CONSOLE_PORT_OPEN, 1)`, `:1100`, which is what
makes the fork start the port's io threads (`device.rs:250-253`, `:258-273`).

Three constraints fall out of that, and all three matter to the PTY design:

1. **The PTY port must be terminal-less**, i.e. created by `add_inout_port`, not by
   `add_default_console`/`add_tty_port` — those always store `terminal: Some`
   (`device_builders.rs:1152-1157` and `:1076-1078`), which makes the port a console port
   and makes `open()` on its node fail with `ENXIO`.
2. **One opener per port, ever** (`EBUSY` above): the second `open()` of the same node
   fails until the first closes. That is a lifecycle fact for
   [02](../tickets/02-who-accepts-the-host-clients.md) — a console port does not have the
   vsock port's accept-queue shape.
3. **The node is `0600 root:root`** unless something changes it: devtmpfs's documented
   default is "owned by root and have a default mode of 0600"
   (`drivers/base/devtmpfs.c:12`) and a device with no `devnode` callback gets `0600`
   (`devtmpfs.c:143-144`); `virtio_console` installs no callback (`device_create`, `:1432`).
   **Inference, unverified** for these specific nodes (not measured here): a non-root
   workload like cang's `dev` user therefore cannot open `/dev/vport<dev>p<id>` until
   guest-init — root, before the credential drop — does the `chmod`/`chown`, exactly as it
   already does for the kache and `/run` paths.

## 7. What the host can pass, and what it can read back (ticket question 4)

**Neither number is readable today.** The fork's Rust API returns the port index
(`device_builders.rs:1028-1034`) but cang's wrapper drops it:

```rust
    fn console_builder_add_inout_port(
        &mut self,
        handle: Handle,
        name: &str,
        input_fd: Option<i32>,
        output_fd: Option<i32>,
    ) -> Result<()> {
        …
        builder.add_inout_port(
            name,
            input_fd.and_then(borrowed),
            output_fd.and_then(borrowed),
        )?;
        …
        Ok(())
```
`crates/cang-libkrun/src/linked.rs:548-560`, against the trait that declares
`-> Result<()>` (`crates/cang-libkrun/src/api.rs:109-116`). The C ABI *does* hand it back —
`uint32_t* result` (`deps/libkrun/include/libkrun.h:492`) — but cang links the Rust API and
nothing else (`crates/cang-libkrun/src/`: `api.rs`, `linked.rs`, no ffi implementation), so
that argument is unused by cang. And **no API anywhere returns the device index**: it is
not known to the host at all, only to the guest.

So the minimum the host must pass is **the name**, not a number:

- cang picks a fixed, cang-owned name (e.g. `cang-pty`) and passes it to `add_inout_port`;
- the guest init polls `/sys/class/virtio-ports/*/name` for it, and opens
  `/dev/<basename of the matching class dir>`;
- nothing in the guest does index arithmetic, so adding the GPU, a disk or another device
  cannot break it;
- the port id is implied by the basename too (`…p1`), so if cang later widens the wrapper
  to `Result<u32>` it can assert `p<id>` against the returned index as a belt-and-braces
  check — optional, not required, and it does not make the device index knowable.

Environment-variable shape for a launch: one variable carrying the name (or nothing at
all, if the name is a constant in both ends) — **not** a `dev`/`id` pair.

## 8. What the "kernel-log port" really is, and why it does not have special port-0 semantics

The ticket's framing — "the kernel-log port is output-only and its port 0 semantics" —
inherits a premise from `launcher.rs:694-700` ("`console=hvc0` therefore lands there").
The fork's code says otherwise, and retained live evidence already agrees, so this note
records it rather than repeating the premise:

- `add_inout_port` stores `terminal: None` (`device_builders.rs:1051-1056`); a port becomes
  a console port only when the fork sees a terminal for it on `PORT_READY`
  (`device.rs:213-218`) and sends `VIRTIO_CONSOLE_CONSOLE_PORT`
  (`console/console_control.rs:66-73`). The *only* port cang creates with a terminal is
  `add_default_console`'s port 0, which sets `Some(term_fixed_size(0, 0))` even when no fd
  is a tty (`device_builders.rs:1102-1123`, `:1152-1157`).
- `console=hvc0` (`deps/libkrun/src/libkrun/src/vmm/vmm_config/kernel_cmdline.rs:5`) is
  matched by the first `hvc_alloc`, whose index is the first free console slot
  (`drivers/tty/hvc/hvc_console.c:945-961`) — i.e. **the default console device's port 0**,
  whose host output is `output_to_log_as_err()` when stdout is not a tty
  (`device_builders.rs:1117-1123`), i.e. `PortOutputLog`: `log::log!(target:
  "init_or_kernel", Level::Error, …)` (`console/port_io/mod.rs:54-80`).
- Retained evidence agrees: `guest-kernel-console.log` was **0 bytes in every arm** and the
  kernel's lines arrive in `helper.stderr.log` with the `init_or_kernel` target
  (`../../guest-responsiveness/notes/01-memory-failure-ladder.md:319-323`,
  `../../guest-responsiveness/notes/12-exec-oom-inheritance.md:59`,
  `../../guest-responsiveness/notes/15-bound-applied-once.md:219`).

So the leading console device is an **ordinary, unnamed, output-only vport** (`/dev/vport0p0`)
that nothing on either side writes to, and its port 0 is not a console port. Two
consequences for this map: the argument "port 0 of the kernel-log device is special, so
hang the PTY off port 1" has no support in the driver, and the kernel-console-log defect
above is cang's to fix on its own ticket — a PTY port living on that device would then be
sharing a device whose shape is about to change.

## 9. Recommendation

**Give the PTY its own console device: one named, terminal-less, bidirectional port
(`add_inout_port("cang-pty", Some(host_rx), Some(host_tx))`), attached immediately before
the balloon, and have the guest find it by sysfs name, never by index.**

| option | device indices it moves | guest queues | host cost | what it couples |
|---|---|---|---|---|
| **own device, appended last-but-one** (recommended) | none — it takes the launch's highest console index (5 in the default launch above, +1 per extra disk, +1 with a passt net device) | 2 control + 2 port = 4, at `QUEUE_SIZE` 32 | +1 MMIO slot and +1 IRQ (`acpi.rs:97-110`) | nothing: the log device and the stdio console keep their shape, the balloon stays last, `console=hvc0` stays put |
| port 1 on the existing kernel-log device | none | +1 pair on a device that had 1 | none | the PTY shares that device's control queue, IRQ and reset with the kernel-log port; the device **does not exist on a non-managed launch** (`launcher.rs:706-741`), so `cang run`/interactive launches would need a second placement rule; and §8's defect means the device's purpose is due to change |
| own device, inserted next to the other consoles | **shifts the rootfs, every disk, vsock, net and rtc by one** | 4 | +1 MMIO slot, +1 IRQ | breaks the registration-order boot contract cang states and tests (`launcher.rs:1073-1076`, `tests.rs:812-818`) for no gain |

Why the recommended shape wins, in one line each:

- it is the only option that is uniform across managed and unmanaged launches;
- appending last-but-one changes no existing device's index, so the balloon-last rule and
  `console=hvc0`'s binding survive untouched;
- the port is terminal-less and named, which is exactly what makes it openable
  (`:1068-1083`) and findable (`/sys/class/virtio-ports/*/name`);
- the price is one device's worth of guest bookkeeping (4 vqs of 32, one MMIO slot, one
  IRQ, one `/sys/class/virtio-ports` group) against a 1-vq saving, which is not a number
  this ticket can trade for the coupling above.

## 10. What this note does not claim

- No VM was booted and nothing was built: every device index above is attach-order
  arithmetic (§2) plus the cang default `gpu_mode = Off`, **not** a value read off a guest.
  The one measurement that would close it is §2's read-out.
- Console throughput, the 32-slot queue's behaviour under the 256 KiB coalescer, and
  `outvq_full` backpressure are [01](../tickets/01-console-port-carries-the-pty.md)'s and
  [04](../tickets/04-frame-delivery-parity.md)'s, not this note's.
- The `0600 root:root` node mode and the "no uniqueness check on port names" items are
  marked inference above; neither was observed.
- The 7.3.6-versus-7.3.1 tarball discrepancy is recorded, not resolved: this note did not
  read the tree the shipped firmware is actually built from.
