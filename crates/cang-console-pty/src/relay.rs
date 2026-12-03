//! A listener the CLI can reach for the console-port PTY transport.
//!
//! Ticket 06 of the map `pty-on-console`. The VM worker owns the console port's
//! fds (libkrun's console device holds them), so the CLI cannot be the port's
//! host side: it has no handle on it. This module gives the worker a listener at
//! `<task>/pty-port.sock` and a byte-transparent pump `client <-> port`, so the
//! CLI's attach code speaks to the socket exactly as it speaks to the vsock
//! attach socket, and the relay adds no protocol of its own.
//!
//! Backpressure is preserved rather than hidden: each direction has one bounded
//! buffer, and when a buffer is full the relay stops reading from that source
//! until the far side drains - which is what makes the port's own stall the
//! guest's backpressure instead of the relay growing without bound.

use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

/// File name of the socket the worker publishes for the port arm.
pub use cang_attach_protocol::PTY_PORT_SOCKET_NAME as PROTO_PTY_PORT_SOCKET;
/// The most either direction may hold before the relay stops reading.
const RELAY_BUFFER_LIMIT: usize = 1024 * 1024;
const RELAY_POLL_MS: i32 = 50;
const RELAY_READ_CHUNK: usize = 16 * 1024;

/// The one-byte preamble and its meaning live in the protocol crate, next to the
/// frames, because the CLI that writes it and the relay that strips it must agree
/// on it. Re-exported here so the relay's own tests read naturally.
pub use cang_attach_protocol::{RELAY_PREAMBLE_ATTACH, RELAY_PREAMBLE_FORCE};

/// Whether `path` is the worker's relay socket rather than the vsock attach
/// socket: only the relay reads a preamble, so only the relay gets one.
pub fn is_relay_socket(path: &Path) -> bool {
    path.file_name()
        .is_some_and(cang_attach_protocol::is_relay_socket_name)
}

/// Whether an attached client has gone away without the relay having noticed yet.
///
/// A newcomer must not be refused merely because the previous client's hangup is
/// still sitting in the poll set: "busy" means someone is *there*.
fn client_is_gone(stream: &UnixStream) -> bool {
    let mut pfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    if rc <= 0 {
        return false;
    }
    if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        return true;
    }
    if pfd.revents & libc::POLLIN != 0 {
        let mut byte = [0u8; 1];
        // SAFETY: a one-byte peek into our own buffer on a live descriptor.
        let n = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                byte.as_mut_ptr() as *mut libc::c_void,
                1,
                libc::MSG_PEEK,
            )
        };
        return n == 0;
    }
    false
}

/// What a freshly accepted client announced.
enum Preamble {
    /// It wants the port, and is refused if someone else holds it.
    Attach,
    /// It takes the port from whoever holds it.
    Force,
    /// It left (or wrote nothing usable) before saying.
    None,
}

/// Read the one-byte preamble the CLI writes, keeping any bytes that arrived with
/// it: the CLI may write the preamble and its first frame in one go.
fn read_client_preamble(stream: &mut UnixStream) -> (Preamble, Vec<u8>) {
    let mut byte = [0u8; 1];
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return (Preamble::None, Vec::new()),
            Ok(_) => break,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return (Preamble::None, Vec::new());
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => return (Preamble::None, Vec::new()),
        }
    }
    // Everything else this client already sent belongs to the stream, but it is
    // *returned* rather than appended: a takeover must queue its `Detach` before
    // the new client's first frames, or the pump would apply input to a session
    // it is about to end (a client that bundles its preamble with data would
    // otherwise arrive first - found by the joint test).
    let mut rest = vec![0u8; 4096];
    let trailing = match stream.read(&mut rest) {
        Ok(n) if n > 0 => rest[..n].to_vec(),
        _ => Vec::new(),
    };
    let preamble = match byte[0] {
        RELAY_PREAMBLE_FORCE => Preamble::Force,
        _ => Preamble::Attach,
    };
    (preamble, trailing)
}

pub fn socket_path(task_dir: &Path) -> PathBuf {
    task_dir.join(PROTO_PTY_PORT_SOCKET)
}

