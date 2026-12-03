//! The relay and the guest's port transport, driven against each other.
//!
//! This is the test that could not exist while the two halves lived in different
//! crates: every invariant below is *shared* - the preamble byte, the greeting the
//! pump parks, the buffer bounds, and what a `Detach` means - so a change to one
//! side that breaks the other has to fail here.
//!
//! Wiring: a socketpair is the whole transport. The relay holds one end (as both
//! its input and its output fd, the way the worker hands the console device's fds
//! over), the port transport holds the other, so bytes written by one are read by
//! the other and never echo back.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use cang_attach_protocol::{Frame, RELAY_PREAMBLE_ATTACH, RELAY_PREAMBLE_FORCE};
use cang_console_pty::{port::PortTransport, relay};

struct Harness {
    _temp: tempfile::TempDir,
    socket: PathBuf,
    port: PortTransport,
}

fn harness() -> Harness {
    let temp = tempfile::tempdir().expect("tempdir");
    let socket = temp.path().join("pty-port.sock");

    // Production shape: the console device hands the relay two *one-directional*
    // fds (host_writes for client->port, host_reads for port->client), while the
    // guest's pump holds the single bidirectional port. Two socketpairs plus a
    // bridge reproduce exactly that, so the relay never has two entries for one
    // description in its poll set.
    let (relay_in, port_read) = UnixStream::pair().expect("in pair"); // relay -> port
    let (port_write, relay_out) = UnixStream::pair().expect("out pair"); // port -> relay
    let (port_end, bridge_end) = UnixStream::pair().expect("port pair");

    relay::spawn(
        std::fs::File::from(OwnedFd::from(relay_in)),
        std::fs::File::from(OwnedFd::from(relay_out)),
        &socket,
    )
    .expect("relay");

    std::thread::Builder::new()
        .name("test-console-device".to_owned())
        .spawn(move || bridge(port_read, port_write, bridge_end))
        .expect("bridge thread");

    port_end
        .set_nonblocking(true)
        .expect("the port end is polled, never blocked on");
    let port_file = std::fs::File::from(OwnedFd::from(port_end));
    let port = PortTransport::from_file(port_file).expect("port transport");
    Harness {
        _temp: temp,
        socket,
        port,
    }
}

/// Stand in for the console device: one bidirectional port on the guest side, two
/// one-directional channels on the relay side.
fn bridge(port_read: UnixStream, port_write: UnixStream, bridge_end: UnixStream) {
    let mut bridge_read = bridge_end;
    let mut bridge_write = bridge_read.try_clone().expect("clone bridge");
    let mut to_port = port_read;
    let mut from_port = port_write;
    let mut buf = [0u8; 8192];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: to_port.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: bridge_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 100) };
        if rc < 0 {
            return;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            match std::io::Read::read(&mut to_port, &mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if std::io::Write::write_all(&mut bridge_write, &buf[..n]).is_err() {
                        return;
                    }
                }
            }
        }
        if fds[1].revents & libc::POLLIN != 0 {
            match std::io::Read::read(&mut bridge_read, &mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if std::io::Write::write_all(&mut from_port, &buf[..n]).is_err() {
                        return;
                    }
                }
            }
        }
    }
}

fn connect(socket: &PathBuf, preamble: u8) -> UnixStream {
    connect_with(socket, preamble, &[])
}

fn connect_with(socket: &PathBuf, preamble: u8, bundled: &[u8]) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match UnixStream::connect(socket) {
            Ok(mut stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("timeout");
                // Preamble and the first frames may leave in one write; the relay
                // must strip the byte and forward the rest.
                let mut first = vec![preamble];
                first.extend_from_slice(bundled);
                stream.write_all(&first).expect("preamble");
                return stream;
            }
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(err) => panic!("relay socket never became connectable: {err}"),
        }
    }
}

/// Frames read but not yet consumed: several frames arrive in one read, so a
/// helper that dropped the ones it was not waiting for would lose them.
struct Frames(Vec<Frame>, std::collections::VecDeque<Frame>);

impl Frames {
    fn new() -> Self {
        Self(Vec::new(), std::collections::VecDeque::new())
    }

