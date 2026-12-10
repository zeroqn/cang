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
//!
//! Each round moves what the source will give, not one chunk of it: a read
//! drains to `EAGAIN`, a write fills the far side to `EAGAIN`, and a queue is
//! consumed from a cursor rather than from its front.
//!
//! The cost this removes is the queue-length memmove: `Vec::drain(..n)` shifts
//! everything still queued, so forwarding one 16 KiB chunk out of a full
//! [`RELAY_BUFFER_LIMIT`] queue copied 1 MiB to hand over 16 KiB - 64 bytes of
//! copying per byte forwarded, and it got worse exactly when a queue grew. A
//! cursor makes the front cheap and pays one copy per compaction threshold (see
//! [`crate::buffer`]).
//! Draining to `EAGAIN` also turns one poll round per chunk into one per burst,
//! which a guest burst exercises: the pump coalesces up to 256 KiB into a frame
//! and the port writes at most 32 KiB at a time. The buffers stay bounded by
//! [`RELAY_BUFFER_LIMIT`], so the backpressure contract above is unchanged.

use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

/// File name of the socket the worker publishes for the port arm.
/// The most either direction may hold before the relay stops reading.
const RELAY_BUFFER_LIMIT: usize = 1024 * 1024;
const RELAY_POLL_MS: i32 = 50;
const RELAY_READ_CHUNK: usize = 16 * 1024;

// The relay calls the shared queue its buffer: one direction of this socket.
use crate::buffer::ByteQueue as RelayBuffer;

/// The one-byte preamble and its meaning live in the protocol crate, next to the
/// frames, because the CLI that writes it and the relay that strips it must agree
/// on it. Re-exported here so the relay's own tests read naturally.
pub use cang_attach_protocol::{RELAY_PREAMBLE_ATTACH, RELAY_PREAMBLE_FORCE};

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

/// Push queued client bytes at the port until the device stops taking them.
///
/// Called wherever client bytes can appear, not only where the *previous* poll set
/// said the port was writable: that set is built before this round reads the client,
/// so gating the write on it deferred every keystroke to the next round - one extra
/// poll and one extra loop per press, for bytes that were already in hand. The fd is
/// non-blocking, so an attempt that finds no room costs one `EAGAIN` and the backlog
/// waits for `POLLOUT` exactly as before.
fn flush_to_port(input: &mut File, to_port: &mut RelayBuffer) -> Result<()> {
    while !to_port.is_empty() {
        match input.write(to_port.as_slice()) {
            Ok(0) => break,
            Ok(n) => {
                timing_log("to-port", n);
                to_port.consumed(n)
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(err) => {
                return Err(err).context("console-port relay could not write to the port");
            }
        }
    }
    Ok(())
}

/// How long the client may keep guest output from moving before the relay says so.
///
/// A terminal that stopped draining and a guest that stopped producing look the
/// same from every other read-out: the pump keeps writing, the relay's buffer
/// fills, and the first visible symptom is a timeout somewhere else. One line in
/// the worker's log names which of the two it is.
const CLIENT_STALL_REPORT_AFTER: std::time::Duration = std::time::Duration::from_millis(500);

/// A client that has kept queued guest output from moving, as one report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClientStall {
    waited: std::time::Duration,
    pending: usize,
    /// Which stall this is for the current client, so the log line shows whether
    /// the terminal is failing repeatedly or once.
    episodes: u64,
}

/// Watches the client-bound queue for progress, and reports each stall once.
///
/// "Progress" is the queue reaching zero: a short write still moves bytes, so
/// only a queue that never empties counts. One report per episode, so a long
/// stall cannot flood the log, and an episode ends when the client catches up.
#[derive(Debug, Default)]
struct ClientStallWatch {
    since: Option<std::time::Instant>,
    reported: bool,
    episodes: u64,
}

impl ClientStallWatch {
    fn observe(
        &mut self,
        now: std::time::Instant,
        pending: usize,
        report_after: std::time::Duration,
    ) -> Option<ClientStall> {
        if pending == 0 {
            self.since = None;
            self.reported = false;
            return None;
        }
        let since = *self.since.get_or_insert(now);
        let waited = now.saturating_duration_since(since);
        if self.reported || waited < report_after {
            return None;
        }
        self.reported = true;
        self.episodes += 1;
        Some(ClientStall {
            waited,
            pending,
            episodes: self.episodes,
        })
    }
}

