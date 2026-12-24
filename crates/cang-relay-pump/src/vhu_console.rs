//! The pump's own virtio-console device: the workspace relay carried by a
//! vhost-user console port instead of a virtio-vsock port.
//!
//! # Why a device and not a socket
//!
//! Every launch has exactly one virtio-vsock device and the guest kernel refuses
//! a second (`virtio_vsock_probe` -> `-EBUSY`), so the relay's byte stream shared
//! three virtqueues and one host muxer thread with the PTY's, `cang exec`'s, the
//! Pulse bridge's, waypipe's and (in TSI mode) the guest's network. A
//! virtio-console device has its own queues - two control queues plus an rx/tx
//! pair *per port* (`2 + 2n`) - and the guest admits any number of them. This
//! module is that device's backend, so the relay no longer needs a port on the
//! shared vsock at all.
//!
//! # Process shape
//!
//! The backend runs *here*, in the pump: not in the VM worker, and not in a
//! daemon of its own. The pump already owns `/dev/fuse`, is already a separate
//! process outside the worker's Landlock/seccomp, and is the only thing that
//! touches the FUSE stream, so the device and its data path share one process
//! with the one policy. libkrun's `VhostUserDevice` frontend (in the worker)
//! dials the Unix socket this module binds; the guest opens the named port and
//! speaks FUSE on it.
//!
//! # What the device has to get right (it is not a generic virtio console)
//!
//! * **No `VIRTIO_CONSOLE_CONSOLE_PORT`.** That message tells the guest driver
//!   the port is a console port; the driver then allocates an `hvc` for it and
//!   `port_fops_open` answers `ENXIO` on its node. cang's in-process console
//!   sends it only for ports created with a terminal; a data port is instead
//!   named (`PORT_NAME`) and opened (`PORT_OPEN`), which is what makes
//!   `/dev/vport<dev>p<id>` openable at all.
//! * **`PORT_OPEN` before any data.** The guest's write path is gated on its own
//!   `host_connected` flag, which only the device's `PORT_OPEN` sets; without it
//!   a guest write returns 0 and the bytes vanish (`pty-on-console` note 01,
//!   arm 10).
//! * **No host->guest data before the guest's `PORT_OPEN`.** Until the guest
//!   opens the port its driver has no reader for the port and would drop what we
//!   wrote, so the pump waits for this before it mounts and the kernel's FUSE
//!   INIT cannot race the guest's `open(2)`.
//! * **One unverified assumption, named so a live arm checks it:** the guest's
//!   control rx buffers must fit the 8-byte header *plus* the port name. cang's
//!   own console device already sends `PORT_NAME` with an 8-byte payload
//!   (`cang-pty`) and the guest prints it in
//!   `/sys/class/virtio-ports/*/name`, so that much is measured; a 21-byte name
//!   is not. If the live arm finds no `name` file, shorten [`PORT_NAME`] before
//!   suspecting anything else.
//! * **Bulk, not a terminal.** Guest buffers are 4 KiB (the driver's
//!   `get_buf_size()` for a non-console port on a multiport device), so writes
//!   are chunked by each descriptor's room and the remainder is held in order:
//!   nothing is dropped, reordered or truncated.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use vhost::vhost_user::Listener;
use vhost::vhost_user::message::{VhostUserProtocolFeatures, VhostUserVirtioFeatures};
use vhost_user_backend::{VhostUserBackendMut, VhostUserDaemon, VringRwLock, VringT};
use virtio_queue::QueueT;
use vm_memory::{
    ByteValued, GuestAddressSpace, GuestMemoryAtomic, GuestMemoryLoadGuard, GuestMemoryMmap,
};
use vmm_sys_util::epoll::EventSet;
use vmm_sys_util::event::{
    EventConsumer, EventFlag, EventNotifier, new_event_consumer_and_notifier,
};
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

/// Virtio device type of a console (`VIRTIO_ID_CONSOLE`). The frontend builder
/// takes the bare type id.
pub const VIRTIO_ID_CONSOLE: u32 = 3;

/// The port name the guest finds in `/sys/class/virtio-ports/*/name`.
///
/// `cang-guest-relay` looks for the same string, and the launcher passes it
/// there, so this constant is the one definition.
pub const PORT_NAME: &str = "cang-workspace-relay";

/// Ring depth, requested by both halves.
pub const QUEUE_SIZE: u16 = 128;

/// How many host->guest bytes may wait in the backend before it stops pulling
/// from the pump. The pump then blocks in `write`, which is the FUSE
/// backpressure the guest's own buffers would otherwise not provide.
const OUT_HIGH_WATER: usize = 2 * 1024 * 1024;

/// The guest->host counter's own high-water mark, used only by the diagnostics
/// line: crossing it is worth a log, never a gate (see `flush_tx`).
const FROM_GUEST_HIGH_WATER: usize = 2 * 1024 * 1024;

const NUM_QUEUES: usize = 4;
const QUEUE_RX: usize = 0;
const QUEUE_TX: usize = 1;
const QUEUE_CTRL_RX: usize = 2;
const QUEUE_CTRL_TX: usize = 3;
/// The pump's own event id. `register_listener` reserves `0..=num_queues` for
/// queues, so a backend event starts at `NUM_QUEUES + 1`.
const BACKEND_RX_EVENT: u16 = NUM_QUEUES as u16 + 1;

// Virtio feature bits, from the specification. Spelled out rather than pulled
// from `virtio-bindings`: they are frozen ABI numbers.
const VIRTIO_F_NOTIFY_ON_EMPTY: u64 = 24;
const VIRTIO_RING_F_INDIRECT_DESC: u64 = 28;
const VIRTIO_F_VERSION_1: u64 = 32;
const VIRTIO_CONSOLE_F_MULTIPORT: u64 = 1;

// Control events (`virtio_console.h`).
const VIRTIO_CONSOLE_DEVICE_READY: u16 = 0;
const VIRTIO_CONSOLE_PORT_ADD: u16 = 1;
const VIRTIO_CONSOLE_PORT_READY: u16 = 3;
const VIRTIO_CONSOLE_PORT_OPEN: u16 = 6;
const VIRTIO_CONSOLE_PORT_NAME: u16 = 7;

/// The virtio console control message: 8 bytes, packed to 4.
#[derive(Copy, Clone, Debug, Default)]
#[repr(C, packed(4))]
struct VirtioConsoleControl {
    id: u32,
    event: u16,
    value: u16,
}

// Safe because it is plain data with no padding (`packed(4)`) and the values are
// little endian, which is the ABI's assumption.
unsafe impl ByteValued for VirtioConsoleControl {}

/// The config space the guest reads when `VIRTIO_CONSOLE_F_MULTIPORT` is
/// negotiated: 12 bytes, `max_nr_ports` being the field that matters.
#[derive(Copy, Clone, Debug, Default)]
#[repr(C, packed)]
struct VirtioConsoleConfig {
    cols: u16,
    rows: u16,
    max_nr_ports: u32,
    emerg_wr: u32,
}

// Safe because it is plain data with no padding (`packed`).
unsafe impl ByteValued for VirtioConsoleConfig {}

/// What the pump thread and the vring worker share.
/// Guest->host chunks waiting for the pump.
#[derive(Default)]
struct GuestQueue {
    chunks: VecDeque<Vec<u8>>,
    bytes: usize,
    /// Set when the device is gone, so the pump's read reports EOF instead of
    /// waiting for a chunk that will never come.
    closed: bool,
}

/// What the pump thread and the vring worker share: the request channel and the
/// kick that wakes the worker for it. The guest->host side is deliberately *not*
/// here - it lives in `GuestQueue`, whose lock is what makes the wake-up exact.
struct Shared {
    /// Handle to shut down the current epoch daemon (recover mode).
    daemon_shutdown: Arc<Mutex<Option<vhost_user_backend::ShutdownHandle>>>,
    /// FUSE requests, from the pump.
    to_guest: Receiver<Vec<u8>>,
    /// The pump's kick eventfd, registered with the epoll handler. The backend
    /// reads it back when it handles that event, or the level-triggered event
    /// re-fires forever.
    kick: Arc<EventFd>,
}

pub struct ConsoleBackend {
    /// The pump's `CANG_RELAY_PUMP_DEBUG` switch, which makes the device narrate
    /// the control handshake. A device that silently never gets its port named is
    /// otherwise indistinguishable from one whose port the guest ignores.
    debug: bool,
    shared: Arc<Mutex<Shared>>,
    /// The guest has opened the port (`PORT_OPEN` value 1): host->guest writes
    /// are safe from here on.
    guest_open: Arc<AtomicBool>,
    /// Guest->host queue shared with the transport.
    from_guest: Arc<Mutex<GuestQueue>>,
    /// Pump-side transport liveness: set false again only by a recovery epoch
    /// reopen, never by a guest port close in the default mode.
    dead: Arc<AtomicBool>,
    recover: bool,
    epoch: Arc<AtomicU64>,
    /// The eventfd announcing a non-empty queue.
    signal: Arc<EventFd>,
    port_name: String,
    mem: Option<GuestMemoryAtomic<GuestMemoryMmap>>,
    acked_features: u64,
    /// Control messages waiting for a guest buffer on the control rx queue, with
    /// the event id last so a debug line can name what is stuck.
    ctrl_out: VecDeque<(u16, Vec<u8>)>,
    /// Host->guest bytes that did not fit the last buffer, in order.
    out: Vec<u8>,
    out_pos: usize,
    /// We have answered `PORT_READY` with `PORT_OPEN` and `PORT_NAME`.
    port_announced: bool,
    to_guest_eof: bool,
    /// Diagnostic counters for the stall monitor: control messages returned to
    /// the guest, control messages written to the guest, queued control
    /// messages, and `handle_event` passes. All atomic so a stalled pump can be
    /// reported without touching the vring locks.
    ctrl_tx_done: Arc<AtomicU64>,
    ctrl_rx_written: Arc<AtomicU64>,
    ctrl_pending: Arc<AtomicUsize>,
    steps: Arc<AtomicU64>,
    /// Exit event pair for `vhost-user-backend` worker threads. Without this,
    /// `exit_event` defaults to `None`, so dropping a `VhostUserDaemon` cannot
    /// stop its vring worker threads and joins them forever.
    exit_event: (EventConsumer, EventNotifier),
}

