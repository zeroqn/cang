//! Prototype console-port transport for the guest PTY pump.
//!
//! Map `pty-on-console`, ticket 05: the pump moves off the vsock attach stream
//! onto a virtio-console data port. Three differences from an `AF_VSOCK` stream
//! are isolated here, each taken from the pinned kernel rather than assumed:
//!
//! - **One opener, no `accept()`.** The second `open()` fails `EBUSY`
//!   (`virtio_console.c:1078-1086`), so one fd *is* the conversation.
//! - **Detach is a zero-length read, not a closed socket.** While the host is
//!   connected, an empty port blocks - or returns `EAGAIN` under `O_NONBLOCK`
//!   (`:790-791`) - and once the device has sent `PORT_OPEN 0` the same read
//!   returns **0** (`:782-792`); `poll` additionally reports `POLLHUP`
//!   (`:1012-1013`).
//! - **A full tx ring drops the write and returns 0.** `send_buf` frees the
//!   buffer when `virtqueue_add_outbuf` fails and returns `in_count = 0`
//!   (`:640-700`), and `port_fops_write` returns that count, so a zero-length
//!   write means "not accepted, retry" - never "0 bytes of a frame".
//!
//! Framing therefore lives here: incoming bytes stay in a buffer until they form
//! a whole frame, and queued outgoing frames stay in one FIFO so a stalled write
//! resumes without splitting or reordering a frame.

use crate::buffer::ByteQueue;
use anyhow::{Context, Result, bail};
use cang_attach_protocol::Frame;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};

/// The largest frame the attach protocol accepts, mirrored from
/// `cang-attach-protocol`'s own bound so a corrupt header cannot make the pump
/// allocate an arbitrary buffer.
const MAX_FRAME_PAYLOAD: usize = 16 * 1024 * 1024;
const FRAME_HEADER_LEN: usize = 5;
const PORT_NAME_DIR: &str = "/sys/class/virtio-ports";

/// What one `read_frames` call found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortRead {
    /// At least one whole frame was decoded.
    Frames,
    /// The port had nothing to give right now.
    WouldBlock,
    /// The device reported `PORT_OPEN 0`: the host side is gone.
    HostGone,
}

/// What one `flush` call achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortFlush {
    /// The queue is empty: every queued frame reached the device.
    Drained,
    /// The device would not take more (`EAGAIN`, or a zero-length write from a
    /// full tx ring). The bytes stay queued.
    Stalled,
}

pub struct PortTransport {
    fd: RawFd,
    file: File,
    /// The path this transport was opened from, when it was opened by name.
    device: Option<std::path::PathBuf>,
    /// `O_NONBLOCK` as we found it, restored on drop: the flag lives on the open
    /// file description, so leaving it set would follow the fd into whoever
    /// inherits it.
    nonblocking_was_set: bool,
    /// Bytes read but not yet a whole frame.
    incoming: ByteQueue,
    /// Encoded frames the port has not accepted yet, in order.
    outgoing: ByteQueue,
    /// Stall episodes: one per transition into `Stalled`, so a wedged pipe is a
    /// named condition instead of a silent park.
    stalls: u64,
    stalled: bool,
}

impl PortTransport {
    /// Open the port whose virtio-console name is `name`.
    pub fn open_by_name(name: &str) -> Result<Self> {
        let path = port_path_by_name(name)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open console port '{}'", path.display()))?;
        let mut transport = Self::from_file(file)?;
        transport.device = Some(path);
        Ok(transport)
    }

