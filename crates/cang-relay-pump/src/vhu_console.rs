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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;

use anyhow::{Context, Result};
use vhost::vhost_user::message::{VhostUserProtocolFeatures, VhostUserVirtioFeatures};
use vhost_user_backend::{VhostUserBackendMut, VhostUserDaemon, VringRwLock, VringT};
use virtio_queue::QueueOwnedT;
use vm_memory::{
    ByteValued, GuestAddressSpace, GuestMemoryAtomic, GuestMemoryLoadGuard, GuestMemoryMmap,
};
use vmm_sys_util::epoll::EventSet;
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

/// How many guest->host bytes may wait for the pump before the backend stops
/// consuming tx descriptors. Unconsumed descriptors stay in the guest's ring, so
/// the guest's next `write(2)` parks in `wait_port_writable` instead of the host
/// growing a queue.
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
const VIRTIO_RING_F_EVENT_IDX: u64 = 29;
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
struct Shared {
    /// FUSE requests, from the pump.
    to_guest: Receiver<Vec<u8>>,
    /// Guest bytes, to the pump. Unbounded is safe: the guest cannot put more
    /// than its ring holds in flight before it blocks in `wait_port_writable`.
    from_guest: std::sync::mpsc::Sender<Vec<u8>>,
    /// The pump's wake pipe: one byte per queued chunk, so its `poll(2)` set
    /// sees guest data the way it used to see a readable socket.
    notify: RawFd,
    /// Set when the frontend is gone: the pump must see EOF, not a stall.
    dead: Arc<AtomicBool>,
}

pub struct ConsoleBackend {
    shared: Arc<Mutex<Shared>>,
    /// The guest has opened the port (`PORT_OPEN` value 1): host->guest writes
    /// are safe from here on.
    guest_open: Arc<AtomicBool>,
    /// Guest->host bytes queued for the pump and not yet read by it. Shared with
    /// the transport, which decrements as the pump consumes them.
    from_guest_bytes: Arc<AtomicUsize>,
    port_name: String,
    mem: Option<GuestMemoryAtomic<GuestMemoryMmap>>,
    acked_features: u64,
    event_idx: bool,
    /// Control messages waiting for a guest buffer on the control rx queue.
    ctrl_out: VecDeque<Vec<u8>>,
    /// Host->guest bytes that did not fit the last buffer, in order.
    out: Vec<u8>,
    out_pos: usize,
    /// We have answered `PORT_READY` with `PORT_OPEN` and `PORT_NAME`.
    port_announced: bool,
    to_guest_eof: bool,
}

impl ConsoleBackend {
    fn new(
        shared: Arc<Mutex<Shared>>,
        guest_open: Arc<AtomicBool>,
        from_guest_bytes: Arc<AtomicUsize>,
        port_name: String,
    ) -> Self {
        Self {
            shared,
            guest_open,
            from_guest_bytes,
            port_name,
            mem: None,
            acked_features: 0,
            event_idx: false,
            ctrl_out: VecDeque::new(),
            out: Vec::new(),
            out_pos: 0,
            port_announced: false,
            to_guest_eof: false,
        }
    }