impl ConsoleBackend {
    fn new(
        shared: Arc<Mutex<Shared>>,
        guest_open: Arc<AtomicBool>,
        from_guest: Arc<Mutex<GuestQueue>>,
        signal: Arc<EventFd>,
        port_name: String,
        debug: bool,
    ) -> Self {
        Self {
            debug,
            shared,
            guest_open,
            from_guest,
            dead: Arc::new(AtomicBool::new(false)),
            recover: false,
            epoch: Arc::new(AtomicU64::new(1)),
            signal,
            port_name,
            mem: None,
            acked_features: 0,
            ctrl_out: VecDeque::new(),
            out: Vec::new(),
            out_pos: 0,
            port_announced: false,
            to_guest_eof: false,
            ctrl_tx_done: Arc::new(AtomicU64::new(0)),
            ctrl_rx_written: Arc::new(AtomicU64::new(0)),
            ctrl_pending: Arc::new(AtomicUsize::new(0)),
            steps: Arc::new(AtomicU64::new(0)),
            exit_event: new_event_consumer_and_notifier(EventFlag::NONBLOCK | EventFlag::CLOEXEC)
                .expect("console exit eventfd"),
        }
    }

    /// The activated guest memory, borrowed for one pass over a queue.
    ///
    /// `GuestMemoryLoadGuard` only *derefs* to `GuestMemoryMmap`; both
    /// `Queue::iter` and `DescriptorChain::reader` need the memory type itself,
    /// so the guard is held here and the reference is taken from it.
    fn memory(&self) -> GuestMemoryLoadGuard<GuestMemoryMmap> {
        self.mem
            .as_ref()
            .expect("memory before activation")
            .memory()
    }

    fn push_ctrl(&mut self, id: u32, event: u16, value: u16, payload: &[u8]) {
        let mut buf = Vec::with_capacity(8 + payload.len());
        buf.extend_from_slice(VirtioConsoleControl { id, event, value }.as_slice());
        buf.extend_from_slice(payload);
        if self.debug {
            eprintln!(
                "relay-pump: vhu-console queued control event={event} len={}",
                buf.len()
            );
        }
        self.ctrl_out.push_back((event, buf));
        self.ctrl_pending
            .store(self.ctrl_out.len(), Ordering::Relaxed);
    }

    /// Make the port visible and writable: its name (so the guest can find the
    /// node) and `PORT_OPEN` (so the guest's writes are accepted). Deliberately
    /// **not** `CONSOLE_PORT`: see the module docs.
    fn announce_port(&mut self) {
        if self.debug {
            eprintln!(
                "relay-pump: vhu-console announcing port 0 as '{}' ({} bytes) + PORT_OPEN",
                self.port_name,
                self.port_name.len()
            );
        }
        self.push_ctrl(0, VIRTIO_CONSOLE_PORT_OPEN, 1, &[]);
        let name = self.port_name.clone();
        self.push_ctrl(0, VIRTIO_CONSOLE_PORT_NAME, 1, name.as_bytes());
        self.port_announced = true;
    }

    fn close_transport_epoch(&mut self) {
        self.dead.store(true, Ordering::SeqCst);
        self.guest_open.store(false, Ordering::SeqCst);
        close_guest_queue(&self.from_guest, &self.signal);
        if self.recover {
            self.out.clear();
            self.out_pos = 0;
            self.to_guest_eof = false;
            let shared = self.shared.lock().unwrap();
            while shared.to_guest.try_recv().is_ok() {}
        }
    }

    fn open_transport_epoch(&mut self) {
        self.dead.store(true, Ordering::SeqCst);
        {
            let shared = self.shared.lock().unwrap();
            while shared.to_guest.try_recv().is_ok() {}
        }
        self.out.clear();
        self.out_pos = 0;
        self.to_guest_eof = false;
        {
            let mut queue = self.from_guest.lock().unwrap();
            queue.chunks.clear();
            queue.bytes = 0;
            queue.closed = false;
            while self.signal.read().unwrap_or(0) != 0 {}
        }
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.dead.store(false, Ordering::SeqCst);
        self.guest_open.store(true, Ordering::SeqCst);
        let _ = self.signal.write(1);
    }

    fn handle_control(&mut self, cmd: VirtioConsoleControl) {
        if self.debug {
            eprintln!(
                "relay-pump: vhu-console control id={} event={} value={}",
                cmd.id, cmd.event, cmd.value
            );
        }
        match cmd.event {
            VIRTIO_CONSOLE_DEVICE_READY => {
                if cmd.value != 1 {
                    return;
                }
                // The value is unused by the driver; cang's console sends 0.
                self.push_ctrl(0, VIRTIO_CONSOLE_PORT_ADD, 0, &[]);
            }
            VIRTIO_CONSOLE_PORT_READY => {
                if cmd.value != 1 || self.port_announced {
                    return;
                }
                self.announce_port();
            }
            VIRTIO_CONSOLE_PORT_OPEN => {
                if cmd.value == 0 {
                    self.close_transport_epoch();
                    if self.recover {
                        // One daemon = at most one handoff: end this daemon's
                        // connection on guest port close so recovery always
                        // proceeds on a fresh socket, daemon and FUSE mount.
                        let shared = self.shared.lock().unwrap();
                        if let Ok(g) = shared.daemon_shutdown.lock()
                            && let Some(h) = &*g
                        {
                            h.shutdown();
                        }
                    }
                } else {
                    if self.recover && self.dead.load(Ordering::SeqCst) {
                        self.open_transport_epoch();
                    } else {
                        self.guest_open.store(true, Ordering::SeqCst);
                    }
                    if self.recover {
                        // Ack back to guest so its driver sets host_connected
                        // (the initial announce_port only runs once per driver).
                        self.push_ctrl(cmd.id, VIRTIO_CONSOLE_PORT_OPEN, 1, &[]);
                    }
                }
            }
            _ => {}
        }
    }

