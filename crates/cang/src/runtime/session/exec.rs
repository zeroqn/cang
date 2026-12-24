use anyhow::{Context, Result, anyhow, bail};
use cang_exec_protocol::{Frame, PROTOCOL_VERSION, WaypipeAction, read_frame, write_frame};
use std::io::{Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crate::runtime::session::task_control::{
    ActiveTaskStatus, ProcessInspector, ProcfsInspector, list_records, resolve_task_selector,
};

const IO_BUF_SIZE: usize = 16 * 1024;
const FORWARDED_SIGNALS: [i32; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

pub(crate) fn exec_in_task(
    app_dir: &Path,
    task_selector: &str,
    argv: Vec<String>,
    waypipe: Option<Option<&Path>>,
    inspector: &impl ProcessInspector,
) -> Result<ExitCode> {
    if argv.is_empty() {
        bail!("cang exec requires a command");
    }
    let records = list_records(app_dir)?;
    let record = resolve_task_selector(&records, task_selector)?;
    match inspector.status(&record.process) {
        ActiveTaskStatus::Running => {}
        status => bail!(
            "cang task '{}' cannot execute commands because it is {}",
            record.task_id,
            status.as_str()
        ),
    }
    let exec = record.exec.as_ref().ok_or_else(|| {
        anyhow!(
            "cang task '{}' does not support exec; relaunch it with a current cang version",
            record.task_id
        )
    })?;
    if exec.protocol_version != PROTOCOL_VERSION {
        bail!(
            "cang exec protocol version mismatch: host supports {PROTOCOL_VERSION}, task uses {}",
            exec.protocol_version
        );
    }
    let waypipe_action = match waypipe {
        None => WaypipeAction::Disabled,
        Some(None) => {
            if record.waypipe.is_none() {
                bail!(
                    "cang task '{}' does not support Waypipe; relaunch it with --waypipe",
                    record.task_id
                );
            }
            WaypipeAction::Reuse
        }
        Some(Some(target)) => {
            let waypipe = record.waypipe.as_ref().ok_or_else(|| {
                anyhow!(
                    "cang task '{}' does not support Waypipe; relaunch it with --waypipe",
                    record.task_id
                )
            })?;
            let _activation = crate::runtime::session::waypipe_broker::update_target(
                &waypipe.control_socket,
                target,
            )?;
            return exec_on_socket(&exec.socket, argv, WaypipeAction::Replace);
        }
    };
    exec_on_socket(&exec.socket, argv, waypipe_action)
}

pub(crate) fn exec_in_task_with_procfs(
    app_dir: &Path,
    task_selector: &str,
    argv: Vec<String>,
    waypipe: Option<Option<&Path>>,
) -> Result<ExitCode> {
    exec_in_task(app_dir, task_selector, argv, waypipe, &ProcfsInspector)
}

fn exec_on_socket(socket: &Path, argv: Vec<String>, waypipe: WaypipeAction) -> Result<ExitCode> {
    let mut stream = UnixStream::connect(socket).with_context(|| {
        format!(
            "failed to connect to cang exec socket '{}'",
            socket.display()
        )
    })?;
    write_frame(
        &mut stream,
        &Frame::Hello {
            version: PROTOCOL_VERSION,
        },
    )?;
    match read_frame(&mut stream)? {
        Some(Frame::Ready) => {}
        Some(Frame::Error(message)) => bail!("{message}"),
        Some(frame) => bail!("unexpected cang exec handshake frame: {frame:?}"),
        None => bail!("cang exec connection closed during handshake"),
    }
    write_frame(&mut stream, &Frame::Start { argv, waypipe })?;

    let signal_mask = BlockedExecSignals::block()?;
    let signal_fd = SignalFd::new(signal_mask.set())?;
    let stdin = std::io::stdin();
    let mut stdin_open = true;
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    let mut input = vec![0; IO_BUF_SIZE];

    loop {
        let mut fds = [
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if stdin_open { stdin.as_raw_fd() } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: signal_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("cang exec poll failed");
        }

        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            match read_frame(&mut stream)? {
                Some(Frame::Stdout(data)) => {
                    stdout.write_all(&data)?;
                    stdout.flush()?;
                }
                Some(Frame::Stderr(data)) => {
                    stderr.write_all(&data)?;
                    stderr.flush()?;
                }
                Some(Frame::Exit { code }) => {
                    return Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)));
                }
                Some(Frame::Error(message)) => return Err(anyhow!(message)),
                Some(frame) => return Err(anyhow!("unexpected cang exec frame: {frame:?}")),
                None => return Err(anyhow!("cang exec connection closed before exit status")),
            }
        }

        if stdin_open && fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            match stdin.lock().read(&mut input) {
                Ok(0) => {
                    write_frame(&mut stream, &Frame::StdinEof)?;
                    stdin_open = false;
                }
                Ok(read) => write_frame(&mut stream, &Frame::Stdin(input[..read].to_vec()))?,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err).context("failed to read cang exec stdin"),
            }
        }

        if fds[2].revents & libc::POLLIN != 0 {
            write_frame(
                &mut stream,
                &Frame::Signal {
                    signal: signal_fd.read_signal()?,
                },
            )?;
        }
    }
}