/// Encode a `Detach` into the port's inbound side.
///
/// The relay owns client identity, so it also owns telling the pump that a
/// session ended: a client that vanishes (killed, its host asleep) sends nothing,
/// and without this the pump keeps serving a client that is gone while every
/// later attach waits for a greeting. A client that *did* detach is followed by
/// this second one, which the pump treats as a stray detach from its idle
/// handshake and ignores - it keeps exactly one greeting parked.
fn queue_pump_detach(to_port: &mut RelayBuffer) {
    let mut detach = Vec::new();
    match cang_attach_protocol::write_frame(&mut detach, &cang_attach_protocol::Frame::Detach) {
        Ok(()) => to_port.push(&detach),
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
    let mut to_port = RelayBuffer::default();
    let mut to_client = RelayBuffer::default();
    let mut scratch = vec![0u8; RELAY_READ_CHUNK];
    let mut stall = ClientStallWatch::default();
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
                // Read from the guest's output only while there is room for it:
                // this is the direction's backpressure.
                events: if to_client.room(RELAY_BUFFER_LIMIT) > 0 {
                    libc::POLLIN
                } else {
                    0
                },
                revents: 0,
            });
            fds.len() - 1
        };
        // The port is registered for writability only while a backlog waits for it,
        // and that is what wakes this loop to retry after an `EAGAIN`. Its revents are
        // not consulted: every round attempts the write anyway, because the bytes to
        // write are usually the ones this round just read from the client.
        fds.push(libc::pollfd {
            fd: input.as_raw_fd(),
            events: if to_port.is_empty() { 0 } else { libc::POLLOUT },
            revents: 0,
        });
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
                                to_port.push(&trailing);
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
                                to_port.push(&trailing);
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
                flush_to_port(&mut input, &mut to_port)?;
                continue;
            }
            if revents & libc::POLLIN != 0 && to_port.room(RELAY_BUFFER_LIMIT) > 0 {
                // Drain to `EAGAIN`: one read per poll round leaves the rest of a
                // burst in the socket, and this round's bytes would wait for the
                // next - the relay spent a full poll cycle per 16 KiB, which is a
                // round trip of latency on every interactive frame that happened
                // to arrive behind one.
                let mut gone = false;
                while to_port.room(RELAY_BUFFER_LIMIT) > 0 {
                    match stream.read(&mut scratch) {
                        Ok(0) => {
                            gone = true;
                            break;
                        }
                        Ok(n) => to_port.push(&scratch[..n]),
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            gone = true;
                            break;
                        }
                    }
                }
                if gone {
                    tracing::debug!("cang-pty-port-relay: client closed");
                    to_client.clear();
                    to_port.clear();
                    queue_pump_detach(&mut to_port);
                    client = None;
                    flush_to_port(&mut input, &mut to_port)?;
                    continue;
                }
            }
            if revents & libc::POLLOUT != 0 && !to_client.is_empty() {
                let mut gone = false;
                while !to_client.is_empty() {
                    match stream.write(to_client.as_slice()) {
                        // A short write is normal: the socket took what it could.
                        Ok(0) => break,
                        Ok(n) => {
                            timing_log("to-client", n);
                            to_client.consumed(n)
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            gone = true;
                            break;
                        }
                    }
                }
                if gone {
                    tracing::debug!("cang-pty-port-relay: client output closed");
                    to_client.clear();
                    to_port.clear();
                    // A write-side error is a vanished client too. Without this,
                    // the pump stays attached and the next client waits forever
                    // for a greeting until a forced takeover injects a Detach.
                    queue_pump_detach(&mut to_port);
                    client = None;
                    flush_to_port(&mut input, &mut to_port)?;
                    continue;
                }
            }
        }

        // Everything this round read from the client - and whatever an accept in it
        // queued for the pump - goes out here. The previous shape gated this on the
        // port's `POLLOUT` from the poll set above, which was built before the client
        // was read: for a keystroke that meant handing it over one round later, and
        // the round it waited for was the one the port had to be polled again to find
        // writable. `flush_to_port` stops at `EAGAIN`, so an attempt with no room
        // costs one syscall and the backlog still waits for `POLLOUT`.
        flush_to_port(&mut input, &mut to_port)?;

        if fds[output_index].revents & libc::POLLIN != 0 && to_client.room(RELAY_BUFFER_LIMIT) > 0 {
            // The guest coalesces up to 256 KiB into one frame and the port cap is
            // 32 KiB per write, so a burst is many reads deep: draining it here is
            // what lets one poll round carry a whole burst instead of 16 KiB of it.
            loop {
                let room = to_client.room(RELAY_BUFFER_LIMIT);
                if room == 0 {
                    break;
                }
                let chunk = room.min(scratch.len());
                match output.read(&mut scratch[..chunk]) {
                    Ok(0) => {
                        // The port closed: nothing more will arrive from the guest.
                        tracing::debug!("cang-pty-port-relay: port closed");
                        if !to_client.is_empty()
                            && let Some(stream) = client.as_mut()
                        {
                            let _ = stream.write(to_client.as_slice());
                        }
                        return Ok(());
                    }
                    Ok(n) => to_client.push(&scratch[..n]),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(err) => {
                        return Err(err).context("console-port relay could not read the port");
                    }
                }
            }
        }

        if let Some(stall) = stall.observe(
            std::time::Instant::now(),
            to_client.len(),
            CLIENT_STALL_REPORT_AFTER,
        ) {
            tracing::warn!(
                target: "cang-pty-port-relay",
                "client is not draining: waited_ms={} pending_bytes={} limit_bytes={} episodes={}",
                stall.waited.as_millis(),
                stall.pending,
                RELAY_BUFFER_LIMIT,
                stall.episodes,
            );
        }
    }
}