    /// Read until `done` accepts everything seen so far, keeping arrival order.
    fn read_until_seen(&mut self, port: &mut PortTransport, done: impl Fn(&[Frame]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if done(&self.0) {
                return;
            }
            if Instant::now() >= deadline {
                panic!("never saw the expected frames; saw {:?}", self.0);
            }
            let mut batch = Vec::new();
            port.read_frames(&mut batch).expect("read frames");
            for frame in batch {
                self.0.push(frame.clone());
                self.1.push_back(frame);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn next_matching(
        &mut self,
        port: &mut PortTransport,
        wanted: impl Fn(&Frame) -> bool,
    ) -> Frame {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pos) = self.1.iter().position(&wanted) {
                return self.1.remove(pos).expect("frame");
            }
            if Instant::now() >= deadline {
                panic!("never saw the expected frame; saw {:?}", self.0);
            }
            let mut batch = Vec::new();
            port.read_frames(&mut batch).expect("read frames");
            for frame in batch {
                self.0.push(frame.clone());
                self.1.push_back(frame);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn the_preamble_is_stripped_and_the_frames_arrive_intact() {
    let mut attach = Vec::new();
    cang_attach_protocol::write_frame(&mut attach, &Frame::Attach).expect("attach frame");
    cang_attach_protocol::write_frame(&mut attach, &Frame::Data(b"payload".to_vec()))
        .expect("data frame");
    // One write: the preamble and the client's first frames travel together, so the
    // port must still never see the preamble byte.
    let mut h = harness();
    let mut frames = Frames::new();
    let _client = connect_with(&h.socket, RELAY_PREAMBLE_ATTACH, &attach);

    assert!(matches!(
        frames.next_matching(&mut h.port, |f| matches!(f, Frame::Attach)),
        Frame::Attach
    ));
    match frames.next_matching(&mut h.port, |f| matches!(f, Frame::Data(_))) {
        Frame::Data(data) => assert_eq!(
            data, b"payload",
            "the port sees the payload only: no preamble byte survives"
        ),
        other => panic!("expected data, got {other:?}"),
    }
}

#[test]
fn a_greeting_parked_by_the_pump_reaches_the_client() {
    let mut h = harness();
    let mut client = connect(&h.socket, RELAY_PREAMBLE_ATTACH);
    // The idle pump parks its greeting before any client attaches; the relay must
    // not swallow it (that is what left a second attach waiting forever).
    h.port
        .queue_frame(&Frame::Hello {
            version: cang_attach_protocol::PROTOCOL_VERSION,
        })
        .expect("queue greeting");
    h.port.flush_queued().expect("flush");

    let hello = cang_attach_protocol::read_frame(&mut client)
        .expect("read greeting")
        .expect("a frame");
    assert!(
        matches!(hello, Frame::Hello { .. }),
        "the parked greeting survives the relay, got {hello:?}"
    );
}

#[test]
fn a_forced_client_is_announced_to_the_pump_as_a_detach() {
    let mut h = harness();
    let mut frames = Frames::new();
    let mut first = connect(&h.socket, RELAY_PREAMBLE_ATTACH);
    let mut first_frames = Vec::new();
    cang_attach_protocol::write_frame(&mut first_frames, &Frame::Data(b"aa".to_vec()))
        .expect("data frame");
    first.write_all(&first_frames).expect("first");
    match frames.next_matching(&mut h.port, |f| matches!(f, Frame::Data(_))) {
        Frame::Data(data) => assert_eq!(data, b"aa"),
        other => panic!("expected data, got {other:?}"),
    }

    // The forced-out client is dropped, not closed: the pump only learns the
    // session ended because the relay tells it - and it must be told *before* the
    // new client's first input, or the pump would apply input to a session it is
    // about to end.
    let mut second = connect(&h.socket, RELAY_PREAMBLE_FORCE);
    let mut second_frames = Vec::new();
    cang_attach_protocol::write_frame(&mut second_frames, &Frame::Data(b"takeover".to_vec()))
        .expect("data frame");
    second.write_all(&second_frames).expect("second");

    frames.read_until_seen(&mut h.port, |seen| {
        seen.iter().any(|f| matches!(f, Frame::Detach))
            && seen
                .iter()
                .any(|f| matches!(f, Frame::Data(d) if d == b"takeover"))
    });
    let detach = frames
        .0
        .iter()
        .position(|f| matches!(f, Frame::Detach))
        .expect("a detach");
    let takeover = frames
        .0
        .iter()
        .position(|f| matches!(f, Frame::Data(d) if d == b"takeover"))
        .expect("the takeover input");
    assert!(
        detach < takeover,
        "the detach precedes the new client's input; saw {:?}",
        frames.0
    );
}

#[test]
fn guest_output_reaches_the_client_that_holds_the_port() {
    let mut h = harness();
    let mut frames = Frames::new();
    let mut client = connect(&h.socket, RELAY_PREAMBLE_ATTACH);
    let mut encoded = Vec::new();
    cang_attach_protocol::write_frame(&mut encoded, &Frame::Exit { code: 0 }).expect("exit");
    client.write_all(&encoded).expect("client write");
    assert!(matches!(
        frames.next_matching(&mut h.port, |f| matches!(f, Frame::Exit { .. })),
        Frame::Exit { code: 0 }
    ));

    // And the other way: the pump's output on the port lands on the client.
    let mut output = Vec::new();
    cang_attach_protocol::write_frame(&mut output, &Frame::Data(b"from-guest".to_vec()))
        .expect("data");
    let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(h.port.as_raw_fd()) });
    file.write_all(&output).expect("port write");
    std::mem::forget(file); // the transport still owns the descriptor

    let mut buf = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let mut chunk = [0u8; 256];
        let n = client.read(&mut chunk).expect("client read");
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() >= output.len() {
            break;
        }
    }
    assert!(
        buf.windows(10).any(|w| w == b"from-guest"),
        "the guest's output reached the client"
    );
}