struct BlockedExecSignals {
    set: libc::sigset_t,
    previous: libc::sigset_t,
}

impl BlockedExecSignals {
    fn block() -> Result<Self> {
        let mut set = unsafe { std::mem::zeroed::<libc::sigset_t>() };
        if unsafe { libc::sigemptyset(&mut set) } != 0 {
            return Err(std::io::Error::last_os_error()).context("failed to initialize signal set");
        }
        for signal in FORWARDED_SIGNALS {
            if unsafe { libc::sigaddset(&mut set, signal) } != 0 {
                return Err(std::io::Error::last_os_error())
                    .context("failed to add cang exec signal to signal set");
            }
        }
        let mut previous = MaybeUninit::<libc::sigset_t>::uninit();
        let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, previous.as_mut_ptr()) };
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc))
                .context("failed to block cang exec signals");
        }
        Ok(Self {
            set,
            previous: unsafe { previous.assume_init() },
        })
    }

    fn set(&self) -> &libc::sigset_t {
        &self.set
    }
}

impl Drop for BlockedExecSignals {
    fn drop(&mut self) {
        let _ = unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.previous, std::ptr::null_mut())
        };
    }
}

struct SignalFd(i32);

impl SignalFd {
    fn new(set: &libc::sigset_t) -> Result<Self> {
        let fd = unsafe { libc::signalfd(-1, set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to create cang exec signal fd");
        }
        Ok(Self(fd))
    }

    fn as_raw_fd(&self) -> i32 {
        self.0
    }

    fn read_signal(&self) -> Result<i32> {
        let mut info = MaybeUninit::<libc::signalfd_siginfo>::uninit();
        let read = unsafe {
            libc::read(
                self.0,
                info.as_mut_ptr().cast(),
                std::mem::size_of::<libc::signalfd_siginfo>(),
            )
        };
        if read != std::mem::size_of::<libc::signalfd_siginfo>() as isize {
            return Err(std::io::Error::last_os_error())
                .context("failed to read cang exec signal fd");
        }
        Ok(unsafe { info.assume_init() }.ssi_signo as i32)
    }
}

impl Drop for SignalFd {
    fn drop(&mut self) {
        let _ = unsafe { libc::close(self.0) };
    }
}

/// Status of one deadline-bounded exec probe, for guest freeze triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeExecStatus {
    Finished,
    TimedOut,
    Closed,
    Error,
}

/// What one deadline-bounded exec probe produced, including partial output
/// when the connection closed or timed out mid-run.
#[derive(Debug)]
pub(crate) struct ProbeExecResult {
    pub(crate) status: ProbeExecStatus,
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) elapsed_ms: u128,
    pub(crate) truncated: bool,
    pub(crate) message: Option<String>,
}

/// Run `argv` on a task's exec socket with a hard wall-clock budget, sending
/// `StdinEof` immediately and never reading process stdin.
///
/// Unlike `exec_on_socket`, this never blocks `poll` indefinitely: every poll
/// and read/write timeout is capped by the remaining budget. It keeps partial
/// stdout/stderr on timeout or protocol close, which is exactly what a freeze
/// probe needs. On timeout the socket is closed on drop; the caller's guest
/// command must also carry its own `timeout` bound so guest-side work ends too.
pub(crate) fn exec_probe_bounded(
    socket: &Path,
    protocol_version: u16,
    argv: Vec<String>,
    budget: Duration,
    max_output: usize,
) -> ProbeExecResult {
    let started = Instant::now();
    let deadline = started + budget;
    let stream = UnixStream::connect(socket);
    let mut stream = match stream {
        Ok(stream) => stream,
        Err(err) => {
            return ProbeExecResult {
                status: ProbeExecStatus::Error,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                elapsed_ms: started.elapsed().as_millis(),
                truncated: false,
                message: Some(format!(
                    "failed to connect to exec socket '{}': {err}",
                    socket.display()
                )),
            };
        }
    };
    exec_stream_bounded(
        &mut stream,
        protocol_version,
        argv,
        started,
        deadline,
        max_output,
    )
}

fn remaining_ms(deadline: Instant) -> Option<i32> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return None;
    }
    Some(remaining.as_millis().min(i32::MAX as u128).max(1) as i32)
}