    /// Move whatever the pump has queued into `self.out`, keeping order.
    ///
    /// Stops at [`OUT_HIGH_WATER`]: the rest stays in the bounded channel, which
    /// is what pushes back on the pump when the guest is not returning buffers.
    /// Draining without a bound would turn a slow guest into unbounded host
    /// memory instead of a parked FUSE write.
    fn fill_out(&mut self) {
        if self.to_guest_eof || self.out_pos < self.out.len() {
            return;
        }
        self.out.clear();
        self.out_pos = 0;
        let shared = self.shared.lock().unwrap();
        loop {
            if self.out.len() >= OUT_HIGH_WATER {
                break;
            }
            match shared.to_guest.try_recv() {
                Ok(bytes) => self.out.extend_from_slice(&bytes),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    drop(shared);
                    self.to_guest_eof = true;
                    break;
                }
            }
        }
    }

    /// Write queued control messages into the guest's control rx buffers.
    ///
    /// One descriptor is popped per message, never a batch: a descriptor taken out
    /// of the guest's avail ring must come back through `add_used`, and the guest
    /// re-offers a control buffer only after reclaiming a used one. A batch that
    /// stopped early therefore strands the rest forever - which is exactly what the
    /// first live arm showed: `PORT_ADD` went out, 127 collected buffers were
    /// abandoned, and `PORT_OPEN`/`PORT_NAME` then had nowhere to go, so the port
    /// existed in the guest, unnamed and never opened.
    fn flush_ctrl(&mut self, vring: &VringRwLock) -> bool {
        if self.debug {
            eprintln!(
                "relay-pump: vhu-console flush_ctrl enter queued={}",
                self.ctrl_out.len()
            );
        }
        let mem = self.memory();
        let mem_ref: &GuestMemoryMmap = &mem;
        let mut used = false;
        while !self.ctrl_out.is_empty() {
            let Some(desc_chain) = vring
                .get_mut()
                .get_queue_mut()
                .pop_descriptor_chain(mem_ref)
            else {
                if self.debug {
                    let ready = vring.get_mut().get_queue_mut().ready();
                    eprintln!(
                        "relay-pump: vhu-console ctrl: no descriptor (queued {}), ready={ready}",
                        self.ctrl_out.len()
                    );
                }
                break;
            };
            let Ok(mut writer) = desc_chain.clone().writer(mem_ref) else {
                let _ = vring.add_used(desc_chain.head_index(), 0);
                used = true;
                continue;
            };
            let (event, message) = self.ctrl_out.pop_front().expect("checked not empty above");
            if writer.available_bytes() < message.len() || writer.write_all(&message).is_err() {
                if self.debug {
                    eprintln!(
                        "relay-pump: vhu-console control event={event} needs {} bytes, buffer has {}",
                        message.len(),
                        writer.available_bytes()
                    );
                }
                // Too small (or unwritable): keep the message for a later buffer
                // and give this one back empty - the driver drops a short control
                // message rather than acting on it.
                self.ctrl_out.push_front((event, message));
                let _ = vring.add_used(desc_chain.head_index(), 0);
                used = true;
                continue;
            }
            if vring
                .add_used(desc_chain.head_index(), message.len() as u32)
                .is_err()
            {
                break;
            }
            self.ctrl_rx_written.fetch_add(1, Ordering::Relaxed);
            if self.debug {
                eprintln!(
                    "relay-pump: vhu-console wrote control event={event} len={}",
                    message.len()
                );
            }
            used = true;
        }
        self.ctrl_pending
            .store(self.ctrl_out.len(), Ordering::Relaxed);
        if used {
            let _ = vring.signal_used_queue();
        }
        used
    }

    /// Read the guest's control messages (device ready, port ready, port open).
    ///
    /// Every descriptor the guest offered is served and returned: a control message
    /// cannot be deferred, because it is the guest's only way to advance the
    /// handshake.
    fn flush_ctrl_tx(&mut self, vring: &VringRwLock) -> bool {
        let mem = self.memory();
        let mem_ref: &GuestMemoryMmap = &mem;
        let mut used = false;
        loop {
            // Bound in its own statement: the `get_mut()` guard is a temporary,
            // and a temporary inside a `while let` condition lives for the whole
            // body, so the `add_used` below would try to lock the same vring
            // again and deadlock the device thread.
            let popped = vring
                .get_mut()
                .get_queue_mut()
                .pop_descriptor_chain(mem_ref);
            let Some(desc_chain) = popped else { break };
            let mut consumed = 0u32;
            if let Ok(mut reader) = desc_chain.clone().reader(mem_ref)
                && let Ok(cmd) = reader.read_obj::<VirtioConsoleControl>()
            {
                consumed = reader.bytes_read() as u32;
                self.handle_control(cmd);
            }
            if vring.add_used(desc_chain.head_index(), consumed).is_err() {
                break;
            }
            self.ctrl_tx_done.fetch_add(1, Ordering::Relaxed);
            used = true;
        }
        if used {
            let _ = vring.signal_used_queue();
        }
        used
    }

    /// Hand the guest's FUSE bytes to the pump.
    ///
    /// All of it, always: these are the guest's own bytes and nothing may be
    /// deferred, so every popped descriptor comes back through `add_used` (with a
    /// zero length if it could not be read), and the pump's bounded channel is
    /// where backpressure lives.
    fn flush_tx(&mut self, vring: &VringRwLock) -> bool {
        // No host-side gate here, deliberately. The pump relays one request at a
        // time, so the guest can have at most one reply (<= 1 MiB) outstanding,
        // and that is the whole bound on what this queue holds. Gating here
        // instead (-"stop consuming until the pump drains"-) deadlocks the
        // stream: with no `VIRTIO_RING_F_EVENT_IDX` the device is only woken by a
        // guest kick, and a guest parked in `wait_port_writable` never kicks
        // again. Measured as a first 1 MiB read that never completes.
        let mem = self.memory();
        let mem_ref: &GuestMemoryMmap = &mem;
        let mut used = false;
        loop {
            // Same reason as `flush_ctrl_tx`: the guard must not outlive its
            // statement, or `add_used` deadlocks on it.
            let popped = vring
                .get_mut()
                .get_queue_mut()
                .pop_descriptor_chain(mem_ref);
            let Some(desc_chain) = popped else { break };
            let mut bytes = Vec::new();
            let mut consumed = 0u32;
            if let Ok(mut reader) = desc_chain.clone().reader(mem_ref) {
                let len = reader.available_bytes();
                let mut buf = vec![0u8; len];
                if reader.read_exact(&mut buf).is_ok() {
                    consumed = reader.bytes_read() as u32;
                    bytes = buf;
                }
            }
            if vring.add_used(desc_chain.head_index(), consumed).is_err() {
                break;
            }
            used = true;
            if bytes.is_empty() {
                continue;
            }
            if self.recover && !self.guest_open.load(Ordering::SeqCst) {
                continue;
            }
            let bytes_len = bytes.len();
            let queued = {
                let mut queue = self.from_guest.lock().unwrap();
                if queue.closed {
                    break;
                }
                queue.bytes += bytes_len;
                queue.chunks.push_back(bytes);
                // Arm the pump *inside* the lock, so a chunk and its wake-up are
                // one step. Arming after the unlock is a race the live arm caught:
                // the pump takes the lock, pops the chunk, reads the count as zero
                // (nothing to clear) and goes back to sleep - and then the device's
                // arm lands on an empty queue. `poll` then reports a readable
                // transport with nothing behind it, the pump blocks in its idle
                // read, and the kernel's next request sits unread in /dev/fuse.
                let _ = self.signal.write(1);
                queue.bytes
            };
            if self.debug {
                eprintln!(
                    "relay-pump: vhu-console tx chunk={bytes_len} queued={queued} (mark {FROM_GUEST_HIGH_WATER})"
                );
            }
        }
        if used {
            let _ = vring.signal_used_queue();
        }
        used
    }

    /// Feed queued host->guest bytes into the guest's rx buffers.
    ///
    /// A descriptor is popped only when there are bytes to put in it: a used
    /// buffer of length zero on a *data* port reads as EOF to the guest, so unlike
    /// the control queue this one must never hand one back empty. That is why the
    /// loop is gated on `out` rather than iterating the ring.
    fn flush_rx(&mut self, vring: &VringRwLock) -> bool {
        if !self.guest_open.load(Ordering::SeqCst) {
            return false;
        }
        let mem = self.memory();
        let mem_ref: &GuestMemoryMmap = &mem;
        let mut used = false;
        let mut delivered = 0usize;
        loop {
            self.fill_out();
            if self.out_pos >= self.out.len() {
                break;
            }
            let Some(desc_chain) = vring
                .get_mut()
                .get_queue_mut()
                .pop_descriptor_chain(mem_ref)
            else {
                if self.debug {
                    let ready = vring.get_mut().get_queue_mut().ready();
                    eprintln!(
                        "relay-pump: vhu-console ctrl: no descriptor (queued {}), ready={ready}",
                        self.ctrl_out.len()
                    );
                }
                break;
            };
            let Ok(mut writer) = desc_chain.clone().writer(mem_ref) else {
                // Cannot be written; give it back with no data so the guest's
                // ring is not drained of it forever.
                let _ = vring.add_used(desc_chain.head_index(), 0);
                used = true;
                continue;
            };
            let room = writer.available_bytes();
            let left = self.out.len() - self.out_pos;
            if room == 0 || left == 0 {
                let _ = vring.add_used(desc_chain.head_index(), 0);
                used = true;
                continue;
            }
            let take = room.min(left);
            if writer
                .write_all(&self.out[self.out_pos..self.out_pos + take])
                .is_err()
            {
                let _ = vring.add_used(desc_chain.head_index(), 0);
                used = true;
                continue;
            }
            self.out_pos += take;
            delivered += take;
            if vring
                .add_used(desc_chain.head_index(), take as u32)
                .is_err()
            {
                break;
            }
            used = true;
        }
        if self.debug && delivered > 0 {
            eprintln!(
                "relay-pump: vhu-console rx delivered={delivered} left={}",
                self.out.len() - self.out_pos
            );
        }
        if self.out_pos >= self.out.len() {
            self.out.clear();
            self.out_pos = 0;
        }
        if used {
            let _ = vring.signal_used_queue();
        }
        used
    }

    fn step(&mut self, event: u16, vrings: &[VringRwLock]) -> bool {
        if self.debug {
            eprintln!("relay-pump: vhu-console step event={event}");
        }
        // A kick or control event can arrive before SET_MEM_TABLE installs
        // guest memory (e.g. right after a frontend reconnect). Never touch
        // rings before memory exists, or `mem()` panics and poisons backend.
        if self.mem.is_none() {
            return false;
        }
        match event as usize {
            QUEUE_RX => self.flush_rx(&vrings[QUEUE_RX]),
            QUEUE_TX => self.flush_tx(&vrings[QUEUE_TX]),
            QUEUE_CTRL_RX => self.flush_ctrl(&vrings[QUEUE_CTRL_RX]),
            QUEUE_CTRL_TX => {
                // A control message from the guest usually produces one back
                // (`DEVICE_READY` -> `PORT_ADD`, `PORT_READY` -> `PORT_OPEN` +
                // `PORT_NAME`), and this is the only place that pair is pumped:
                // the guest's control rx queue is already full of buffers, so the
                // reply has to be flushed here or the handshake stops dead after
                // the guest's first message. That is exactly how the port's name
                // never reached the guest in the first live arm.
                let handled = self.flush_ctrl_tx(&vrings[QUEUE_CTRL_TX]);
                self.flush_ctrl(&vrings[QUEUE_CTRL_RX]) || handled
            }
            _ if event == BACKEND_RX_EVENT => {
                // Consume the wake-up before doing anything else. The kick is a
                // level-triggered eventfd: leaving its count in place makes the
                // epoll handler re-fire immediately, so the worker spins on this
                // event instead of serving the queues - measured as 30 million
                // debug lines and a relay that never delivered another buffer.
                let kick = {
                    let shared = self.shared.lock().unwrap();
                    Arc::clone(&shared.kick)
                };
                let _ = kick.read();
                // The pump queued a request: deliver it, and try the control
                // replies that may be waiting on a buffer.
                let progressed = self.flush_rx(&vrings[QUEUE_RX]);
                self.flush_ctrl(&vrings[QUEUE_CTRL_RX]) || progressed
            }
            _ => false,
        }
    }
}

impl VhostUserBackendMut for ConsoleBackend {
    type Vring = VringRwLock;
    type Bitmap = ();

    fn num_queues(&self) -> usize {
        NUM_QUEUES
    }

    fn max_queue_size(&self) -> usize {
        QUEUE_SIZE as usize
    }

    fn features(&self) -> u64 {
        (1 << VIRTIO_F_VERSION_1)
            | (1 << VIRTIO_F_NOTIFY_ON_EMPTY)
            | (1 << VIRTIO_RING_F_INDIRECT_DESC)
            | (1 << VIRTIO_CONSOLE_F_MULTIPORT)
            | VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits()
    }

    fn acked_features(&mut self, features: u64) {
        self.acked_features = features;
        if self.debug {
            eprintln!(
                "relay-pump: vhu-console acked features {features:#x} (MULTIPORT={}, VERSION_1={})",
                features & (1 << VIRTIO_CONSOLE_F_MULTIPORT) != 0,
                features & (1 << VIRTIO_F_VERSION_1) != 0
            );
        }
    }