    pub fn from_file(file: File) -> Result<Self> {
        let fd = file.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to read console port fd flags");
        }
        let nonblocking_was_set = flags & libc::O_NONBLOCK != 0;
        if !nonblocking_was_set
            && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(std::io::Error::last_os_error())
                .context("failed to make the console port non-blocking");
        }
        Ok(Self {
            fd,
            file,
            device: None,
            nonblocking_was_set,
            incoming: ByteQueue::default(),
            outgoing: ByteQueue::default(),
            stalls: 0,
            stalled: false,
        })
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.fd
    }

    /// The device node this transport serves, when it was opened by name.
    pub fn device_path(&self) -> Option<&std::path::Path> {
        self.device.as_deref()
    }

    /// The `poll` mask for this transport: readable, a hangup once the host is
    /// gone, and writable only while there is something to write.
    pub fn poll_events(&self) -> i16 {
        let mut events = libc::POLLIN | libc::POLLHUP | libc::POLLERR;
        if !self.outgoing.is_empty() {
            events |= libc::POLLOUT;
        }
        events
    }

    /// Read whatever the port has and decode every whole frame in it.
    pub fn read_frames(&mut self, frames: &mut Vec<Frame>) -> Result<PortRead> {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match self.file.read(&mut buf) {
                Ok(0) => return Ok(PortRead::HostGone),
                Ok(n) => self.incoming.push(&buf[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err).context("failed to read the console port"),
            }
        }
        let decoded = decode_available(&mut self.incoming)?;
        let had_frames = !decoded.is_empty();
        frames.extend(decoded);
        if had_frames {
            Ok(PortRead::Frames)
        } else {
            // No whole frame yet: a partial one stays in `incoming`.
            Ok(PortRead::WouldBlock)
        }
    }

    /// Queue one whole frame. It is written by `flush`, never piecemeal from the
    /// caller, so a stall cannot split a frame across two calls.
    pub fn queue_frame(&mut self, frame: &Frame) -> Result<()> {
        // Encode through the protocol so its own payload bound and framing are the
        // single source of truth, and encode *into* the queue: the queue already is
        // a byte buffer, so a temporary `Vec` here would be a full-payload copy per
        // frame on the output path for nothing.
        cang_attach_protocol::write_frame(&mut self.outgoing, frame)
            .context("failed to encode a console port frame")?;
        Ok(())
    }

    /// Push queued bytes at the device until it stops accepting them.
    pub fn flush_queued(&mut self) -> Result<PortFlush> {
        while !self.outgoing.is_empty() {
            match self.file.write(self.outgoing.as_slice()) {
                // A full tx ring frees the buffer and reports zero bytes
                // (`virtio_console.c:640-700`): nothing was queued.
                Ok(0) => return Ok(self.record_stall()),
                Ok(n) => {
                    // A cursor, not a drain: the device takes at most 32 KiB per
                    // write (`virtio_console.c:858`), so a drained queue would
                    // memmove the whole remainder once per 32 KiB of every frame.
                    self.outgoing.consumed(n);
                    self.stalled = false;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    return Ok(self.record_stall());
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err).context("failed to write to the console port"),
            }
        }
        self.stalled = false;
        Ok(PortFlush::Drained)
    }

    pub fn queued_bytes(&self) -> usize {
        self.outgoing.len()
    }

    /// Stall episodes so far; each wedge is one `Stalled` transition, not one
    /// per retry.
    pub fn stalls(&self) -> u64 {
        self.stalls
    }

    fn record_stall(&mut self) -> PortFlush {
        if !self.stalled {
            self.stalled = true;
            self.stalls += 1;
        }
        PortFlush::Stalled
    }
}

impl Drop for PortTransport {
    fn drop(&mut self) {
        if self.nonblocking_was_set {
            return;
        }
        let flags = unsafe { libc::fcntl(self.fd, libc::F_GETFL) };
        if flags >= 0 {
            let _ = unsafe { libc::fcntl(self.fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
        }
    }
}

impl Write for PortTransport {
    /// Queue bytes in order. The attach protocol encodes one frame as
    /// tag + length + payload, so a byte-at-a-time write here still lands a
    /// whole frame in the queue before anything is pushed at the device.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.outgoing.push(buf);
        Ok(buf.len())
    }

    /// Attempt the device write. A stall is not an error: the bytes stay
    /// queued, the caller polls `POLLOUT` and tries again.
    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_queued().map_err(std::io::Error::other)?;
        Ok(())
    }
}