fn set_io_timeouts(stream: &UnixStream, deadline: Instant) -> bool {
    let Some(ms) = remaining_ms(deadline) else {
        return false;
    };
    let duration = Duration::from_millis(ms as u64);
    let _ = stream.set_read_timeout(Some(duration));
    let _ = stream.set_write_timeout(Some(duration));
    true
}

fn is_timeout_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )
        })
    })
}

fn append_capped(buf: &mut Vec<u8>, data: &[u8], max: usize, truncated: &mut bool) {
    let room = max.saturating_sub(buf.len());
    if data.len() > room {
        buf.extend_from_slice(&data[..room]);
        *truncated = true;
    } else {
        buf.extend_from_slice(data);
    }
}

fn probe_result(
    status: ProbeExecStatus,
    exit_code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
    started: Instant,
    truncated: bool,
    message: Option<String>,
) -> ProbeExecResult {
    ProbeExecResult {
        status,
        exit_code,
        stdout: String::from_utf8_lossy(stdout).into_owned(),
        stderr: String::from_utf8_lossy(stderr).into_owned(),
        elapsed_ms: started.elapsed().as_millis(),
        truncated,
        message,
    }
}

fn exec_stream_bounded(
    stream: &mut UnixStream,
    protocol_version: u16,
    argv: Vec<String>,
    started: Instant,
    deadline: Instant,
    max_output: usize,
) -> ProbeExecResult {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut truncated = false;

    macro_rules! fail_with {
        ($status:expr, $msg:expr) => {
            return probe_result(
                $status,
                None,
                &stdout,
                &stderr,
                started,
                truncated,
                Some($msg.to_string()),
            )
        };
    }

    macro_rules! timed_out {
        () => {
            return probe_result(
                ProbeExecStatus::TimedOut,
                None,
                &stdout,
                &stderr,
                started,
                truncated,
                Some("exec probe budget exhausted".to_owned()),
            )
        };
    }

    if !set_io_timeouts(stream, deadline) {
        timed_out!();
    }
    if let Err(err) = write_frame(
        stream,
        &Frame::Hello {
            version: protocol_version,
        },
    ) {
        if is_timeout_error(&err) {
            timed_out!();
        }
        fail_with!(
            ProbeExecStatus::Error,
            format!("exec hello write failed: {err:#}")
        );
    }
    if !set_io_timeouts(stream, deadline) {
        timed_out!();
    }
    match read_frame(stream) {
        Ok(Some(Frame::Ready)) => {}
        Ok(Some(Frame::Error(message))) => fail_with!(ProbeExecStatus::Error, message),
        Ok(Some(other)) => fail_with!(
            ProbeExecStatus::Error,
            format!("unexpected handshake frame: {other:?}")
        ),
        Ok(None) => fail_with!(ProbeExecStatus::Closed, "exec closed during handshake"),
        Err(err) => {
            if is_timeout_error(&err) {
                timed_out!();
            }
            fail_with!(
                ProbeExecStatus::Error,
                format!("exec handshake read failed: {err:#}")
            );
        }
    }

    if !set_io_timeouts(stream, deadline) {
        timed_out!();
    }
    if let Err(err) = write_frame(
        stream,
        &Frame::Start {
            argv,
            waypipe: WaypipeAction::Disabled,
        },
    ) {
        if is_timeout_error(&err) {
            timed_out!();
        }
        fail_with!(
            ProbeExecStatus::Error,
            format!("exec start write failed: {err:#}")
        );
    }
    if !set_io_timeouts(stream, deadline) {
        timed_out!();
    }
    if let Err(err) = write_frame(stream, &Frame::StdinEof) {
        if is_timeout_error(&err) {
            timed_out!();
        }
        fail_with!(
            ProbeExecStatus::Error,
            format!("exec stdin EOF write failed: {err:#}")
        );
    }

    loop {
        let Some(rem_ms) = remaining_ms(deadline) else {
            timed_out!();
        };
        let mut pfd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms.min(1_000)) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            fail_with!(ProbeExecStatus::Error, format!("exec poll failed: {err}"));
        }
        if rc == 0 {
            continue;
        }
        if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
            continue;
        }
        if !set_io_timeouts(stream, deadline) {
            timed_out!();
        }
        match read_frame(stream) {
            Ok(Some(Frame::Stdout(data))) => {
                append_capped(&mut stdout, &data, max_output, &mut truncated)
            }
            Ok(Some(Frame::Stderr(data))) => {
                append_capped(&mut stderr, &data, max_output, &mut truncated)
            }
            Ok(Some(Frame::Exit { code })) => {
                return probe_result(
                    ProbeExecStatus::Finished,
                    Some(code),
                    &stdout,
                    &stderr,
                    started,
                    truncated,
                    None,
                );
            }
            Ok(Some(Frame::Error(message))) => {
                fail_with!(ProbeExecStatus::Error, message)
            }
            Ok(Some(_)) => continue,
            Ok(None) => fail_with!(
                ProbeExecStatus::Closed,
                "exec connection closed before exit status"
            ),
            Err(err) => {
                if is_timeout_error(&err) || remaining_ms(deadline).is_none() {
                    timed_out!();
                }
                fail_with!(
                    ProbeExecStatus::Error,
                    format!("exec frame read failed: {err:#}")
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_handshake(peer: &mut UnixStream) -> Vec<String> {
        match read_frame(peer).expect("hello").expect("hello frame") {
            Frame::Hello { version } => assert_eq!(version, PROTOCOL_VERSION),
            other => panic!("expected Hello, got {other:?}"),
        }
        write_frame(peer, &Frame::Ready).expect("ready");
        let argv = match read_frame(peer).expect("start").expect("start frame") {
            Frame::Start { argv, .. } => argv,
            other => panic!("expected Start, got {other:?}"),
        };
        match read_frame(peer)
            .expect("stdin eof")
            .expect("stdin eof frame")
        {
            Frame::StdinEof => {}
            other => panic!("expected StdinEof, got {other:?}"),
        }
        argv
    }

    #[test]
    fn bounded_probe_collects_output_and_exit_code() {
        let (mut client, mut peer) = UnixStream::pair().expect("pair");
        let server = std::thread::spawn(move || {
            let argv = server_handshake(&mut peer);
            assert_eq!(argv, vec!["echo", "ok"]);
            write_frame(&mut peer, &Frame::Stdout(b"probe out".to_vec())).expect("stdout");
            write_frame(&mut peer, &Frame::Stderr(b"probe err".to_vec())).expect("stderr");
            write_frame(&mut peer, &Frame::Exit { code: 0 }).expect("exit");
        });
        let started = Instant::now();
        let result = exec_stream_bounded(
            &mut client,
            PROTOCOL_VERSION,
            vec!["echo".to_owned(), "ok".to_owned()],
            started,
            started + Duration::from_secs(5),
            1024,
        );
        server.join().expect("server");
        assert_eq!(result.status, ProbeExecStatus::Finished);
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.stdout, "probe out");
        assert_eq!(result.stderr, "probe err");
        assert!(!result.truncated);
    }

    #[test]
    fn bounded_probe_times_out_on_a_silent_guest() {
        let (mut client, mut peer) = UnixStream::pair().expect("pair");
        let server = std::thread::spawn(move || {
            let _ = server_handshake(&mut peer);
            std::thread::sleep(Duration::from_millis(500));
        });
        let started = Instant::now();
        let result = exec_stream_bounded(
            &mut client,
            PROTOCOL_VERSION,
            vec!["sleep".to_owned(), "10".to_owned()],
            started,
            started + Duration::from_millis(120),
            1024,
        );
        assert_eq!(result.status, ProbeExecStatus::TimedOut);
        assert!(result.elapsed_ms >= 100, "elapsed={}", result.elapsed_ms);
        assert!(
            result.elapsed_ms < 450,
            "returned too late: {}",
            result.elapsed_ms
        );
        drop(client);
        server.join().expect("server");
    }

    #[test]
    fn bounded_probe_caps_output_and_flags_truncation() {
        let (mut client, mut peer) = UnixStream::pair().expect("pair");
        let server = std::thread::spawn(move || {
            let _ = server_handshake(&mut peer);
            for _ in 0..3 {
                write_frame(&mut peer, &Frame::Stdout(vec![b'x'; 100])).expect("chunk");
            }
            write_frame(&mut peer, &Frame::Exit { code: 0 }).expect("exit");
        });
        let started = Instant::now();
        let result = exec_stream_bounded(
            &mut client,
            PROTOCOL_VERSION,
            vec!["yes".to_owned()],
            started,
            started + Duration::from_secs(5),
            120,
        );
        server.join().expect("server");
        assert_eq!(result.status, ProbeExecStatus::Finished);
        assert_eq!(result.stdout.len(), 120);
        assert!(result.truncated);
    }

    #[test]
    fn append_capped_marks_only_real_loss() {
        let mut buf = Vec::new();
        let mut truncated = false;
        append_capped(&mut buf, b"abc", 3, &mut truncated);
        assert_eq!(buf, b"abc");
        assert!(!truncated);
        append_capped(&mut buf, b"de", 4, &mut truncated);
        assert_eq!(buf, b"abcd");
        assert!(truncated);
    }
}