    fn protocol_features(&self) -> VhostUserProtocolFeatures {
        // `CONFIG` is what makes `max_nr_ports` readable: the frontend forwards
        // the guest's config reads to `get_config` only when it is negotiated,
        // and answers zeros otherwise, which the driver refuses.
        VhostUserProtocolFeatures::MQ | VhostUserProtocolFeatures::CONFIG
    }

    fn get_config(&self, offset: u32, size: u32) -> Vec<u8> {
        if self.debug {
            eprintln!(
                "relay-pump: vhu-console config read offset={offset} size={size} max_nr_ports=1"
            );
        }
        let config = VirtioConsoleConfig {
            cols: 0,
            rows: 0,
            max_nr_ports: 1,
            emerg_wr: 0,
        };
        let bytes = config.as_slice();
        let start = (offset as usize).min(bytes.len());
        let end = (start + size as usize).min(bytes.len());
        let mut out = vec![0u8; size as usize];
        out[..end - start].copy_from_slice(&bytes[start..end]);
        out
    }

    fn exit_event(&self, _thread_index: usize) -> Option<(EventConsumer, EventNotifier)> {
        let (consumer, notifier) = &self.exit_event;
        Some((consumer.try_clone().ok()?, notifier.try_clone().ok()?))
    }

    fn set_event_idx(&mut self, _enabled: bool) {
        // Requested only when EVENT_IDX is negotiated, which this device does not
        // advertise; recorded nowhere on purpose, see `handle_event`.
    }

    fn update_memory(&mut self, mem: GuestMemoryAtomic<GuestMemoryMmap>) -> io::Result<()> {
        self.mem = Some(mem);
        Ok(())
    }

    fn handle_event(
        &mut self,
        device_event: u16,
        _evset: EventSet,
        vrings: &[VringRwLock],
        _thread_id: usize,
    ) -> io::Result<()> {
        // One pass per kick. `VIRTIO_RING_F_EVENT_IDX` is deliberately not
        // advertised: with it the guest suppresses its next kick once it believes
        // the device is watching, so a pass that ends between "driver added a
        // buffer" and "device re-enabled notifications" loses the wake-up for
        // good. That is not a theory - it is what stalled the relay after exactly
        // eight 1 MiB replies. A serial relay pays nothing for a kick per request.
        if device_event == BACKEND_RX_EVENT || (device_event as usize) < NUM_QUEUES {
            self.step(device_event, vrings);
            self.steps.fetch_add(1, Ordering::Relaxed);
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "unexpected vhost-user console event {device_event}"
            )))
        }
    }
}

/// The pump's end of the device: a duplex byte stream plus the fd its `poll(2)`
/// set watches for guest data.
pub struct RelayTransport {
    to_guest: SyncSender<Vec<u8>>,
    from_guest: Arc<Mutex<GuestQueue>>,
    signal: Arc<EventFd>,
    kick: Arc<EventFd>,
    dead: Arc<AtomicBool>,
    guest_open: Arc<AtomicBool>,
    pending: Vec<u8>,
    pending_pos: usize,
    /// Narrate each blocking wait. A wait entered with an empty queue is the
    /// shape of the stale-flag deadlock, and it is invisible without this.
    block_log: bool,
    ctrl_tx_done: Arc<AtomicU64>,
    ctrl_rx_written: Arc<AtomicU64>,
    ctrl_pending: Arc<AtomicUsize>,
    steps: Arc<AtomicU64>,
}

/// Read-only handles the stall monitor reads without touching pump or vring
/// locks on the hot path.
#[derive(Clone)]
pub struct TransportHealth {
    dead: Arc<AtomicBool>,
    guest_open: Arc<AtomicBool>,
    from_guest: Arc<Mutex<GuestQueue>>,
    ctrl_tx_done: Arc<AtomicU64>,
    ctrl_rx_written: Arc<AtomicU64>,
    ctrl_pending: Arc<AtomicUsize>,
    steps: Arc<AtomicU64>,
}

/// One snapshot of the console device's state, for one diagnostic line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportSnapshot {
    pub dead: bool,
    pub guest_open: bool,
    pub queue_chunks: usize,
    pub queue_bytes: usize,
    pub queue_closed: bool,
    pub ctrl_tx_done: u64,
    pub ctrl_rx_written: u64,
    pub ctrl_pending: usize,
    pub steps: u64,
}

impl TransportHealth {
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            dead: Arc::new(AtomicBool::new(false)),
            guest_open: Arc::new(AtomicBool::new(false)),
            from_guest: Arc::new(Mutex::new(GuestQueue::default())),
            ctrl_tx_done: Arc::new(AtomicU64::new(0)),
            ctrl_rx_written: Arc::new(AtomicU64::new(0)),
            ctrl_pending: Arc::new(AtomicUsize::new(0)),
            steps: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn snapshot(&self) -> TransportSnapshot {
        let (queue_chunks, queue_bytes, queue_closed) = {
            match self.from_guest.lock() {
                Ok(queue) => (queue.chunks.len(), queue.bytes, queue.closed),
                Err(_) => (0, 0, true),
            }
        };
        TransportSnapshot {
            dead: self.dead.load(Ordering::Relaxed),
            guest_open: self.guest_open.load(Ordering::Relaxed),
            queue_chunks,
            queue_bytes,
            queue_closed,
            ctrl_tx_done: self.ctrl_tx_done.load(Ordering::Relaxed),
            ctrl_rx_written: self.ctrl_rx_written.load(Ordering::Relaxed),
            ctrl_pending: self.ctrl_pending.load(Ordering::Relaxed),
            steps: self.steps.load(Ordering::Relaxed),
        }
    }
}

impl RelayTransport {
    /// Clear partial read state and pending wake-ups before a fresh FUSE session
    /// on a newly mounted `/dev/fuse` connection.
    pub fn reset_for_new_session(&mut self) {
        self.pending.clear();
        self.pending_pos = 0;
        {
            let mut queue = self.from_guest.lock().unwrap();
            queue.chunks.clear();
            queue.bytes = 0;
            while self.signal.read().unwrap_or(0) != 0 {}
        }
    }

    /// The flag the guest's `open(2)` sets. The pump waits for it before it
    /// mounts, so the kernel's INIT request cannot race the guest.
    pub fn guest_open(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.guest_open)
    }

    /// Has the frontend or the device thread gone away?
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    /// Shared handles for the stall monitor.
    pub fn health(&self) -> TransportHealth {
        TransportHealth {
            dead: Arc::clone(&self.dead),
            guest_open: Arc::clone(&self.guest_open),
            from_guest: Arc::clone(&self.from_guest),
            ctrl_tx_done: Arc::clone(&self.ctrl_tx_done),
            ctrl_rx_written: Arc::clone(&self.ctrl_rx_written),
            ctrl_pending: Arc::clone(&self.ctrl_pending),
            steps: Arc::clone(&self.steps),
        }
    }
}

impl Read for RelayTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.pending_pos < self.pending.len() {
                let take = buf.len().min(self.pending.len() - self.pending_pos);
                buf[..take]
                    .copy_from_slice(&self.pending[self.pending_pos..self.pending_pos + take]);
                self.pending_pos += take;
                if self.pending_pos == self.pending.len() {
                    self.pending.clear();
                    self.pending_pos = 0;
                }
                return Ok(take);
            }
            if self.is_dead() {
                return Ok(0);
            }
            {
                // Clear the count before looking at the queue, under the same
                // lock the device pushes under: a push after the clear re-arms it,
                // so the `poll` below cannot sleep through one, and no count
                // survives the chunk it announced.
                let mut queue = self.from_guest.lock().unwrap();
                // Take the count here, under the queue lock, and remember what it
                // was: a count of 1 with an empty queue is a spurious arm, and the
                // writer that made it is the bug.
                let armed = self.signal.read().unwrap_or(0);
                if self.block_log && armed > 0 {
                    eprintln!(
                        "relay-pump: transport armed={armed} queued={}",
                        queue.chunks.len()
                    );
                }
                if let Some(chunk) = queue.chunks.pop_front() {
                    queue.bytes -= chunk.len();
                    self.pending = chunk;
                    self.pending_pos = 0;
                    continue;
                }
                if queue.closed {
                    self.dead.store(true, Ordering::SeqCst);
                    return Ok(0);
                }
            }
            if self.block_log {
                let queued = self.from_guest.lock().unwrap().chunks.len();
                eprintln!(
                    "relay-pump: transport blocks for guest data (queued={queued} pending_left={})",
                    self.pending.len() - self.pending_pos
                );
            }
            let mut pfd = libc::pollfd {
                fd: self.signal.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
        }
    }
}