/// Pull every whole frame out of `incoming`, leaving a partial one in place.
///
/// Consumed from a cursor rather than drained: a burst arrives as many frames in one
/// read, and draining each would memmove every frame behind it.
fn decode_available(incoming: &mut ByteQueue) -> Result<Vec<Frame>> {
    let mut frames = Vec::new();
    loop {
        let (total, frame) = {
            let queued = incoming.as_slice();
            if queued.len() < FRAME_HEADER_LEN {
                break;
            }
            let payload_len =
                u32::from_be_bytes([queued[1], queued[2], queued[3], queued[4]]) as usize;
            if payload_len > MAX_FRAME_PAYLOAD {
                bail!("console port frame payload exceeds the protocol maximum");
            }
            let total = FRAME_HEADER_LEN + payload_len;
            if queued.len() < total {
                break;
            }
            // The queue keeps the bytes until the decode succeeds, so a malformed
            // frame is refused rather than consumed.
            let mut bytes = &queued[..total];
            let frame = cang_attach_protocol::read_frame(&mut bytes)
                .context("failed to decode a console port frame")?
                .context("a complete console port frame decoded to nothing")?;
            (total, frame)
        };
        incoming.consumed(total);
        frames.push(frame);
    }
    Ok(frames)
}

/// Resolve `/dev/vport<device>p<port>` from the port's virtio-console name.
fn port_path_by_name(name: &str) -> Result<std::path::PathBuf> {
    let entries = std::fs::read_dir(PORT_NAME_DIR)
        .with_context(|| format!("failed to list {PORT_NAME_DIR}"))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("failed to read {PORT_NAME_DIR}"))?;
        let name_path = entry.path().join("name");
        let Ok(found) = std::fs::read_to_string(&name_path) else {
            continue;
        };
        if found.trim_end() == name {
            let device = entry.file_name();
            return Ok(std::path::Path::new("/dev").join(device));
        }
    }
    bail!("no virtio-console port named '{name}'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{FromRawFd, IntoRawFd};
    use std::os::unix::net::UnixStream;

    fn transport_pair() -> (UnixStream, PortTransport) {
        let (peer, port) = UnixStream::pair().expect("socketpair");
        // A small send buffer makes a stall deterministic instead of a question
        // about this host's autotuned socket memory.
        for stream in [&peer, &port] {
            let fd = stream.as_raw_fd();
            let size: libc::c_int = 4096;
            let _ = unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    &size as *const _ as *const libc::c_void,
                    std::mem::size_of::<libc::c_int>() as libc::c_uint,
                )
            };
        }
        // SAFETY: `port` is consumed, so its descriptor now has one owner.
        let file = unsafe { File::from_raw_fd(port.into_raw_fd()) };
        let transport = PortTransport::from_file(file).expect("transport");
        (peer, transport)
    }

    fn data_frame(bytes: usize) -> Frame {
        Frame::Data(vec![b'x'; bytes])
    }

    fn make_nonblocking(fd: RawFd) {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0);
        assert!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0);
    }

    /// Read what the peer has without blocking: a blocking peer would hang once
    /// the port stops accepting bytes.
    fn drain_available(peer: &mut UnixStream, received: &mut Vec<u8>) {
        let mut buf = [0u8; 64 * 1024];
        loop {
            match std::io::Read::read(peer, &mut buf) {
                Ok(0) => break,
                Ok(n) => received.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("peer read failed: {err}"),
            }
        }
    }

    #[test]
    fn a_frame_split_across_reads_is_decoded_whole() {
        let (mut peer, mut transport) = transport_pair();
        let mut frame = Vec::new();
        cang_attach_protocol::write_frame(&mut frame, &data_frame(64)).expect("encode");
        std::io::Write::write_all(&mut peer, &frame[..4]).expect("write head");
        let mut frames = Vec::new();
        assert_eq!(
            transport.read_frames(&mut frames).expect("read"),
            PortRead::WouldBlock
        );
        assert!(frames.is_empty());
        std::io::Write::write_all(&mut peer, &frame[4..]).expect("write rest");
        let mut frames = Vec::new();
        assert_eq!(
            transport.read_frames(&mut frames).expect("read"),
            PortRead::Frames
        );
        assert_eq!(frames.len(), 1);
        assert!(matches!(&frames[0], Frame::Data(bytes) if bytes.len() == 64));
    }

    #[test]
    fn several_frames_in_one_read_are_all_returned_in_order() {
        let (mut peer, mut transport) = transport_pair();
        let mut encoded = Vec::new();
        cang_attach_protocol::write_frame(&mut encoded, &data_frame(8)).expect("encode 1");
        cang_attach_protocol::write_frame(
            &mut encoded,
            &Frame::Resize {
                rows: 40,
                cols: 120,
            },
        )
        .expect("encode 2");
        std::io::Write::write_all(&mut peer, &encoded).expect("write");
        let mut frames = Vec::new();
        assert_eq!(
            transport.read_frames(&mut frames).expect("read"),
            PortRead::Frames
        );
        assert_eq!(frames.len(), 2);
        assert!(matches!(
            &frames[1],
            Frame::Resize {
                rows: 40,
                cols: 120
            }
        ));
    }

    #[test]
    fn a_closed_host_shows_up_as_a_zero_length_read() {
        let (peer, mut transport) = transport_pair();
        drop(peer);
        let mut frames = Vec::new();
        assert_eq!(
            transport.read_frames(&mut frames).expect("read"),
            PortRead::HostGone
        );
        assert!(frames.is_empty());
    }

    #[test]
    fn a_stalled_flush_counts_one_episode_and_resumes_without_losing_a_frame() {
        let (peer, mut transport) = transport_pair();
        make_nonblocking(peer.as_raw_fd());
        let mut peer = peer;
        let payload = 1024 * 1024;
        transport.queue_frame(&data_frame(payload)).expect("queue");
        assert_eq!(transport.flush_queued().expect("flush"), PortFlush::Stalled);
        assert_eq!(transport.stalls(), 1);
        assert_eq!(
            transport.flush_queued().expect("flush again"),
            PortFlush::Stalled,
            "the second attempt is the same episode"
        );
        assert_eq!(transport.stalls(), 1, "no new episode without progress");
        assert!(transport.queued_bytes() > 0);

        // The peer drains, which is what the fork's tx thread does.
        let mut received = Vec::new();
        let mut rounds = 0;
        while transport.queued_bytes() > 0 && rounds < 200 {
            drain_available(&mut peer, &mut received);
            let flush = transport.flush_queued().expect("flush");
            if flush == PortFlush::Drained {
                break;
            }
            rounds += 1;
        }
        assert_eq!(
            transport.queued_bytes(),
            0,
            "queue drained in {rounds} rounds"
        );
        assert_eq!(
            transport.flush_queued().expect("final flush"),
            PortFlush::Drained
        );
        drain_available(&mut peer, &mut received);
        assert_eq!(received.len(), FRAME_HEADER_LEN + payload);
        let mut bytes = &received[..];
        let frame = cang_attach_protocol::read_frame(&mut bytes)
            .expect("decode")
            .expect("one frame");
        assert!(matches!(frame, Frame::Data(bytes) if bytes.len() == payload));
    }

    /// The queue's invariant across the partial write a real device imposes: what the
    /// peer received plus what the queue still holds is the whole encoding, and the
    /// bytes that arrive are the encoding in order - never a duplicate, never a gap.
    ///
    /// This is the test that found the append defect: the device takes at most 32 KiB
    /// per write (`virtio_console.c:858`), so a 96 KiB frame is still partly pending
    /// when the next frame is queued - and a queue that reused the consumed prefix for
    /// that append delivered the earlier bytes again in place of the new ones.
    #[test]
    fn a_partial_write_hands_over_the_rest_of_the_frame_in_order() {
        let (peer, mut transport) = transport_pair();
        make_nonblocking(peer.as_raw_fd());
        let mut peer = peer;
        let payload = 96 * 1024;
        let mut first = Vec::new();
        cang_attach_protocol::write_frame(&mut first, &data_frame(payload)).expect("encode 1");
        transport
            .queue_frame(&data_frame(payload))
            .expect("queue 1");
        assert_eq!(transport.flush_queued().expect("flush"), PortFlush::Stalled);

        let mut received = Vec::new();
        drain_available(&mut peer, &mut received);
        assert!(!received.is_empty(), "the device accepted a prefix");
        assert!(
            received.len() < first.len(),
            "the frame is bigger than one device write, or this proves nothing"
        );

        // A second frame queued while the first is still partly unconsumed: this is
        // the branch that reuses the consumed prefix.
        let mut second = Vec::new();
        cang_attach_protocol::write_frame(&mut second, &Frame::Data(b"tail".to_vec()))
            .expect("encode 2");
        transport
            .queue_frame(&Frame::Data(b"tail".to_vec()))
            .expect("queue 2");
        assert_eq!(
            received.len() + transport.queued_bytes(),
            first.len() + second.len(),
            "received plus queued is the whole encoding"
        );

        let mut rounds = 0;
        while transport.queued_bytes() > 0 && rounds < 200 {
            drain_available(&mut peer, &mut received);
            if transport.flush_queued().expect("flush") == PortFlush::Drained {
                break;
            }
            rounds += 1;
        }
        drain_available(&mut peer, &mut received);
        let mut expected = first;
        expected.extend_from_slice(&second);
        assert_eq!(received.len(), expected.len(), "every byte crossed");
        assert!(received == expected, "and in the order it was queued");
    }

    #[test]
    fn poll_asks_for_writability_only_while_bytes_are_queued() {
        let (_peer, mut transport) = transport_pair();
        assert_eq!(transport.poll_events() & libc::POLLOUT, 0);
        transport.queue_frame(&data_frame(16)).expect("queue");
        assert_ne!(transport.poll_events() & libc::POLLOUT, 0);
        assert_ne!(transport.poll_events() & libc::POLLIN, 0);
        assert_ne!(transport.poll_events() & libc::POLLHUP, 0);
    }

    #[test]
    fn drop_restores_the_blocking_flag_it_found() {
        let (peer, port) = UnixStream::pair().expect("socketpair");
        // SAFETY: `port` is consumed, so its descriptor now has one owner.
        let file = unsafe { File::from_raw_fd(port.into_raw_fd()) };
        let fd = file.as_raw_fd();
        let probe = unsafe { libc::dup(fd) };
        assert!(probe >= 0);
        assert_eq!(
            unsafe { libc::fcntl(probe, libc::F_GETFL) } & libc::O_NONBLOCK,
            0
        );
        {
            let transport = PortTransport::from_file(file).expect("transport");
            assert_ne!(
                unsafe { libc::fcntl(probe, libc::F_GETFL) } & libc::O_NONBLOCK,
                0,
                "the transport makes the port non-blocking"
            );
            drop(transport);
        }
        assert_eq!(
            unsafe { libc::fcntl(probe, libc::F_GETFL) } & libc::O_NONBLOCK,
            0,
            "drop restores what it found"
        );
        unsafe { libc::close(probe) };
        drop(peer);
    }

    #[test]
    fn an_oversized_header_is_refused_instead_of_allocated() {
        let (mut peer, mut transport) = transport_pair();
        // Any tag byte will do: the length bound is checked before decoding.
        let mut header = vec![0u8];
        header.extend_from_slice(&(MAX_FRAME_PAYLOAD as u32 + 1).to_be_bytes());
        std::io::Write::write_all(&mut peer, &header).expect("write");
        let mut frames = Vec::new();
        let err = transport.read_frames(&mut frames).expect_err("must refuse");
        assert!(format!("{err:#}").contains("exceeds the protocol maximum"));
    }
}