/// Append one timestamped line to the timing log named by `CANG_PTY_TIMING_LOG`.
///
/// The relay is a host process, so its clock is the same clock the host's keystroke
/// probe reads - which is the whole point: a timing line here can be subtracted from
/// the tap's receipt without crossing the guest's clock, and that subtraction is what
/// splits "host-side" from "everything downstream (the guest)".
///
/// Off unless `CANG_PTY_TIMING_LOG` is set: this is a diagnostic, and a log line per
/// frame is exactly the kind of cost that turns a latency measurement into a
/// measurement of itself.
fn timing_log(direction: &str, bytes: usize) {
    use std::sync::OnceLock;
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    let path = PATH.get_or_init(|| std::env::var("CANG_PTY_TIMING_LOG").ok());
    let Some(path) = path else { return };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    use std::io::Write as _;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{now_ms}\t{direction}\t{bytes}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{FromRawFd, IntoRawFd};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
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
        let socket = temp.path().join("pty-relay.sock");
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
            .join("pty-relay.sock");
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
        let socket = temp.path().join("pty-relay.sock");
        std::fs::create_dir_all(temp.path()).expect("dir");
        let stale = UnixListener::bind(&socket).expect("stale socket");
        drop(stale);
        let (port_in, _guest_reads) = UnixStream::pair().expect("pair in");
        let (_guest_writes, port_out) = UnixStream::pair().expect("pair out");
        spawn(as_file(port_in), as_file(port_out), &socket).expect("bind over stale socket");
    }

    fn relay_harness() -> (tempfile::TempDir, PathBuf, UnixStream, UnixStream) {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket = temp.path().join("pty-relay.sock");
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

        // The replaced client is told too, and by the transport rather than by a
        // frame: the relay closes its socket, so `cang attach` reads EOF and returns
        // instead of sitting on a stream that will never carry another frame. That
        // was the hang the takeover left behind in the terminal that ran it.
        let mut buf = [0u8; 16];
        match std::io::Read::read(&mut first, &mut buf) {
            Ok(0) => {}
            other => panic!("a forced-out client must see EOF, got {other:?}"),
        }
    }

    #[test]
    fn a_client_that_stops_draining_is_reported_once_per_episode() {
        let base = Instant::now();
        let after = Duration::from_millis(500);
        let mut watch = ClientStallWatch::default();

        // Nothing queued is not a stall, and it resets the episode.
        assert_eq!(watch.observe(base, 0, after), None);
        // Queued output that keeps moving does not reach the threshold.
        assert_eq!(
            watch.observe(base, 4096, after),
            None,
            "the threshold has not elapsed"
        );
        assert_eq!(
            watch.observe(base + Duration::from_millis(499), 4096, after),
            None
        );
        assert_eq!(
            watch.observe(base + Duration::from_millis(500), 4096, after),
            Some(ClientStall {
                waited: Duration::from_millis(500),
                pending: 4096,
                episodes: 1,
            })
        );
        // One report per episode: a longer stall does not repeat it.
        assert_eq!(
            watch.observe(base + Duration::from_secs(5), 4096, after),
            None,
            "an already-reported stall must not flood the log"
        );

        // The client catching up ends the episode; a second one is reported again.
        assert_eq!(watch.observe(base + Duration::from_secs(6), 0, after), None);
        assert_eq!(
            watch.observe(base + Duration::from_secs(7), 10, after),
            None
        );
        assert_eq!(
            watch.observe(base + Duration::from_millis(7500), 10, after),
            Some(ClientStall {
                waited: Duration::from_millis(500),
                pending: 10,
                episodes: 2,
            })
        );
        assert_eq!(watch.episodes, 2, "each episode is counted once");
    }

    #[test]
    fn a_client_whose_output_write_fails_is_reported_to_the_pump() {
        use std::net::Shutdown;

        let (_temp, socket, mut guest_reads, mut guest_writes) = relay_harness();
        let client = connect_with_preamble(&socket, RELAY_PREAMBLE_ATTACH);
        // Keep the write half open so this exercises the output error path rather
        // than the ordinary POLLHUP/read-EOF path above.
        client
            .shutdown(Shutdown::Read)
            .expect("shutdown client reads");
        std::thread::sleep(Duration::from_millis(50));
        guest_writes
            .write_all(b"cannot be delivered")
            .expect("guest output");

        assert_eq!(
            cang_attach_protocol::read_frame(&mut guest_reads).expect("detach frame"),
            Some(cang_attach_protocol::Frame::Detach),
            "an output-side disappearance must release the guest pump"
        );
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

    /// A client that bundles its preamble with its first bytes. The relay strips the
    /// byte and hands the rest over *in the round it accepted*, which is the widened
    /// call site's job - and the rest must arrive once, not twice.
    #[test]
    fn a_preamble_bundled_with_its_payload_forwards_the_payload_once() {
        let (_temp, socket, mut guest_reads, _guest_writes) = relay_harness();
        let mut client = UnixStream::connect(&socket).expect("connect");
        let mut bundled = vec![RELAY_PREAMBLE_ATTACH];
        bundled.extend_from_slice(b"bundled");
        std::io::Write::write_all(&mut client, &bundled).expect("bundled write");
        assert_eq!(read_exact_from(&mut guest_reads, 7), b"bundled");
        guest_reads
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("timeout");
        let mut extra = Vec::new();
        match std::io::Read::read(&mut guest_reads, &mut extra) {
            Ok(0) => panic!("the port closed instead of idling"),
            Ok(n) => panic!("the port received {n} bytes twice"),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => panic!("port read failed: {err}"),
        }
    }

    /// Both directions busy in one round: the guest has an output backlog and the
    /// client types into it. Each direction crosses exactly once, in order - the
    /// property the ports' widened write sites must not break.
    #[test]
    fn a_round_with_both_directions_busy_forwards_each_once() {
        let mut h = harness();
        let mut client = connect_with_preamble(&h.socket, RELAY_PREAMBLE_ATTACH);
        let backlog = vec![b'g'; 64 * 1024];
        std::io::Write::write_all(&mut h.guest_writes, &backlog).expect("guest write");
        std::io::Write::write_all(&mut client, b"keys").expect("client write");
        assert_eq!(read_exact_from(&mut h.guest_reads, 4), b"keys");
        let got = read_exact_from(&mut client, backlog.len());
        assert_eq!(got, backlog, "the guest's backlog crosses once, in order");
    }

    #[test]
    fn the_preamble_byte_never_reaches_the_port() {
        let (_temp, socket, mut guest_reads, _guest_writes) = relay_harness();
        let mut client = connect_with_preamble(&socket, RELAY_PREAMBLE_ATTACH);
        std::io::Write::write_all(&mut client, b"payload").expect("write");
        // The port sees the payload only: the preamble was stripped.
        assert_eq!(read_exact_from(&mut guest_reads, 7), b"payload");
    }

    /// The invariant the cursor exists for: consuming from the front costs nothing
    /// until the consumed prefix is worth one copy, and no byte is lost or
    /// reordered across that boundary.
    #[test]
    fn a_cursor_consumes_without_copying_the_queue_behind_it() {
        let mut buffer = RelayBuffer::default();
        let burst: Vec<u8> = (0..RELAY_BUFFER_LIMIT as u32)
            .map(|i| (i % 251) as u8)
            .collect();
        buffer.push(&burst);
        assert_eq!(buffer.len(), burst.len());

        let mut seen = Vec::new();
        let mut forwarded = 0;
        // Hand over 16 KiB at a time, as a short write would.
        while forwarded < burst.len() {
            let take = (burst.len() - forwarded).min(RELAY_READ_CHUNK);
            seen.extend_from_slice(&buffer.as_slice()[..take]);
            buffer.consumed(take);
            forwarded += take;
        }
        assert_eq!(seen, burst, "the stream must survive the cursor exactly");
        assert!(buffer.is_empty());
        assert_eq!(
            buffer.buf.len(),
            0,
            "a fully consumed buffer releases its memory"
        );
    }

    /// A frame arriving while an earlier one is still partly handed over goes after
    /// it, never over it. The version this replaced wrote the new bytes into the
    /// consumed prefix and dropped `off` by their length, which looks correct only
    /// when the consumed and the pending bytes are the same byte - so the test that
    /// pinned it used one byte for both and could not fail. In the port's direction
    /// the two differ by construction: the device takes 32 KiB per write, so a frame
    /// larger than that is always partly pending when the next keystroke arrives.
    #[test]
    fn an_append_lands_after_the_bytes_still_pending() {
        let mut buffer = RelayBuffer::default();
        buffer.push(&[1u8; 4096]);
        buffer.consumed(2048);
        buffer.push(&[2u8; 512]);
        assert_eq!(buffer.len(), 2048 + 512);
        assert_eq!(&buffer.as_slice()[..2048], &[1u8; 2048]);
        assert_eq!(&buffer.as_slice()[2048..], &[2u8; 512]);
    }

    #[test]
    fn room_stops_at_the_limit_so_backpressure_reaches_the_source() {
        let mut buffer = RelayBuffer::default();
        buffer.push(&[0u8; RELAY_BUFFER_LIMIT - 1024]);
        assert_eq!(buffer.room(RELAY_BUFFER_LIMIT), 1024);
        buffer.push(&[0u8; 1024]);
        assert_eq!(
            buffer.room(RELAY_BUFFER_LIMIT),
            0,
            "a full buffer has no room"
        );
        buffer.consumed(1024);
        assert_eq!(
            buffer.room(RELAY_BUFFER_LIMIT),
            1024,
            "consuming restores it"
        );
    }

    /// A guest burst wider than one chunk crosses to the client whole: no byte
    /// dropped, duplicated or reordered by the cursor's compaction.
    #[test]
    fn a_burst_wider_than_one_chunk_arrives_whole() {
        let harness = harness();
        let mut client = connect_with_preamble(&harness.socket, RELAY_PREAMBLE_ATTACH);
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut guest = harness.guest_writes;
        guest
            .set_write_timeout(Some(Duration::from_secs(1)))
            .expect("write timeout");

        // Eight chunks, written one after another without the client reading: the
        // relay queues them (128 KiB is well inside its limit) and hands them on
        // in the order they arrived.
        let mut sent = Vec::new();
        for round in 0..8u32 {
            let chunk: Vec<u8> = (0..RELAY_READ_CHUNK as u32)
                .map(|i| ((i + round) % 249) as u8)
                .collect();
            guest.write_all(&chunk).expect("guest write");
            sent.extend_from_slice(&chunk);
        }
        let got = read_exact_from(&mut client, sent.len());
        assert_eq!(got, sent, "the burst must cross byte for byte");
    }
}