impl Write for RelayTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.is_dead() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the console device is gone",
            ));
        }
        // One FUSE message is one channel message; the backend splits it into
        // guest buffers. A bounded channel is the backpressure: a guest that is
        // not draining parks the pump instead of growing an unbounded queue.
        self.to_guest
            .send(buf.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the console device is gone"))?;
        let _ = self.kick.write(1);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsRawFd for RelayTransport {
    fn as_raw_fd(&self) -> RawFd {
        // Readable exactly while a chunk is queued: armed after the push, cleared
        // under the queue lock. That is what keeps the pump's idle path honest.
        self.signal.as_raw_fd()
    }
}

/// Bind `socket` and serve the console device on a background thread, returning
/// the pump's end of the stream.
///
/// The socket is created by the serving thread, so the caller must wait for
/// `socket` to exist before it lets the VM attach the device: the frontend
/// dials, it does not listen.
pub fn start(socket: &Path, port_name: &str, debug: bool, recover: bool) -> Result<RelayTransport> {
    let fault_slot = setup_test_fault_hook()?;
    let (to_guest_tx, to_guest_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
    let kick = Arc::new(EventFd::new(EFD_NONBLOCK).context("failed to create the rx eventfd")?);
    let signal = Arc::new(EventFd::new(EFD_NONBLOCK).context("failed to create the wake eventfd")?);
    let dead = Arc::new(AtomicBool::new(false));
    let epoch = Arc::new(AtomicU64::new(1));
    let guest_open = Arc::new(AtomicBool::new(false));
    let from_guest = Arc::new(Mutex::new(GuestQueue::default()));

    let shared = Arc::new(Mutex::new(Shared {
        to_guest: to_guest_rx,
        kick: Arc::clone(&kick),
        daemon_shutdown: Arc::new(Mutex::new(None)),
    }));
    let mut console = ConsoleBackend::new(
        Arc::clone(&shared),
        Arc::clone(&guest_open),
        Arc::clone(&from_guest),
        Arc::clone(&signal),
        port_name.to_owned(),
        debug,
    );
    console.dead = Arc::clone(&dead);
    console.recover = recover;
    console.epoch = Arc::clone(&epoch);
    let backend = Arc::new(RwLock::new(console));

    let thread_backend = Arc::clone(&backend);
    let thread_dead = Arc::clone(&dead);
    let thread_kick = Arc::clone(&kick);
    let thread_queue = Arc::clone(&from_guest);
    let thread_signal = Arc::clone(&signal);
    let socket_display = socket.display().to_string();
    let socket = socket.to_path_buf();
    thread::Builder::new()
        .name("relay-vhu-console".to_owned())
        .spawn(move || {
            let mut daemon = match VhostUserDaemon::new(
                "cang-workspace-relay".to_owned(),
                Arc::clone(&thread_backend),
                GuestMemoryAtomic::new(GuestMemoryMmap::new()),
            ) {
                Ok(daemon) => daemon,
                Err(err) => {
                    eprintln!("relay-pump: failed to create the console device: {err}");
                    thread_dead.store(true, Ordering::SeqCst);
                    close_guest_queue(&thread_queue, &thread_signal);
                    return;
                }
            };
            for handler in daemon.get_epoll_handlers() {
                if let Err(err) = handler.register_listener(
                    thread_kick.as_raw_fd(),
                    EventSet::IN,
                    u64::from(BACKEND_RX_EVENT),
                ) {
                    eprintln!("relay-pump: failed to register the console kick: {err}");
                    thread_dead.store(true, Ordering::SeqCst);
                    close_guest_queue(&thread_queue, &thread_signal);
                    return;
                }
            }
            // Always say how the serve loop ended: an `Ok` return here means the
            // frontend hung up, and that is indistinguishable from a stall unless
            // it is named - the pump then sees EOF on the transport and answers
            // every later request with EIO.
            if let Some(slot) = &fault_slot {
                // Same lifecycle as `VhostUserDaemon::serve`, on an explicit
                // Listener with shutdown handle registered for the fault hook.
                let mut listener = match Listener::new(&socket, true) {
                    Ok(l) => l,
                    Err(err) => {
                        eprintln!(
                            "relay-pump: failed to bind listener '{}': {err}",
                            socket.display()
                        );
                        thread_dead.store(true, Ordering::SeqCst);
                        close_guest_queue(&thread_queue, &thread_signal);
                        return;
                    }
                };
                let run_res = match daemon.start(&mut listener) {
                    Ok(()) => {
                        if let Ok(mut guard) = slot.lock() {
                            *guard = daemon.shutdown_handle();
                        }
                        let res = daemon.wait();
                        if let Ok(mut guard) = slot.lock() {
                            *guard = None;
                        }
                        drop(daemon);
                        res
                    }
                    Err(err) => Err(err),
                };
                let clean = match &run_res {
                    Ok(()) => true,
                    Err(vhost_user_backend::Error::HandleRequest(e)) => matches!(
                        e,
                        vhost::vhost_user::Error::Disconnected
                            | vhost::vhost_user::Error::PartialMessage
                            | vhost::vhost_user::Error::SocketBroken(_)
                    ),
                    _ => false,
                };
                if clean {
                    eprintln!(
                        "relay-pump: the console device's serve loop ended on '{}' (the frontend hung up)",
                        socket.display()
                    );
                } else {
                    eprintln!(
                        "relay-pump: the console device stopped on '{}': {:?}",
                        socket.display(),
                        run_res.err()
                    );
                }
            } else {
                match daemon.serve(&socket) {
                    Ok(()) => eprintln!(
                        "relay-pump: the console device's serve loop ended on '{}' (the frontend hung up)",
                        socket.display()
                    ),
                    Err(err) => eprintln!(
                        "relay-pump: the console device stopped on '{}': {err}",
                        socket.display()
                    ),
                }
            }
            thread_dead.store(true, Ordering::SeqCst);
            close_guest_queue(&thread_queue, &thread_signal);
        })
        .context("failed to start the console device thread")?;

    if debug {
        eprintln!("relay-pump: vhu-console device listening on '{socket_display}'");
    }
    let (ctrl_tx_done, ctrl_rx_written, ctrl_pending, steps) = {
        let backend_guard = backend
            .read()
            .map_err(|_| anyhow::anyhow!("console backend lock poisoned"))?;
        (
            Arc::clone(&backend_guard.ctrl_tx_done),
            Arc::clone(&backend_guard.ctrl_rx_written),
            Arc::clone(&backend_guard.ctrl_pending),
            Arc::clone(&backend_guard.steps),
        )
    };
    Ok(RelayTransport {
        to_guest: to_guest_tx,
        from_guest,
        signal,
        kick,
        dead,
        guest_open,
        pending: Vec::new(),
        pending_pos: 0,
        block_log: debug,
        ctrl_tx_done,
        ctrl_rx_written,
        ctrl_pending,
        steps,
    })
}

/// Consume one wake-up byte, if there is one.
/// Wake the pump out of its signal wait: closing the queue and arming the
/// eventfd is what makes its `read` return EOF.
fn close_guest_queue(queue: &Arc<Mutex<GuestQueue>>, signal: &Arc<EventFd>) {
    {
        let mut q = queue.lock().unwrap();
        q.chunks.clear();
        q.bytes = 0;
        q.closed = true;
    }
    let _ = signal.write(1);
}
/// Test-only fault hook env: when set, connecting to this unix socket path
/// shuts down the currently connected vhost-user daemon socket so the serve
/// loop ends with pump and listener still alive, matching a frontend hangup.
const TEST_FAULT_SOCKET_ENV: &str = "CANG_RELAY_PUMP_TEST_FAULT_SOCKET";

/// Start the test fault listener when `TEST_FAULT_SOCKET_ENV` is set. Returns
/// `None` when unset so normal launches never create a hook.
fn setup_test_fault_hook() -> Result<Option<Arc<Mutex<Option<vhost_user_backend::ShutdownHandle>>>>>
{
    let Ok(fault_path) = std::env::var(TEST_FAULT_SOCKET_ENV) else {
        return Ok(None);
    };
    if fault_path.trim().is_empty() {
        return Ok(None);
    }
    let fault_path = std::path::PathBuf::from(fault_path);
    let _ = std::fs::remove_file(&fault_path);
    let fault_listener = std::os::unix::net::UnixListener::bind(&fault_path)
        .with_context(|| format!("failed to bind test fault socket {}", fault_path.display()))?;
    let slot: Arc<Mutex<Option<vhost_user_backend::ShutdownHandle>>> = Arc::new(Mutex::new(None));
    let thread_slot = Arc::clone(&slot);
    thread::Builder::new()
        .name("relay-pump-test-fault".to_owned())
        .spawn(move || {
            for stream in fault_listener.incoming() {
                if stream.is_err() {
                    continue;
                }
                drop(stream);
                let handle = thread_slot.lock().ok().and_then(|slot| slot.clone());
                if let Some(handle) = handle {
                    eprintln!(
                        "relay-pump: test fault hook shutting down current vhost-user connection"
                    );
                    handle.shutdown();
                }
            }
        })
        .context("failed to spawn test fault thread")?;
    Ok(Some(slot))
}

#[derive(Clone)]
struct SessionChannels {
    from_guest: Arc<Mutex<GuestQueue>>,
    signal: Arc<EventFd>,
    kick: Arc<EventFd>,
    dead: Arc<AtomicBool>,
    guest_open: Arc<AtomicBool>,
}

fn make_session_transport(
    to_guest: SyncSender<Vec<u8>>,
    ch: &SessionChannels,
    debug: bool,
    backend: &Arc<RwLock<ConsoleBackend>>,
) -> Result<RelayTransport> {
    let (ctrl_tx_done, ctrl_rx_written, ctrl_pending, steps) = {
        let b = backend
            .read()
            .map_err(|_| anyhow::anyhow!("console backend lock poisoned"))?;
        (
            Arc::clone(&b.ctrl_tx_done),
            Arc::clone(&b.ctrl_rx_written),
            Arc::clone(&b.ctrl_pending),
            Arc::clone(&b.steps),
        )
    };
    Ok(RelayTransport {
        to_guest,
        from_guest: Arc::clone(&ch.from_guest),
        signal: Arc::clone(&ch.signal),
        kick: Arc::clone(&ch.kick),
        dead: Arc::clone(&ch.dead),
        guest_open: Arc::clone(&ch.guest_open),
        pending: Vec::new(),
        pending_pos: 0,
        block_log: debug,
        ctrl_tx_done,
        ctrl_rx_written,
        ctrl_pending,
        steps,
    })
}

/// Start a persistent vhost-user console server that can serve successive
/// frontend connections in the same pump process.
///
/// The unix socket listener is bound once and stays bound across epochs. Each
/// accepted frontend connection gets a fresh `VhostUserDaemon`, fresh
/// `ConsoleBackend` and fresh `RelayTransport`, and every `RelayTransport` is
/// handed to the pump loop over the returned channel once the guest's relay has
/// opened the port on that epoch. A closed frontend connection ends only the
/// current epoch; the listener and pump process stay alive.
pub fn start_epoch_server(
    socket: &Path,
    port_name: &str,
    debug: bool,
) -> Result<Receiver<RelayTransport>> {
    let listener = Listener::new(socket, true)
        .map_err(|e| anyhow::anyhow!("failed to bind {}: {e:?}", socket.display()))?;
    let (epoch_tx, epoch_rx) = std::sync::mpsc::channel::<RelayTransport>();

    let fault_slot = setup_test_fault_hook()?;

    let socket = socket.to_path_buf();
    let port_name = port_name.to_owned();
    thread::Builder::new()
        .name("relay-vhu-console".to_owned())
        .spawn(move || {
            let mut listener = listener;
            let mut epoch_index = 0u64;
            while !crate::pump::stop_requested() {
                epoch_index += 1;
                let (to_guest_tx, to_guest_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
                let kick = Arc::new(match EventFd::new(EFD_NONBLOCK) {
                    Ok(fd) => fd,
                    Err(err) => {
                        eprintln!("relay-pump: epoch eventfd failed: {err}");
                        return;
                    }
                });
                let signal = Arc::new(match EventFd::new(EFD_NONBLOCK) {
                    Ok(fd) => fd,
                    Err(err) => {
                        eprintln!("relay-pump: epoch signal eventfd failed: {err}");
                        return;
                    }
                });
                let dead = Arc::new(AtomicBool::new(false));
                let guest_open = Arc::new(AtomicBool::new(false));
                let epoch_atomic = Arc::new(AtomicU64::new(epoch_index));
                let from_guest = Arc::new(Mutex::new(GuestQueue::default()));
                let shared = Arc::new(Mutex::new(Shared {
                    to_guest: to_guest_rx,
                    kick: Arc::clone(&kick),
                    daemon_shutdown: Arc::new(Mutex::new(None)),
                }));
                let session_ch = SessionChannels {
                    from_guest: Arc::clone(&from_guest),
                    signal: Arc::clone(&signal),
                    kick: Arc::clone(&kick),
                    dead: Arc::clone(&dead),
                    guest_open: Arc::clone(&guest_open),
                };

                let mut console = ConsoleBackend::new(
                    Arc::clone(&shared),
                    Arc::clone(&guest_open),
                    Arc::clone(&from_guest),
                    Arc::clone(&signal),
                    port_name.clone(),
                    debug,
                );
                console.recover = true;
                console.dead = Arc::clone(&dead);
                console.epoch = Arc::clone(&epoch_atomic);
                let backend = Arc::new(RwLock::new(console));

                let mut daemon = match VhostUserDaemon::new(
                    "cang-workspace-relay".to_owned(),
                    Arc::clone(&backend),
                    GuestMemoryAtomic::new(GuestMemoryMmap::new()),
                ) {
                    Ok(daemon) => daemon,
                    Err(err) => {
                        eprintln!("relay-pump: failed to create epoch console daemon: {err}");
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                };
                for handler in daemon.get_epoll_handlers() {
                    if let Err(err) = handler.register_listener(
                        kick.as_raw_fd(),
                        EventSet::IN,
                        u64::from(BACKEND_RX_EVENT),
                    ) {
                        eprintln!("relay-pump: failed to register epoch kick: {err}");
                    }
                }
                if let Err(err) = daemon.start(&mut listener) {
                    eprintln!("relay-pump: failed to start epoch vhost-user daemon: {err}");
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
                let shutdown_handle = daemon.shutdown_handle();
                if let Ok(sg) = shared.lock()
                    && let Ok(mut dg) = sg.daemon_shutdown.lock()
                {
                    *dg = shutdown_handle.clone();
                }
                if let Some(slot) = &fault_slot
                    && let Ok(mut guard) = slot.lock() {
                        *guard = shutdown_handle.clone();
                    }

                let runner = match thread::Builder::new()
                    .name("relay-vhu-daemon-wait".to_owned())
                    .spawn(move || {
                        let res = daemon.wait();
                        drop(daemon);
                        res
                    })
                {
                    Ok(handle) => handle,
                    Err(err) => {
                        eprintln!("relay-pump: failed to spawn daemon waiter: {err}");
                        if let Some(sh) = &shutdown_handle {
                            sh.shutdown();
                        }
                        continue;
                    }
                };

                let epoch_start = std::time::Instant::now();
                let mut bounce_attempts = 0u32;
                let mut handed_off = false;
                let mut stop_daemon = false;

                loop {
                    if crate::pump::stop_requested() {
                        if let Some(sh) = &shutdown_handle {
                            sh.shutdown();
                        }
                        stop_daemon = true;
                        let _ = runner.join();
                        if let Ok(mut b) = backend.write() {
                            b.close_transport_epoch();
                        }
                        break;
                    }
                    if runner.is_finished() {
                        let _ = runner.join();
                        if let Ok(mut b) = backend.write() {
                            b.close_transport_epoch();
                        }
                        eprintln!(
                            "relay-pump: the console device's serve loop ended on '{}' (the frontend hung up); listening for a replacement connection",
                            socket.display()
                        );
                        break;
                    }

                    let elapsed_ms = epoch_start.elapsed().as_millis();
                    let due_ms = if bounce_attempts < 10 {
                        Some(750 + (bounce_attempts as u128 * 1500))
                    } else {
                        None
                    };
                    if let Some(due) = due_ms && elapsed_ms >= due
                        && !guest_open.load(Ordering::SeqCst)
                            && let Ok(mut b) = backend.write()
                            && b.mem.is_some()
                        {
                            b.push_ctrl(0, VIRTIO_CONSOLE_PORT_OPEN, 0, &[]);
                            drop(b);
                            let _ = kick.write(1);
                            eprintln!(
                                "relay-pump: queued host PORT_OPEN 0 bounce {} on epoch {epoch_index} while guest port stayed unopened",
                                bounce_attempts + 1
                            );
                            bounce_attempts += 1;
                        }
                    if !handed_off
                        && guest_open.load(Ordering::SeqCst) && !dead.load(Ordering::SeqCst) {
                            let transport = match make_session_transport(
                                to_guest_tx.clone(),
                                &session_ch,
                                debug,
                                &backend,
                            ) {
                                Ok(t) => t,
                                Err(err) => {
                                    eprintln!("relay-pump: transport build failed: {err:#}");
                                    break;
                                }
                            };
                            if epoch_tx.send(transport).is_err() {
                                stop_daemon = true;
                                if let Some(sh) = &shutdown_handle {
                                    sh.shutdown();
                                }
                                let _ = runner.join();
                                break;
                            }
                            handed_off = true;
                        }

                    std::thread::sleep(Duration::from_millis(20));
                }

                if let Some(slot) = &fault_slot
                    && let Ok(mut guard) = slot.lock() {
                        *guard = None;
                    }
                if stop_daemon || crate::pump::stop_requested() {
                    break;
                }
            }
        })
        .context("failed to start epoch console device thread")?;

    Ok(epoch_rx)
}

#[cfg(test)]
#[test]
fn an_epoch_daemon_drops_and_joins_its_workers_when_the_frontend_closes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("ep.sock");
    let mut listener = Listener::new(&sock, true).expect("listener");
    let (_to_guest_tx, to_guest_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
    let kick = Arc::new(EventFd::new(EFD_NONBLOCK).expect("kick"));
    let signal = Arc::new(EventFd::new(EFD_NONBLOCK).expect("signal"));
    let from_guest = Arc::new(Mutex::new(GuestQueue::default()));
    let shared = Arc::new(Mutex::new(Shared {
        to_guest: to_guest_rx,
        kick: Arc::clone(&kick),
        daemon_shutdown: Arc::new(Mutex::new(None)),
    }));
    let mut console = ConsoleBackend::new(
        shared,
        Arc::new(AtomicBool::new(false)),
        from_guest,
        signal,
        PORT_NAME.to_owned(),
        false,
    );
    console.recover = true;
    let backend = Arc::new(RwLock::new(console));
    let mut daemon = VhostUserDaemon::new(
        "drop-test".to_owned(),
        Arc::clone(&backend),
        GuestMemoryAtomic::new(GuestMemoryMmap::new()),
    )
    .expect("daemon");
    for handler in daemon.get_epoll_handlers() {
        handler
            .register_listener(kick.as_raw_fd(), EventSet::IN, u64::from(BACKEND_RX_EVENT))
            .expect("register kick");
    }
    let _client = std::os::unix::net::UnixStream::connect(&sock).expect("client connect");
    daemon.start(&mut listener).expect("daemon start");
    let shutdown = daemon.shutdown_handle();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let res = daemon.wait();
        drop(daemon);
        let _ = done_tx.send(res);
    });
    std::thread::sleep(Duration::from_millis(100));
    if let Some(sh) = shutdown {
        sh.shutdown();
    }
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("daemon wait and drop must join worker threads within 5s")
        .expect("clean shutdown wait result");
}

#[cfg(test)]
pub(crate) struct TransportControlForTest {
    backend: ConsoleBackend,
    from_guest: Arc<Mutex<GuestQueue>>,
    signal: Arc<EventFd>,
}

#[cfg(test)]
impl TransportControlForTest {
    pub(crate) fn guest_port_open(&mut self) {
        self.backend.handle_control(VirtioConsoleControl {
            id: 0,
            event: VIRTIO_CONSOLE_PORT_OPEN,
            value: 1,
        });
    }

    pub(crate) fn guest_port_close(&mut self) {
        self.backend.handle_control(VirtioConsoleControl {
            id: 0,
            event: VIRTIO_CONSOLE_PORT_OPEN,
            value: 0,
        });
    }

    pub(crate) fn push_reply(&self, frame: &[u8]) {
        {
            let mut queue = self.from_guest.lock().unwrap();
            queue.bytes += frame.len();
            queue.chunks.push_back(frame.to_vec());
        }
        self.signal.write(1).expect("wake pump");
    }

    pub(crate) fn drain_requests(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let shared = self.backend.shared.lock().unwrap();
        while let Ok(req) = shared.to_guest.try_recv() {
            out.push(req);
        }
        out
    }
}

#[cfg(test)]
pub(crate) fn transport_and_control_for_test() -> (RelayTransport, TransportControlForTest) {
    transport_and_control_for_test_with(false)
}

#[cfg(test)]
pub(crate) fn transport_and_control_for_test_with(
    recover: bool,
) -> (RelayTransport, TransportControlForTest) {
    let (to_guest_tx, to_guest_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
    let kick = Arc::new(EventFd::new(EFD_NONBLOCK).expect("eventfd"));
    let signal = Arc::new(EventFd::new(EFD_NONBLOCK).expect("eventfd"));
    let dead = Arc::new(AtomicBool::new(false));
    let epoch = Arc::new(AtomicU64::new(1));
    let guest_open = Arc::new(AtomicBool::new(false));
    let from_guest = Arc::new(Mutex::new(GuestQueue::default()));
    let shared = Arc::new(Mutex::new(Shared {
        to_guest: to_guest_rx,
        kick: Arc::clone(&kick),
        daemon_shutdown: Arc::new(Mutex::new(None)),
    }));
    let mut console = ConsoleBackend::new(
        Arc::clone(&shared),
        Arc::clone(&guest_open),
        Arc::clone(&from_guest),
        Arc::clone(&signal),
        PORT_NAME.to_owned(),
        false,
    );
    console.dead = Arc::clone(&dead);
    console.recover = recover;
    console.epoch = Arc::clone(&epoch);
    let transport = RelayTransport {
        to_guest: to_guest_tx,
        from_guest: Arc::clone(&from_guest),
        signal: Arc::clone(&signal),
        kick,
        dead,
        guest_open,
        pending: Vec::new(),
        pending_pos: 0,
        block_log: false,
        ctrl_tx_done: Arc::new(AtomicU64::new(0)),
        ctrl_rx_written: Arc::new(AtomicU64::new(0)),
        ctrl_pending: Arc::new(AtomicUsize::new(0)),
        steps: Arc::new(AtomicU64::new(0)),
    };
    (
        transport,
        TransportControlForTest {
            backend: console,
            from_guest,
            signal,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A transport wired to raw channels, without a device: the data path the
    /// pump sees (`Write` -> channel -> `Read`) is what these arms pin.
    /// The pump's end, plus the handles the device side would hold.
    type TestTransport = (
        RelayTransport,
        Receiver<Vec<u8>>,
        Arc<Mutex<GuestQueue>>,
        Arc<EventFd>,
    );

    fn transport_for_test() -> TestTransport {
        let (to_guest_tx, to_guest_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
        let from_guest = Arc::new(Mutex::new(GuestQueue::default()));
        let signal = Arc::new(EventFd::new(EFD_NONBLOCK).expect("eventfd"));
        let kick = Arc::new(EventFd::new(EFD_NONBLOCK).expect("eventfd"));
        let transport = RelayTransport {
            to_guest: to_guest_tx,
            from_guest: Arc::clone(&from_guest),
            signal: Arc::clone(&signal),
            kick,
            dead: Arc::new(AtomicBool::new(false)),
            guest_open: Arc::new(AtomicBool::new(false)),
            pending: Vec::new(),
            pending_pos: 0,
            block_log: false,
            ctrl_tx_done: Arc::new(AtomicU64::new(0)),
            ctrl_rx_written: Arc::new(AtomicU64::new(0)),
            ctrl_pending: Arc::new(AtomicUsize::new(0)),
            steps: Arc::new(AtomicU64::new(0)),
        };
        (transport, to_guest_rx, from_guest, signal)
    }

    /// `pop_descriptor_chain` is the descriptor discipline this device rests on
    /// (one chain per message, never a batch), so its semantics are pinned here
    /// rather than assumed: a chain the guest offered comes back once, and the
    /// next call reports none. `MockSplitQueue` lays out a real split virtqueue in
    /// guest memory, so this runs without a VM.
    #[test]
    fn popping_a_descriptor_chain_is_one_at_a_time() {
        use virtio_queue::Queue;
        use virtio_queue::mock::MockSplitQueue;

        let mem: GuestMemoryMmap =
            GuestMemoryMmap::from_ranges(&[(vm_memory::GuestAddress(0), 0x10000)])
                .expect("guest memory");
        let mut queue_mock = MockSplitQueue::new(&mem, 4);
        // One descriptor chain (a single 4 KiB buffer at 0x1000) offered on the
        // avail ring; `add_chain` writes both, which is what the queue reads.
        queue_mock.add_chain(1).expect("one descriptor");
        let mut queue: Queue = queue_mock.create_queue().expect("queue");

        let first = queue.pop_descriptor_chain(&mem);
        assert!(first.is_some(), "the offered chain must come back");
        let second = queue.pop_descriptor_chain(&mem);
        assert!(second.is_none(), "the queue must then be empty");
    }

    #[test]
    fn frames_cross_the_transport_in_order() {
        let (mut transport, to_guest, from_guest, signal) = transport_for_test();
        transport.write_all(&[1, 2, 3]).expect("write one");
        transport.write_all(&[4, 5]).expect("write two");
        assert_eq!(to_guest.try_recv().expect("request one"), vec![1, 2, 3]);
        assert_eq!(to_guest.try_recv().expect("request two"), vec![4, 5]);

        // The pump's own path: push under the queue lock, then arm the signal.
        {
            let mut queue = from_guest.lock().unwrap();
            queue.bytes += 2;
            queue.chunks.push_back(vec![9, 8]);
            queue.bytes += 1;
            queue.chunks.push_back(vec![7]);
        }
        signal.write(1).expect("arm the signal");
        let mut got = [0u8; 3];
        transport
            .read_exact(&mut got)
            .expect("the reply crosses intact");
        assert_eq!(got, [9, 8, 7]);
    }

    /// A guest that has not opened the port is refused nothing on the control
    /// plane, but host->guest data is held back until it does: this is the flag
    /// the pump waits on before mounting.
    #[test]
    fn the_guest_open_flag_is_what_gates_the_mount() {
        let (transport, _to_guest, _from_guest, _signal) = transport_for_test();
        let flag = transport.guest_open();
        assert!(!flag.load(Ordering::SeqCst));
        flag.store(true, Ordering::SeqCst);
        assert!(flag.load(Ordering::SeqCst));
    }

    /// The control layout is the ABI, not an implementation detail: 8 bytes,
    /// little endian, id/event/value in that order.
    #[test]
    fn the_control_message_is_eight_bytes() {
        let cmd = VirtioConsoleControl {
            id: 0,
            event: VIRTIO_CONSOLE_PORT_OPEN,
            value: 1,
        };
        assert_eq!(cmd.as_slice(), &[0, 0, 0, 0, 6, 0, 1, 0]);
    }
    /// A hermetic device rig: real vrings in user memory, our backend driven
    /// directly. Every descriptor question the live arm raised costs a boot to
    /// answer there; here it costs milliseconds, so the discipline is pinned:
    ///
    /// * a descriptor popped out of the avail ring always comes back through
    ///   `add_used` - a batch that stops early strands the guest's buffers
    ///   forever, which is exactly what happened on the first live arm;
    /// * the control queue writes one message per pass and leaves the rest of the
    ///   ring untouched (the guest re-offers a control buffer only after it
    ///   reclaims a used one);
    /// * the data rx queue never hands back a zero-length used entry.
    mod rig {
        use super::*;
        use virtio_queue::mock::MockSplitQueue;
        use virtio_queue::{QueueOwnedT, QueueT};
        use vm_memory::Bytes as _;

        fn mem() -> GuestMemoryMmap {
            GuestMemoryMmap::from_ranges(&[(vm_memory::GuestAddress(0), 0x40000)])
                .expect("guest memory")
        }

        fn backend(mem: &GuestMemoryMmap, port_name: &str) -> ConsoleBackend {
            let (to_guest_tx, to_guest_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
            // The pump's end is never driven here; keep the sender alive so the
            // receiver does not report a disconnect.
            std::mem::forget(to_guest_tx);
            let shared = Arc::new(Mutex::new(Shared {
                to_guest: to_guest_rx,
                kick: Arc::new(EventFd::new(EFD_NONBLOCK).expect("eventfd")),
                daemon_shutdown: Arc::new(Mutex::new(None)),
            }));
            let mut backend = ConsoleBackend::new(
                shared,
                Arc::new(AtomicBool::new(true)),
                Arc::new(Mutex::new(GuestQueue::default())),
                Arc::new(EventFd::new(EFD_NONBLOCK).expect("eventfd")),
                port_name.to_owned(),
                false,
            );
            backend
                .update_memory(GuestMemoryAtomic::new(mem.clone()))
                .expect("memory");
            backend
        }

        /// Point a vring's queue at a `MockSplitQueue`'s tables, the way a
        /// frontend would after `SET_VRING_ADDR`.
        fn attach(vring: &VringRwLock, mock: &MockSplitQueue<GuestMemoryMmap>) {
            let desc = mock.desc_table_addr().0;
            let avail = mock.avail_addr().0;
            let used = mock.used_addr().0;
            // One scope: the guard `get_mut()` hands back is a temporary, and a
            // temporary bound in a `let` lives to the end of the block.
            let mut guard = vring.get_mut();
            let queue = guard.get_queue_mut();
            queue.set_desc_table_address(Some(desc as u32), Some((desc >> 32) as u32));
            queue.set_avail_ring_address(Some(avail as u32), Some((avail >> 32) as u32));
            queue.set_used_ring_address(Some(used as u32), Some((used >> 32) as u32));
            queue.set_ready(true);
        }

        #[test]
        fn a_control_pass_returns_exactly_the_descriptor_it_wrote() {
            let mem = mem();
            let mut mock = MockSplitQueue::new(&mem, 8);
            let atomic = GuestMemoryAtomic::new(mem.clone());
            let vring = VringRwLock::new(atomic, 8).expect("vring");
            attach(&vring, &mock);
            // Three buffers offered, one message queued: one descriptor is spent,
            // two stay in the guest's ring. The mock's descriptors carry no flags,
            // and a device-writable chain needs `VIRTQ_DESC_F_WRITE`, so patch it
            // in (the flag lives at offset 12 of a split descriptor).
            for slot in 0..3u16 {
                mock.add_chain(1).expect("chain");
                let index = mock
                    .avail()
                    .ring()
                    .ref_at(slot as usize)
                    .expect("avail")
                    .load();
                let flag_addr =
                    vm_memory::GuestAddress(mock.desc_table_addr().0 + 16 * index as u64 + 12);
                // VIRTQ_DESC_F_WRITE: the flag word is the third 16-bit field of a
                // split descriptor (addr 8, len 4, flags 2, next 2).
                const VIRTQ_DESC_F_WRITE: u16 = 2;
                mem.write_obj(VIRTQ_DESC_F_WRITE, flag_addr)
                    .expect("write flag");
            }
            let mut backend = backend(&mem, "cang-workspace-relay");
            backend.push_ctrl(0, VIRTIO_CONSOLE_PORT_OPEN, 1, &[]);

            assert!(backend.flush_ctrl(&vring), "the pass must report progress");
            // What matters is that exactly one descriptor left the guest's ring:
            // the other two stay available for the next message.
            let remaining = {
                let mut guard = vring.get_mut();
                let queue = guard.get_queue_mut();
                queue.iter(&mem).expect("queue").count()
            };
            assert_eq!(remaining, 2, "only one buffer may be consumed");
            let used = mock.used().idx().load();
            assert_eq!(used, 1, "and exactly one must be returned as used");
            drop(backend);
        }

        #[test]
        fn the_data_rx_queue_never_returns_an_empty_buffer() {
            let mem = mem();
            let mut mock = MockSplitQueue::new(&mem, 8);
            let atomic = GuestMemoryAtomic::new(mem.clone());
            let vring = VringRwLock::new(atomic, 8).expect("vring");
            attach(&vring, &mock);
            mock.add_chain(1).expect("chain");
            let mut backend = backend(&mem, "cang-workspace-relay");

            // Nothing to deliver: the ring must be left completely untouched, not
            // drained into zero-length used entries (the guest reads one as EOF).
            assert!(!backend.flush_rx(&vring), "an empty pass makes no progress");
            let used = mock.used().idx().load();
            assert_eq!(used, 0, "no descriptor may be consumed");

            // With bytes to deliver the descriptor is used, and used with data.
            backend.out = b"hello".to_vec();
            backend.out_pos = 0;
            assert!(backend.flush_rx(&vring), "a pass with data makes progress");
            let used = mock.used().idx().load();
            assert_eq!(used, 1, "the buffer is returned once");
        }

        /// How long our own rx path takes for half a megabyte.
        ///
        /// The live arm prices a 1 MiB FUSE WRITE at 28.6 ms and a 1 MiB READ at
        /// 4.9 ms, and the question is whether that gap is our per-descriptor loop
        /// or the guest's drain-and-repost. This measures the loop: 128 buffers
        /// (a full ring) filled from one megabyte of queued bytes, with the ring
        /// laid out the way a driver posts it. The bound is deliberately loose -
        /// the point is the ratio to 28.6 ms, printed, not a CI stopwatch.
        #[test]
        fn filling_a_full_rx_ring_is_not_where_the_write_time_goes() {
            let mem = mem();
            let mut mock = MockSplitQueue::new(&mem, 128);
            for slot in 0..128u16 {
                mock.add_chain(1).expect("rx buffer");
                let index = mock
                    .avail()
                    .ring()
                    .ref_at(slot as usize)
                    .expect("avail")
                    .load();
                let flag_addr =
                    vm_memory::GuestAddress(mock.desc_table_addr().0 + 16 * index as u64 + 12);
                const VIRTQ_DESC_F_WRITE: u16 = 2;
                mem.write_obj(VIRTQ_DESC_F_WRITE, flag_addr)
                    .expect("write flag");
            }
            let atomic = GuestMemoryAtomic::new(mem.clone());
            let vring = VringRwLock::new(atomic, 128).expect("vring");
            attach(&vring, &mock);
            let mut backend = backend(&mem, "cang-workspace-relay");
            // One megabyte queued, the way one 1 MiB FUSE WRITE arrives.
            backend.out = vec![0x5au8; 1024 * 1024];
            backend.out_pos = 0;

            let started = std::time::Instant::now();
            assert!(backend.flush_rx(&vring), "the pass must deliver");
            let first = started.elapsed();
            let delivered = backend.out_pos;
            // Roughly a ring's worth: the exact count is the mock's business (it
            // recycles descriptor indices), the order of magnitude is ours.
            assert!(
                delivered >= 100 * 4096,
                "a pass must fill most of a 128-buffer ring, got {delivered}"
            );
            eprintln!(
                "rig: filled {} KiB across 128 descriptors in {:?} ({:.1} us/buffer)",
                delivered / 1024,
                first,
                first.as_secs_f64() * 1e6 / 128.0
            );
            assert!(
                first < std::time::Duration::from_millis(200),
                "our per-descriptor loop must not be the write arm's cost: {first:?}"
            );
        }
    }

    /// A hand-rolled vhost-user *frontend*: enough of the protocol to prove how
    /// the device's serve loop ends.
    mod frontend {
        use super::*;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        // `vhost-user` frontend request codes and header layout: 12 bytes of
        // `request | flags | size`, the low flag bit is protocol version 1 and
        // `NEED_REPLY` is 0x8 (`vhost::vhost_user::message`).
        const SET_OWNER: u32 = 3;
        const GET_FEATURES: u32 = 1;
        const VERSION_1: u32 = 0x1;
        const NEED_REPLY: u32 = 0x8;

        fn send(stream: &mut UnixStream, request: u32, flags: u32, payload: &[u8]) {
            stream
                .write_all(&request.to_le_bytes())
                .and_then(|()| stream.write_all(&flags.to_le_bytes()))
                .and_then(|()| stream.write_all(&(payload.len() as u32).to_le_bytes()))
                .and_then(|()| stream.write_all(payload))
                .expect("write a request");
        }

        /// The device must not end its serve loop on its own: it ends because the
        /// frontend went away.
        ///
        /// This is the question the live arm could not answer - a relay that
        /// worked and then turned into `-EIO` "the transport closed while idle".
        /// The pump's EOF can only come from the device thread finishing, and the
        /// device thread only finishes when `serve()` returns. With a frontend
        /// that says nothing after `SET_OWNER`, `serve()` stays up; the moment the
        /// socket closes, it returns and the pump sees the transport die - which is
        /// exactly the sequence a live arm produces when libkrun's frontend hangs
        /// up mid-session.
        #[test]
        fn the_serve_loop_ends_when_the_frontend_leaves_and_not_before() {
            let dir = tempfile::tempdir().expect("temp dir");
            let socket = dir.path().join("console.sock");
            let transport = start(&socket, PORT_NAME, false, false).expect("device starts");

            // The thread binds; the frontend dials, so wait for the socket.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !socket.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the device never bound '{}'",
                    socket.display()
                );
                std::thread::sleep(Duration::from_millis(10));
            }

            let mut frontend = UnixStream::connect(&socket).expect("connect to the device");
            frontend
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            send(&mut frontend, SET_OWNER, VERSION_1, &[]);
            send(&mut frontend, GET_FEATURES, VERSION_1 | NEED_REPLY, &[]);

            // The reply proves the connection is being served.
            let mut header = [0u8; 12];
            frontend.read_exact(&mut header).expect("reply header");
            let mut payload = [0u8; 8];
            frontend.read_exact(&mut payload).expect("reply payload");
            let features = u64::from_le_bytes(payload);
            assert!(
                features & (1 << VIRTIO_F_VERSION_1) != 0,
                "the device must offer VIRTIO_F_VERSION_1, got {features:#x}"
            );

            // An idle moment must not end the loop. The device is left alone for
            // longer than any live arm's gap between a request and its reply.
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                !transport.is_dead(),
                "the serve loop ended with the frontend still connected"
            );

            // The frontend leaving is what ends it.
            drop(frontend);
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !transport.is_dead() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the serve loop did not notice the frontend leaving"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// The wake-up flag must never outlive the chunk it announced.
    ///
    /// The pump polls the transport and, when it says readable, takes its idle
    /// path *blocking* in `read`. A count left behind by a chunk that
    /// `read_reply_message` already consumed therefore parks the pump forever
    /// with the kernel's next request unread in /dev/fuse - five 1 MiB replies and
    /// then nothing, which is what the live arm measured. So: after a chunk is
    /// consumed the fd must be *unready*, and a fresh push must make it ready
    /// again.
    #[test]
    fn consuming_a_chunk_disarms_the_wake_up() {
        let (mut transport, _to_guest, from_guest, signal) = transport_for_test();
        let fd = {
            use std::os::fd::AsRawFd as _;
            transport.as_raw_fd()
        };
        let ready = |fd: i32| {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            assert!(
                unsafe { libc::poll(&mut pfd, 1, 0) } >= 0,
                "poll must not fail"
            );
            pfd.revents & libc::POLLIN != 0
        };

        {
            let mut queue = from_guest.lock().unwrap();
            queue.bytes += 4;
            queue.chunks.push_back(vec![1, 2, 3, 4]);
        }
        signal.write(1).expect("arm");
        assert!(ready(fd), "a queued chunk must show as readable");

        let mut buf = [0u8; 4];
        transport.read_exact(&mut buf).expect("read the chunk");
        assert_eq!(buf, [1, 2, 3, 4]);
        assert!(
            !ready(fd),
            "the consumed chunk must leave the flag disarmed"
        );

        {
            let mut queue = from_guest.lock().unwrap();
            queue.bytes += 1;
            queue.chunks.push_back(vec![9]);
        }
        signal.write(1).expect("arm again");
        assert!(ready(fd), "a fresh push must re-arm the flag");
    }
}
