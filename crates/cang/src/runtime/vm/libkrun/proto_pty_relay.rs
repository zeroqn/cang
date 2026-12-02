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

use anyhow::{Context, Result};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

/// File name of the socket the worker publishes for the port arm.
pub(in crate::runtime) const PROTO_PTY_PORT_SOCKET: &str = "pty-port.sock";
/// The most either direction may hold before the relay stops reading.
const RELAY_BUFFER_LIMIT: usize = 1024 * 1024;
const RELAY_POLL_MS: i32 = 50;
const RELAY_READ_CHUNK: usize = 16 * 1024;

pub(in crate::runtime) fn socket_path(task_dir: &Path) -> PathBuf {
    task_dir.join(PROTO_PTY_PORT_SOCKET)
}

/// Start the relay for a console port whose host end is `input` (the guest reads
/// it) and `output` (the guest writes it).
///
/// Returns once the listener is bound and the pump thread is running; a failure
/// to bind is reported, because a launch whose socket is missing would leave the
/// CLI attaching to nothing.
pub(in crate::runtime) fn spawn(input: File, output: File, socket_path: &Path) -> Result<()> {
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

fn bind(socket_path: &Path) -> Result<UnixListener> {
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
                Ok((stream, _)) => {
                    if let Err(err) = set_nonblocking(stream.as_raw_fd()) {
                        eprintln!(
                            "cang VM worker: console-port relay could not size its client: {err}"
                        );
                    } else {
                        // Whatever the port already produced stays queued for this
                        // client: the pump greets with `Hello` before any client can
                        // attach, and dropping that greeting would leave the client
                        // waiting for a frame that was thrown away.
                        client = Some(stream);
                        tracing::debug!("cang-pty-port-relay: client attached");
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
                client = None;
                continue;
            }
            if revents & libc::POLLIN != 0 && to_port.len() < RELAY_BUFFER_LIMIT {
                match stream.read(&mut scratch) {
                    Ok(0) => {
                        tracing::debug!("cang-pty-port-relay: client closed");
                        to_client.clear();
                        to_port.clear();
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

    fn connect(socket: &Path) -> UnixStream {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match UnixStream::connect(socket) {
                Ok(stream) => return stream,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("relay socket never became connectable: {err}"),
            }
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
        let mut client = connect(&h.socket);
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
        let mut client = connect(&h.socket);
        assert_eq!(read_exact_from(&mut client, 8), b"greeting");
    }

    #[test]
    fn a_second_client_is_served_after_the_first_leaves() {
        let mut h = harness();
        {
            let mut first = connect(&h.socket);
            std::io::Write::write_all(&mut first, b"first").expect("first write");
            assert_eq!(read_exact_from(&mut h.guest_reads, 5), b"first");
        }
        let mut second = connect(&h.socket);
        std::io::Write::write_all(&mut second, b"second").expect("second write");
        assert_eq!(read_exact_from(&mut h.guest_reads, 6), b"second");
        std::io::Write::write_all(&mut h.guest_writes, b"hello-2").expect("guest write");
        assert_eq!(read_exact_from(&mut second, 7), b"hello-2");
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
}