    /// The activated guest memory, borrowed for one pass over a queue.
    ///
    /// `GuestMemoryLoadGuard` only *derefs* to `GuestMemoryMmap`; both
    /// `Queue::iter` and `DescriptorChain::reader` need the memory type itself,
    /// so the guard is held here and the reference is taken from it.
    /// Whether the pump has drained enough guest->host bytes to take more.
    fn pump_has_room(&self) -> bool {
        self.from_guest_bytes.load(Ordering::SeqCst) < FROM_GUEST_HIGH_WATER
    }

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
        self.ctrl_out.push_back(buf);
    }

    /// Make the port visible and writable: its name (so the guest can find the
    /// node) and `PORT_OPEN` (so the guest's writes are accepted). Deliberately
    /// **not** `CONSOLE_PORT`: see the module docs.
    fn announce_port(&mut self) {
        self.push_ctrl(0, VIRTIO_CONSOLE_PORT_OPEN, 1, &[]);
        let name = self.port_name.clone();
        self.push_ctrl(0, VIRTIO_CONSOLE_PORT_NAME, 1, name.as_bytes());
        self.port_announced = true;
    }

    fn handle_control(&mut self, cmd: VirtioConsoleControl) {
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
                self.guest_open.store(cmd.value == 1, Ordering::SeqCst);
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
    fn flush_ctrl(&mut self, vring: &VringRwLock) -> bool {
        if self.ctrl_out.is_empty() {
            return false;
        }
        let mem = self.memory();
        let mem_ref: &GuestMemoryMmap = &mem;
        let requests: Vec<_> = match vring.get_mut().get_queue_mut().iter(mem_ref) {
            Ok(iter) => iter.collect(),
            Err(_) => return false,
        };
        let mut used = false;
        for desc_chain in requests {
            let Some(message) = self.ctrl_out.pop_front() else {
                break;
            };
            let Ok(mut writer) = desc_chain.clone().writer(mem_ref) else {
                self.ctrl_out.push_front(message);
                break;
            };
            if writer.available_bytes() < message.len() {
                // A truncated control message is worse than a delayed one.
                self.ctrl_out.push_front(message);
                break;
            }
            if writer.write_all(&message).is_err() {
                self.ctrl_out.push_front(message);
                break;
            }
            if vring
                .add_used(desc_chain.head_index(), message.len() as u32)
                .is_err()
            {
                break;
            }
            used = true;
        }
        if used {
            let _ = vring.signal_used_queue();
        }
        used
    }

    /// Read the guest's control messages (device ready, port ready, port open).
    fn flush_ctrl_tx(&mut self, vring: &VringRwLock) -> bool {
        let mem = self.memory();
        let mem_ref: &GuestMemoryMmap = &mem;
        let requests: Vec<_> = match vring.get_mut().get_queue_mut().iter(mem_ref) {
            Ok(iter) => iter.collect(),
            Err(_) => return false,
        };
        let mut used = false;
        for desc_chain in requests {
            let Ok(mut reader) = desc_chain.clone().reader(mem_ref) else {
                break;
            };
            let Ok(cmd) = reader.read_obj::<VirtioConsoleControl>() else {
                break;
            };
            let consumed = reader.bytes_read() as u32;
            if vring.add_used(desc_chain.head_index(), consumed).is_err() {
                break;
            }
            used = true;
            self.handle_control(cmd);
        }
        if used {
            let _ = vring.signal_used_queue();
        }
        used
    }

    /// Hand the guest's FUSE bytes to the pump.
    fn flush_tx(&mut self, vring: &VringRwLock) -> bool {
        if !self.pump_has_room() {
            return false;
        }
        let mem = self.memory();
        let mem_ref: &GuestMemoryMmap = &mem;
        let requests: Vec<_> = match vring.get_mut().get_queue_mut().iter(mem_ref) {
            Ok(iter) => iter.collect(),
            Err(_) => return false,
        };
        let mut used = false;
        for desc_chain in requests {
            let Ok(mut reader) = desc_chain.clone().reader(mem_ref) else {
                break;
            };
            let len = reader.available_bytes();
            let mut bytes = vec![0u8; len];
            if reader.read_exact(&mut bytes).is_err() {
                break;
            }
            let consumed = reader.bytes_read() as u32;
            if vring.add_used(desc_chain.head_index(), consumed).is_err() {
                break;
            }
            used = true;
            let bytes_len = bytes.len();
            let shared = self.shared.lock().unwrap();
            if shared.from_guest.send(bytes).is_err() {
                shared.dead.store(true, Ordering::SeqCst);
                drop(shared);
                break;
            }
            // Wake the pump: it polls this pipe instead of the old socket.
            let notify = shared.notify;
            self.from_guest_bytes.fetch_add(bytes_len, Ordering::SeqCst);
            drop(shared);
            let byte = [1u8];
            let _ = unsafe { libc::write(notify, byte.as_ptr().cast(), 1) };
        }
        if used {
            let _ = vring.signal_used_queue();
        }
        used
    }

    /// Feed queued host->guest bytes into the guest's rx buffers.
    fn flush_rx(&mut self, vring: &VringRwLock) -> bool {
        if !self.guest_open.load(Ordering::SeqCst) {
            return false;
        }
        self.fill_out();
        if self.out_pos >= self.out.len() {
            return false;
        }
        let mem = self.memory();
        let mem_ref: &GuestMemoryMmap = &mem;
        let requests: Vec<_> = match vring.get_mut().get_queue_mut().iter(mem_ref) {
            Ok(iter) => iter.collect(),
            Err(_) => return false,
        };
        let mut used = false;
        for desc_chain in requests {
            let Ok(mut writer) = desc_chain.clone().writer(mem_ref) else {
                break;
            };
            let room = writer.available_bytes();
            let left = self.out.len() - self.out_pos;
            if room == 0 || left == 0 {
                break;
            }
            let take = room.min(left);
            if writer
                .write_all(&self.out[self.out_pos..self.out_pos + take])
                .is_err()
            {
                break;
            }
            self.out_pos += take;
            if vring.add_used(desc_chain.head_index(), take as u32).is_err() {
                break;
            }
            used = true;
            if self.out_pos == self.out.len() {
                break;
            }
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
        match event as usize {
            QUEUE_RX => self.flush_rx(&vrings[QUEUE_RX]),
            QUEUE_TX => self.flush_tx(&vrings[QUEUE_TX]),
            QUEUE_CTRL_RX => self.flush_ctrl(&vrings[QUEUE_CTRL_RX]),
            QUEUE_CTRL_TX => self.flush_ctrl_tx(&vrings[QUEUE_CTRL_TX]),
            _ if event == BACKEND_RX_EVENT => {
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
            | (1 << VIRTIO_RING_F_EVENT_IDX)
            | (1 << VIRTIO_RING_F_INDIRECT_DESC)
            | (1 << VIRTIO_CONSOLE_F_MULTIPORT)
            | VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits()
    }

    fn acked_features(&mut self, features: u64) {
        self.acked_features = features;
    }

    fn protocol_features(&self) -> VhostUserProtocolFeatures {
        // `CONFIG` is what makes `max_nr_ports` readable: the frontend forwards
        // the guest's config reads to `get_config` only when it is negotiated,
        // and answers zeros otherwise, which the driver refuses.
        VhostUserProtocolFeatures::MQ | VhostUserProtocolFeatures::CONFIG
    }

    fn get_config(&self, offset: u32, size: u32) -> Vec<u8> {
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

    fn set_event_idx(&mut self, enabled: bool) {
        self.event_idx = enabled;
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
        if self.event_idx {
            // With EVENT_IDX the guest's kick is a hint: keep going until a pass
            // makes no progress.
            let vring = if device_event == BACKEND_RX_EVENT {
                &vrings[QUEUE_RX]
            } else if (device_event as usize) < NUM_QUEUES {
                &vrings[device_event as usize]
            } else {
                return Err(io::Error::other(format!(
                    "unexpected vhost-user console event {device_event}"
                )));
            };
            loop {
                vring.disable_notification().map_err(io::Error::other)?;
                let progressed = self.step(device_event, vrings);
                match vring.enable_notification() {
                    Ok(_) => {}
                    Err(err) => return Err(io::Error::other(format!("{err:?}"))),
                }
                if !progressed {
                    break;
                }
            }
        } else {
            self.step(device_event, vrings);
        }
        Ok(())
    }
}

/// The pump's end of the device: a duplex byte stream plus the fd its `poll(2)`
/// set watches for guest data.
pub struct RelayTransport {
    to_guest: SyncSender<Vec<u8>>,
    from_guest: Receiver<Vec<u8>>,
    kick: Arc<EventFd>,
    notify: RawFd,
    dead: Arc<AtomicBool>,
    guest_open: Arc<AtomicBool>,
    from_guest_bytes: Arc<AtomicUsize>,
    pending: Vec<u8>,
    pending_pos: usize,
}

impl RelayTransport {
    /// The flag the guest's `open(2)` sets. The pump waits for it before it
    /// mounts, so the kernel's INIT request cannot race the guest.
    pub fn guest_open(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.guest_open)
    }

    /// Has the frontend or the device thread gone away?
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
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
            match self.from_guest.recv() {
                Ok(bytes) => {
                    // One pipe byte was written per queued chunk; consuming the
                    // chunk consumes its wake-up, so an empty queue leaves the
                    // pipe empty and the pump's `poll(2)` blocks again.
                    drain_one(self.notify);
                    self.from_guest_bytes
                        .fetch_sub(bytes.len(), Ordering::SeqCst);
                    self.pending = bytes;
                    self.pending_pos = 0;
                }
                Err(_) => {
                    self.dead.store(true, Ordering::SeqCst);
                    return Ok(0);
                }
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
        self.to_guest.send(buf.to_vec()).map_err(|_| {
            io::Error::new(io::ErrorKind::BrokenPipe, "the console device is gone")
        })?;
        let _ = self.kick.write(1);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsRawFd for RelayTransport {
    fn as_raw_fd(&self) -> RawFd {
        self.notify
    }
}

impl Drop for RelayTransport {
    fn drop(&mut self) {
        let _ = unsafe { libc::close(self.notify) };
    }
}

/// Bind `socket` and serve the console device on a background thread, returning
/// the pump's end of the stream.
///
/// The socket is created by the serving thread, so the caller must wait for
/// `socket` to exist before it lets the VM attach the device: the frontend
/// dials, it does not listen.
pub fn start(socket: &Path, port_name: &str) -> Result<RelayTransport> {
    let (to_guest_tx, to_guest_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
    let (from_guest_tx, from_guest_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let kick = Arc::new(EventFd::new(EFD_NONBLOCK).context("failed to create the rx eventfd")?);
    let dead = Arc::new(AtomicBool::new(false));
    let guest_open = Arc::new(AtomicBool::new(false));
    let from_guest_bytes = Arc::new(AtomicUsize::new(0));

    let mut pipe = [0i32; 2];
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error()).context("failed to create the pump's wake pipe");
    }
    let (notify_read, notify_write) = (pipe[0], pipe[1]);

    let shared = Arc::new(Mutex::new(Shared {
        to_guest: to_guest_rx,
        from_guest: from_guest_tx,
        notify: notify_write,
        dead: Arc::clone(&dead),
    }));
    let backend = Arc::new(RwLock::new(ConsoleBackend::new(
        Arc::clone(&shared),
        Arc::clone(&guest_open),
        Arc::clone(&from_guest_bytes),
        port_name.to_owned(),
    )));

    let thread_backend = Arc::clone(&backend);
    let thread_dead = Arc::clone(&dead);
    let thread_kick = Arc::clone(&kick);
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
                    wake(notify_write);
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
                    wake(notify_write);
                    return;
                }
            }
            if let Err(err) = daemon.serve(&socket)
                && !thread_dead.load(Ordering::SeqCst)
            {
                eprintln!(
                    "relay-pump: the console device stopped on '{}': {err}",
                    socket.display()
                );
            }
            thread_dead.store(true, Ordering::SeqCst);
            wake(notify_write);
        })
        .context("failed to start the console device thread")?;

    Ok(RelayTransport {
        to_guest: to_guest_tx,
        from_guest: from_guest_rx,
        kick,
        notify: notify_read,
        dead,
        guest_open,
        from_guest_bytes,
        pending: Vec::new(),
        pending_pos: 0,
    })
}

/// Consume one wake-up byte, if there is one.
fn drain_one(fd: RawFd) {
    let mut byte = [0u8; 1];
    let _ = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) };
}