/// Start the relay for a console port whose host end is `input` (the guest reads
/// it) and `output` (the guest writes it).
///
/// Returns once the listener is bound and the pump thread is running; a failure
/// to bind is reported, because a launch whose socket is missing would leave the
/// CLI attaching to nothing.
pub fn spawn(input: File, output: File, socket_path: &Path) -> Result<()> {
    let listener = bind(socket_path)?;
    set_nonblocking(listener.as_raw_fd())
        .context("failed to make the relay listener non-blocking")?;
    set_nonblocking(input.as_raw_fd()).context("failed to make the port input non-blocking")?;
    set_nonblocking(output.as_raw_fd()).context("failed to make the port output non-blocking")?;
    let spawned_path = socket_path.to_path_buf();
    std::thread::Builder::new()
        .name("cang-pty-port-relay".to_owned())
        .spawn(move || {
            if let Err(err) = relay_forever(listener, input, output) {
                eprintln!(
                    "cang VM worker: console-port relay for '{}' stopped: {err:#}",
                    spawned_path.display()
                );
            }
        })
        .context("failed to start the console-port relay thread")?;
    Ok(())
}

/// Linux's `sun_path` limit, in bytes. The session's socket lives in the task
/// directory, whose path the caller chooses, so this has to be checked here: the
/// error `bind` gives otherwise names neither the limit nor the path's length.
const SOCKET_PATH_LIMIT: usize = 107;

fn bind(socket_path: &Path) -> Result<UnixListener> {
    let bytes = socket_path.as_os_str().as_bytes().len();
    if bytes > SOCKET_PATH_LIMIT {
        bail!(
            "console-port relay socket '{}' is {bytes} bytes, exceeding the Linux Unix socket \
             pathname limit of {SOCKET_PATH_LIMIT} bytes",
            socket_path.display()
        );
    }
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create '{}'", parent.display()))?;
    }
    // A stale socket from a killed launch would make bind fail, and the launch
    // that finds it cannot tell it from a live one.
    match std::fs::remove_file(socket_path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to clear '{}'", socket_path.display()));
        }
    }
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("failed to bind '{}'", socket_path.display()))?;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to tighten '{}'", socket_path.display()))?;
    Ok(listener)
}

/// Encode a `Detach` into the port's inbound side.
///
/// The relay owns client identity, so it also owns telling the pump that a
/// session ended: a client that vanishes (killed, its host asleep) sends nothing,
/// and without this the pump keeps serving a client that is gone while every
/// later attach waits for a greeting. A client that *did* detach is followed by
/// this second one, which the pump treats as a stray detach from its idle
/// handshake and ignores - it keeps exactly one greeting parked.
fn queue_pump_detach(to_port: &mut Vec<u8>) {
    let mut detach = Vec::new();
    match cang_attach_protocol::write_frame(&mut detach, &cang_attach_protocol::Frame::Detach) {
        Ok(()) => to_port.extend_from_slice(&detach),
        Err(err) => {
            tracing::debug!("cang-pty-port-relay: could not encode the detach: {err}");
        }
    }
}

fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Accept one client at a time and relay in both directions until the worker
/// goes away.
fn relay_forever(listener: UnixListener, mut input: File, mut output: File) -> Result<()> {
    let mut client: Option<UnixStream> = None;
    let mut to_port: Vec<u8> = Vec::new();
    let mut to_client: Vec<u8> = Vec::new();
    let mut scratch = vec![0u8; RELAY_READ_CHUNK];
    loop {
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(4);
        let listener_index = fds.len();
        fds.push(libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let client_fd = client.as_ref().map(AsRawFd::as_raw_fd);
        let client_index = client_fd.map(|fd| {
            fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN
                    | if to_client.is_empty() {
                        0
                    } else {
                        libc::POLLOUT
                    },
                revents: 0,
            });
            fds.len() - 1
        });
        let output_index = {
            // Read from the guest's output only while the client can take it.
            fds.push(libc::pollfd {
                fd: output.as_raw_fd(),
                events: if to_client.len() < RELAY_BUFFER_LIMIT {
                    libc::POLLIN
                } else {
                    0
                },
                revents: 0,
            });
            fds.len() - 1
        };
        let input_index = {
            fds.push(libc::pollfd {
                fd: input.as_raw_fd(),
                events: if to_port.is_empty() { 0 } else { libc::POLLOUT },
                revents: 0,
            });
            fds.len() - 1
        };
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, RELAY_POLL_MS) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("console-port relay poll failed");
        }

        if fds[listener_index].revents & libc::POLLIN != 0 {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if let Err(err) = set_nonblocking(stream.as_raw_fd()) {
                        eprintln!(
                            "cang VM worker: console-port relay could not size its client: {err}"
                        );
                    } else {
                        let (preamble, trailing) = read_client_preamble(&mut stream);
                        match preamble {
                            Preamble::Attach
                                if client
                                    .as_ref()
                                    .is_some_and(|attached| !client_is_gone(attached)) =>
                            {
                                // Busy: the attached client keeps the port, and the
                                // newcomer is dropped rather than left waiting for a
                                // greeting that will never come.
                                tracing::debug!(
                                    "cang-pty-port-relay: refusing a second client (busy)"
                                );
                            }
                            Preamble::Attach => {
                                if client.is_some() {
                                    // Replacing a client that is gone but whose hangup
                                    // this round has not seen yet: the pump must hear
                                    // the session ended, exactly as on a hangup.
                                    queue_pump_detach(&mut to_port);
                                }
                                // In every case the detach (if any) goes first, then
                                // whatever this client bundled with its preamble.
                                to_port.extend_from_slice(&trailing);
                                // Whatever the port already produced stays queued for
                                // this client. That is load-bearing: an idle pump parks
                                // its `Hello` in the port precisely so the next client
                                // is greeted without having to wake it, and clearing
                                // here discarded that greeting - a second `cang attach`
                                // then waited for a frame nothing would send.
                                client = Some(stream);
                                tracing::debug!("cang-pty-port-relay: client attached");
                            }
                            Preamble::Force => {
                                // The client being replaced leaves no detach behind
                                // (it is dropped, not closed), and the pump is
                                // mid-session: it would keep serving the client that
                                // is gone and never greet the new one. Telling the
                                // pump the session ended is what returns it to idle,
                                // where it parks a fresh greeting for this client.
                                // Queued output belonged to the client that left.
                                to_client.clear();
                                queue_pump_detach(&mut to_port);
                                // The detach goes first, then whatever this client
                                // bundled with its preamble.
                                to_port.extend_from_slice(&trailing);
                                client = Some(stream);
                                tracing::debug!(
                                    "cang-pty-port-relay: client took the port (force)"
                                );
                            }
                            Preamble::None => {
                                tracing::debug!(
                                    "cang-pty-port-relay: client left before announcing itself"
                                );
                            }
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(err).context("console-port relay accept failed"),
            }
        }

        // The poll set describes the client that was attached when it was built; an
        // accept in this round may have replaced it, and applying the old fd's
        // revents to the new client would drop it.
        if let Some(index) = client_index
            && client.as_ref().map(AsRawFd::as_raw_fd) == client_fd
            && let Some(stream) = client.as_mut()
        {
            let revents = fds[index].revents;
            if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                tracing::debug!("cang-pty-port-relay: client left");
                to_client.clear();
                to_port.clear();
                // The client may have left without a detach; the pump must hear
                // the session ended either way.
                queue_pump_detach(&mut to_port);
                client = None;
                continue;
            }
            if revents & libc::POLLIN != 0 && to_port.len() < RELAY_BUFFER_LIMIT {
                match stream.read(&mut scratch) {
                    Ok(0) => {
                        tracing::debug!("cang-pty-port-relay: client closed");
                        to_client.clear();
                        to_port.clear();
                        queue_pump_detach(&mut to_port);
                        client = None;
                        continue;
                    }
                    Ok(n) => to_port.extend_from_slice(&scratch[..n]),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => {
                        to_client.clear();
                        to_port.clear();
                        client = None;
                        continue;
                    }
                }
            }
            if revents & libc::POLLOUT != 0 && !to_client.is_empty() {
                match stream.write(&to_client) {
                    Ok(n) => {
                        to_client.drain(..n);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => {
                        to_client.clear();
                        to_port.clear();
                        client = None;
                        continue;
                    }
                }
            }
        }

        if fds[input_index].revents & libc::POLLOUT != 0 && !to_port.is_empty() {
            match input.write(&to_port) {
                Ok(n) => {
                    to_port.drain(..n);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => {
                    return Err(err).context("console-port relay could not write to the port");
                }
            }
        }

        if fds[output_index].revents & libc::POLLIN != 0 && to_client.len() < RELAY_BUFFER_LIMIT {
            match output.read(&mut scratch) {
                Ok(0) => {
                    // The port closed: nothing more will arrive from the guest.
                    tracing::debug!("cang-pty-port-relay: port closed");
                    if !to_client.is_empty()
                        && let Some(stream) = client.as_mut()
                    {
                        let _ = stream.write(&to_client);
                    }
                    return Ok(());
                }
                Ok(n) => to_client.extend_from_slice(&scratch[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => {
                    return Err(err).context("console-port relay could not read the port");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{FromRawFd, IntoRawFd};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    struct Harness {
        _temp: tempfile::TempDir,
        socket: PathBuf,
        guest_reads: UnixStream,
        guest_writes: UnixStream,
    }

    fn as_file(stream: UnixStream) -> File {
        // SAFETY: the stream is consumed, so the descriptor has one owner.
        unsafe { File::from_raw_fd(stream.into_raw_fd()) }
    }

    fn harness() -> Harness {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket = socket_path(temp.path());
        // Two independent channels: one the guest reads (the relay writes) and
        // one the guest writes (the relay reads), exactly like the port's two
        // directions.
        let (port_in, guest_reads) = UnixStream::pair().expect("input pair");
        let (guest_writes, port_out) = UnixStream::pair().expect("output pair");
        for stream in [&guest_reads, &guest_writes] {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
        }
        spawn(as_file(port_in), as_file(port_out), &socket).expect("relay starts");
        Harness {
            _temp: temp,
            socket,
            guest_reads,
            guest_writes,
        }
    }

    /// Read exactly `len` bytes, or fail: the relay may split a write.
    fn read_exact_from(stream: &mut UnixStream, len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut buf = [0u8; 256];
        while out.len() < len {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "relay never delivered {len} bytes"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("read failed: {err}"),
            }
        }
        out
    }

    #[test]
    fn a_client_reaches_the_port_and_the_port_reaches_the_client() {
        let mut h = harness();
        let mut client = connect_with_preamble(&h.socket, RELAY_PREAMBLE_ATTACH);
        std::io::Write::write_all(&mut client, b"to-guest").expect("client write");
        assert_eq!(read_exact_from(&mut h.guest_reads, 8), b"to-guest");

        std::io::Write::write_all(&mut h.guest_writes, b"to-client").expect("guest write");
        assert_eq!(read_exact_from(&mut client, 9), b"to-client");
    }

    #[test]
    fn what_the_port_produced_before_a_client_attached_is_not_dropped() {
        // The pump greets with `Hello` before any client can attach; a relay that
        // discarded that greeting would leave the client waiting forever.
        let mut h = harness();
        std::io::Write::write_all(&mut h.guest_writes, b"greeting").expect("guest write");
        std::thread::sleep(Duration::from_millis(50));
        let mut client = connect_with_preamble(&h.socket, RELAY_PREAMBLE_ATTACH);
        assert_eq!(read_exact_from(&mut client, 8), b"greeting");
    }

    #[test]
    fn a_second_client_is_served_after_the_first_leaves() {
        let mut h = harness();
        {
            let mut first = connect_with_preamble(&h.socket, RELAY_PREAMBLE_ATTACH);
            std::io::Write::write_all(&mut first, b"first").expect("first write");
            assert_eq!(read_exact_from(&mut h.guest_reads, 5), b"first");
        }
        let mut second = connect_with_preamble(&h.socket, RELAY_PREAMBLE_ATTACH);
        // The client that left announced nothing, so the relay tells the pump
        // its session ended before this client's bytes.
        assert_eq!(
            cang_attach_protocol::read_frame(&mut h.guest_reads).expect("detach frame"),
            Some(cang_attach_protocol::Frame::Detach)
        );
        std::io::Write::write_all(&mut second, b"second").expect("second write");
        assert_eq!(read_exact_from(&mut h.guest_reads, 6), b"second");
        std::io::Write::write_all(&mut h.guest_writes, b"hello-2").expect("guest write");
        assert_eq!(read_exact_from(&mut second, 7), b"hello-2");
    }

    #[test]
    fn a_socket_path_past_the_platform_limit_is_refused_by_name() {
        // The session socket lives in the caller-chosen task directory, and the
        // vsock attach socket it replaced carried this check at allocation. Without
        // it, `bind` fails with a message that names neither the limit nor the
        // path's length - and this socket is the session's only terminal transport.
        let (_temp, _socket, _guest_reads, _guest_writes) = relay_harness();
        let (input, _keep_input) = UnixStream::pair().expect("pair");
        let (output, _keep_output) = UnixStream::pair().expect("pair");
        let deep = PathBuf::from("/tmp")
            .join("d".repeat(120))
            .join(PROTO_PTY_PORT_SOCKET);
        let err = spawn(as_file(input), as_file(output), &deep)
            .expect_err("a path past the limit must be refused");
        let message = format!("{err:#}");
        assert!(
            message.contains("exceeding the Linux Unix socket pathname limit"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains(&format!("{SOCKET_PATH_LIMIT} bytes")),
            "the error names the limit: {message}"
        );
    }

    #[test]
    fn the_socket_is_owner_only() {
        let h = harness();
        let mode = std::fs::metadata(&h.socket)
            .expect("socket stat")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "the relay socket must not be reachable by other users"
        );
    }

    #[test]
    fn a_stale_socket_from_a_killed_launch_does_not_block_binding() {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket = socket_path(temp.path());
        std::fs::create_dir_all(temp.path()).expect("dir");
        let stale = UnixListener::bind(&socket).expect("stale socket");
        drop(stale);
        let (port_in, _guest_reads) = UnixStream::pair().expect("pair in");
        let (_guest_writes, port_out) = UnixStream::pair().expect("pair out");
        spawn(as_file(port_in), as_file(port_out), &socket).expect("bind over stale socket");
    }

    fn relay_harness() -> (tempfile::TempDir, PathBuf, UnixStream, UnixStream) {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket = socket_path(temp.path());
        let (port_in, guest_reads) = UnixStream::pair().expect("pair in");
        let (guest_writes, port_out) = UnixStream::pair().expect("pair out");
        guest_reads
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        spawn(as_file(port_in), as_file(port_out), &socket).expect("relay");
        (temp, socket, guest_reads, guest_writes)
    }

    fn connect_with_preamble(path: &Path, byte: u8) -> UnixStream {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match UnixStream::connect(path) {
                Ok(mut stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .expect("timeout");
                    std::io::Write::write_all(&mut stream, &[byte]).expect("preamble");
                    return stream;
                }
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("relay socket never became connectable: {err}"),
            }
        }
    }

    #[test]
    fn a_second_client_is_refused_while_one_is_attached() {
        let (_temp, socket, mut guest_reads, _guest_writes) = relay_harness();
        let mut first = connect_with_preamble(&socket, RELAY_PREAMBLE_ATTACH);
        std::io::Write::write_all(&mut first, b"first").expect("first write");
        assert_eq!(read_exact_from(&mut guest_reads, 5), b"first");

        // Busy: the newcomer is dropped, and the attached client keeps working.
        let mut second = connect_with_preamble(&socket, RELAY_PREAMBLE_ATTACH);
        let mut buf = [0u8; 16];
        match std::io::Read::read(&mut second, &mut buf) {
            Ok(0) => {}
            other => panic!("a busy relay must close the newcomer, got {other:?}"),
        }
        std::io::Write::write_all(&mut first, b"still").expect("first write");
        assert_eq!(read_exact_from(&mut guest_reads, 5), b"still");
    }

    #[test]
    fn a_forced_client_takes_the_port_from_the_attached_one() {
        let (_temp, socket, mut guest_reads, mut guest_writes) = relay_harness();
        let mut first = connect_with_preamble(&socket, RELAY_PREAMBLE_ATTACH);
        std::io::Write::write_all(&mut first, b"aa").expect("first write");
        assert_eq!(read_exact_from(&mut guest_reads, 2), b"aa");

        let mut second = connect_with_preamble(&socket, RELAY_PREAMBLE_FORCE);
        // Taking over a client that was dropped has to tell the pump its session
        // ended, or the pump keeps serving the client that is gone and never
        // greets this one.
        assert_eq!(
            cang_attach_protocol::read_frame(&mut guest_reads).expect("detach frame"),
            Some(cang_attach_protocol::Frame::Detach),
            "the pump is told the replaced client's session ended"
        );
        std::io::Write::write_all(&mut second, b"takeover").expect("second write");
        assert_eq!(read_exact_from(&mut guest_reads, 8), b"takeover");
        std::io::Write::write_all(&mut guest_writes, b"hello-2").expect("guest write");
        assert_eq!(read_exact_from(&mut second, 7), b"hello-2");
    }

    #[test]
    fn a_client_that_vanishes_is_reported_to_the_pump() {
        // A killed client sends no detach. The pump would then keep serving it,
        // and every later attach would wait for a greeting that never comes.
        let (_temp, socket, mut guest_reads, _guest_writes) = relay_harness();
        let client = connect_with_preamble(&socket, RELAY_PREAMBLE_ATTACH);
        drop(client);
        assert_eq!(
            cang_attach_protocol::read_frame(&mut guest_reads).expect("detach frame"),
            Some(cang_attach_protocol::Frame::Detach),
            "the pump is told the session ended even though the client said nothing"
        );
    }

    #[test]
    fn the_preamble_byte_never_reaches_the_port() {
        let (_temp, socket, mut guest_reads, _guest_writes) = relay_harness();
        let mut client = connect_with_preamble(&socket, RELAY_PREAMBLE_ATTACH);
        std::io::Write::write_all(&mut client, b"payload").expect("write");
        // The port sees the payload only: the preamble was stripped.
        assert_eq!(read_exact_from(&mut guest_reads, 7), b"payload");
    }
}