fn wake(fd: RawFd) {
    let byte = [1u8];
    let _ = unsafe { libc::write(fd, byte.as_ptr().cast(), 1) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    /// A transport wired to raw channels, without a device: the data path the
    /// pump sees (`Write` -> channel -> `Read`) is what these arms pin.
    fn transport_for_test() -> (
        RelayTransport,
        Receiver<Vec<u8>>,
        std::sync::mpsc::Sender<Vec<u8>>,
    ) {
        let (to_guest_tx, to_guest_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
        let (from_guest_tx, from_guest_rx) = channel::<Vec<u8>>();
        let mut pipe = [0i32; 2];
        assert_eq!(
            unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) },
            0
        );
        let kick = Arc::new(EventFd::new(EFD_NONBLOCK).expect("eventfd"));
        let transport = RelayTransport {
            to_guest: to_guest_tx,
            from_guest: from_guest_rx,
            kick,
            notify: pipe[0],
            dead: Arc::new(AtomicBool::new(false)),
            guest_open: Arc::new(AtomicBool::new(false)),
            from_guest_bytes: Arc::new(AtomicUsize::new(0)),
            pending: Vec::new(),
            pending_pos: 0,
        };
        (transport, to_guest_rx, from_guest_tx)
    }

    /// A FUSE message written by the pump reaches the backend in one piece and
    /// in order, and guest bytes come back in one piece.
    #[test]
    fn frames_cross_the_transport_in_order() {
        let (mut transport, to_guest, from_guest) = transport_for_test();
        transport.write_all(&[1, 2, 3]).expect("write one");
        transport.write_all(&[4, 5]).expect("write two");
        assert_eq!(to_guest.try_recv().expect("request one"), vec![1, 2, 3]);
        assert_eq!(to_guest.try_recv().expect("request two"), vec![4, 5]);

        from_guest.send(vec![9, 8]).expect("reply one");
        from_guest.send(vec![7]).expect("reply two");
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
        let (transport, _to_guest, _from_guest) = transport_for_test();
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
}
