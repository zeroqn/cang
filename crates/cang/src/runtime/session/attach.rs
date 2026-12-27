use anyhow::{Context, Result, anyhow, bail};
use cang_attach_protocol::{
    DetachFilter, Frame, PROTOCOL_VERSION, read_frame,
    terminal_trace::{trace_data_from_env, trace_event_from_env},
    write_frame,
};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::runtime::session::attach_profile::HostAttachProfiler;

use crate::runtime::session::task_control::{
    ActiveTaskStatus, ProcessInspector, list_records, resolve_task_selector,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_RETRY: Duration = Duration::from_millis(50);
const READY_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const READY_CONNECT_RETRY: Duration = Duration::from_millis(10);
const IO_BUF_SIZE: usize = 16 * 1024;
/// How many data frames may wait behind one blocked write before stdin parks.
const INPUT_DATA_QUEUE_DEPTH: usize = 64;
/// How long the input writer waits for a data frame before checking control.
const INPUT_QUEUE_POLL_MS: u64 = 5;
/// How long a proxy whose data lane is full waits before offering the frame
/// again. Short enough that the session resumes promptly, long enough that the
/// service routine it runs meanwhile costs nothing when nothing changed.
const INPUT_PUSH_RETRY_MS: u64 = 5;
const ATTACH_IO_POLL_MS: i32 = 100;
/// How long the attached reader waits for a guest frame before it re-checks
/// whether this client has asked to leave. A detach is this client's own
/// decision, so it may not wait on the guest to answer - but the wait must not
/// block either, or a pump that is busy (or wedged on its PTY) would hold the
/// host terminal for as long as it stayed that way.
const DETACH_POLL: Duration = Duration::from_millis(50);
const DAEMON_BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(10);
const DAEMON_OUTPUT_IDLE_TIMEOUT: Duration = Duration::from_millis(300);
const FRAME_HEADER_LEN: usize = 5;
const MAX_ATTACH_PAYLOAD_LEN: usize = 16 * 1024 * 1024;
const HOST_OUTPUT_BATCH_MAX_FRAMES: usize = 16;
const HOST_OUTPUT_BATCH_MAX_BYTES: usize = IO_BUF_SIZE;
/// The PTY's end-of-input byte: a canonical-mode tty turns it into a read() that
/// returns 0, which is how a guest command sees the end of the host's stdin.
const PTY_END_OF_INPUT_BYTE: u8 = 0x04;
const FOCUS_GAINED_INPUT: &[u8] = b"\x1b[I";
const FOCUS_LOST_INPUT: &[u8] = b"\x1b[O";
const FOCUS_REPORT_ENABLE_OUTPUT: &[u8] = b"\x1b[?1004h";
const FOCUS_REPORT_GUARD_WINDOW: Duration = Duration::from_millis(750);

#[derive(Debug, Clone, Default)]
pub(crate) struct AttachInputPolicy {
    suppress_focus_input: bool,
    focus_report_guard: Option<Arc<Mutex<FocusReportGuard>>>,
    stdin_eof: StdinEofPolicy,
}

/// What the host does when its own stdin reaches EOF.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum StdinEofPolicy {
    /// Treat it as a request to leave the session attached no longer. This is
    /// right for an interactive shell session, whose stdin is the host terminal.
    #[default]
    Detach,
    /// Keep the session and end its input instead. This is what a process
    /// launcher needs: `cang -- <command>` is routinely started with stdin on
    /// /dev/null or a closed pipe, and detaching there threw away the command's
    /// output and its exit status while the command itself kept running.
    EndInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdinEofAction {
    Detach,
    SendEndOfInput,
    Nothing,
}

impl AttachInputPolicy {
    pub(crate) fn new(suppress_focus_input: bool, focus_report_guard: bool) -> Self {
        Self {
            suppress_focus_input,
            focus_report_guard: focus_report_guard
                .then(|| Arc::new(Mutex::new(FocusReportGuard::default()))),
            stdin_eof: StdinEofPolicy::default(),
        }
    }

    /// Keep the attached session when the host's stdin ends, translating the
    /// EOF into the guest PTY's end-of-input byte instead of a detach request.
    pub(crate) fn end_session_input_on_stdin_eof(mut self) -> Self {
        self.stdin_eof = StdinEofPolicy::EndInput;
        self
    }

    fn stdin_eof_action(&self, stdin_is_tty: bool) -> StdinEofAction {
        match self.stdin_eof {
            StdinEofPolicy::Detach => StdinEofAction::Detach,
            // A host terminal that returns EOF is a closed terminal, not a
            // finished input stream, so nothing is invented for it.
            StdinEofPolicy::EndInput if stdin_is_tty => StdinEofAction::Nothing,
            StdinEofPolicy::EndInput => StdinEofAction::SendEndOfInput,
        }
    }

    fn filter_host_input(&self, input: Vec<u8>) -> Vec<u8> {
        self.filter_host_input_at(input, Instant::now())
    }

    fn filter_host_input_at(&self, input: Vec<u8>, now: Instant) -> Vec<u8> {
        if self.suppress_focus_input {
            return strip_focus_input(input.as_slice());
        }
        let Some(guard) = &self.focus_report_guard else {
            return input;
        };
        match guard.lock() {
            Ok(mut guard) => guard.filter_host_input_at(input, now),
            Err(_) => input,
        }
    }

    fn observe_guest_output(&self, output: &[u8]) {
        self.observe_guest_output_at(output, Instant::now());
    }

    fn observe_guest_output_at(&self, output: &[u8], now: Instant) {
        let Some(guard) = &self.focus_report_guard else {
            return;
        };
        if let Ok(mut guard) = guard.lock() {
            guard.observe_guest_output_at(output, now);
        }
    }
}

#[derive(Debug, Default)]
struct FocusReportGuard {
    active_until: Option<Instant>,
    output_suffix: Vec<u8>,
}

impl FocusReportGuard {
    fn observe_guest_output_at(&mut self, output: &[u8], now: Instant) {
        let mut search = Vec::with_capacity(self.output_suffix.len() + output.len());
        search.extend_from_slice(&self.output_suffix);
        search.extend_from_slice(output);
        if contains_subslice(&search, FOCUS_REPORT_ENABLE_OUTPUT) {
            self.active_until = Some(now + FOCUS_REPORT_GUARD_WINDOW);
        }
        self.update_output_suffix(&search);
    }

    fn filter_host_input_at(&mut self, input: Vec<u8>, now: Instant) -> Vec<u8> {
        if !self.is_active_at(now) {
            return input;
        }
        self.filter_guarded_host_input(input.as_slice())
    }

    fn filter_guarded_host_input(&mut self, input: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(input.len());
        let mut remaining = input;
        while !remaining.is_empty() {
            if remaining.starts_with(FOCUS_GAINED_INPUT) || remaining.starts_with(FOCUS_LOST_INPUT)
            {
                remaining = &remaining[FOCUS_GAINED_INPUT.len()..];
            } else {
                output.extend_from_slice(remaining);
                self.active_until = None;
                return output;
            }
        }
        output
    }

    fn is_active_at(&mut self, now: Instant) -> bool {
        match self.active_until {
            Some(active_until) if now < active_until => true,
            Some(_) => {
                self.active_until = None;
                false
            }
            None => false,
        }
    }

    fn update_output_suffix(&mut self, bytes: &[u8]) {
        let suffix_len = FOCUS_REPORT_ENABLE_OUTPUT.len().saturating_sub(1);
        let start = bytes.len().saturating_sub(suffix_len);
        self.output_suffix.clear();
        self.output_suffix.extend_from_slice(&bytes[start..]);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttachOutcome {
    Detached,
    Exited(i32),
}

impl AttachOutcome {
    pub(crate) fn message(self) -> String {
        match self {
            Self::Detached => "cang: detached\n".to_owned(),
            Self::Exited(code) => format!("cang: session exited with status {code}\n"),
        }
    }
}

pub(crate) type ExitObserver<'a> = Option<&'a dyn Fn(i32) -> Result<()>>;

#[derive(Clone, Copy)]
struct AttachProxyOptions<'a> {
    input_policy: &'a AttachInputPolicy,
    exit_observer: ExitObserver<'a>,
    /// The client's own decision to leave, once its stdin has sent a `Detach`.
    detach: &'a AtomicBool,
}

fn observe_exit(observer: ExitObserver<'_>, code: i32) -> Result<()> {
    if let Some(observer) = observer {
        observer(code).context("failed to record managed guest exit at exit-frame observation")?;
    }
    Ok(())
}

/// Attach to a task through the socket its record names.
///
/// The policy is a parameter rather than a default inside because it decides what
/// this client's own stdin reaching EOF means - detach, for an interactive
/// terminal; end the guest's input, for a launcher - and that answer is the
/// caller's, not this function's.
pub(crate) fn attach_to_task(
    app_dir: &Path,
    task_selector: &str,
    inspector: &impl ProcessInspector,
    force: bool,
    input_policy: AttachInputPolicy,
) -> Result<String> {
    let records = list_records(app_dir)?;
    let record = resolve_task_selector(&records, task_selector)?;
    match inspector.status(&record.process) {
        ActiveTaskStatus::Running => {}
        status => bail!(
            "cang task '{}' is not attachable because it is {}",
            record.task_id,
            status.as_str()
        ),
    }
    let managed = record.managed.as_ref().ok_or_else(|| {
        anyhow!(
            "cang task '{}' is not a managed attachable session",
            record.task_id
        )
    })?;
    // The record names the relay socket the session publishes. A record written
    // before the console port carried only the guest vsock attach port, which no
    // longer exists: that is a task nobody can attach to, and it has to say so
    // rather than dial a path with no listener.
    let socket = managed.pty_socket.as_deref().ok_or_else(|| {
        anyhow!(
            "cang task '{}' has no console-port socket to attach to; it was launched \
             before the console port became the session transport",
            record.task_id
        )
    })?;
    let outcome = attach_to_socket_with_policy(socket, force, input_policy)?;
    Ok(outcome.message())
}

fn attach_to_socket_with_policy(
    socket_path: &Path,
    force: bool,
    input_policy: AttachInputPolicy,
) -> Result<AttachOutcome> {
    let stream = connect_with_retry(socket_path, ConnectPolicy::reconnect())?;
    // Every session socket is the worker's relay now: the guest vsock attach port
    // it would have bypassed was retired with the transport.
    attach_stream_with_policy(stream, force, true, input_policy)
}

#[cfg(test)]
pub(crate) fn attach_to_ready_socket_with_input_policy(
    socket_path: &Path,
    daemon: bool,
    input_policy: AttachInputPolicy,
) -> Result<AttachOutcome> {
    attach_to_ready_socket_with_input_policy_and_exit_observer(
        socket_path,
        daemon,
        input_policy,
        None,
    )
}

pub(crate) fn attach_to_ready_socket_with_input_policy_and_exit_observer(
    socket_path: &Path,
    daemon: bool,
    input_policy: AttachInputPolicy,
    exit_observer: ExitObserver<'_>,
) -> Result<AttachOutcome> {
    attach_to_ready_socket_with_policy(
        socket_path,
        ConnectPolicy::post_ready(),
        daemon,
        input_policy,
        exit_observer,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConnectPolicy {
    timeout: Duration,
    retry: Duration,
}

impl ConnectPolicy {
    fn reconnect() -> Self {
        Self {
            timeout: CONNECT_TIMEOUT,
            retry: CONNECT_RETRY,
        }
    }

    fn post_ready() -> Self {
        Self {
            timeout: READY_CONNECT_TIMEOUT,
            retry: READY_CONNECT_RETRY,
        }
    }
}

fn connect_with_retry(socket_path: &Path, policy: ConnectPolicy) -> Result<UnixStream> {
    let deadline = Instant::now() + policy.timeout;
    let mut last_error = None;
    while Instant::now() <= deadline {
        match UnixStream::connect(socket_path) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                last_error = Some(err);
                thread::sleep(policy.retry);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout")))
        .with_context(|| {
            format!(
                "failed to connect to cang attach socket '{}'",
                socket_path.display()
            )
        })
}

fn attach_to_ready_socket_with_policy(
    socket_path: &Path,
    policy: ConnectPolicy,
    daemon: bool,
    input_policy: AttachInputPolicy,
    exit_observer: ExitObserver<'_>,
) -> Result<AttachOutcome> {
    let deadline = Instant::now() + policy.timeout;
    // The launch path dials the session's relay socket, so it always announces
    // itself with the preamble.
    let relay = true;
    let mut last_error = None;
    while Instant::now() <= deadline {
        match UnixStream::connect(socket_path) {
            Ok(mut stream) => {
                // The relay takes a one-byte preamble; the vsock socket does not.
                write_relay_preamble(&mut stream, false, relay)?;
                match read_initial_hello(&mut stream)? {
                    InitialHello::Ready if daemon => {
                        return attach_stream_after_hello_daemon(
                            stream,
                            input_policy,
                            exit_observer,
                        );
                    }
                    InitialHello::Ready => {
                        return attach_stream_after_hello(stream, input_policy, exit_observer);
                    }
                    InitialHello::ClosedBeforeHandshake => {
                        last_error = Some(anyhow!("cang attach socket closed before handshake"));
                    }
                    InitialHello::Busy => {
                        last_error = Some(anyhow!("cang task already has an attached client"));
                    }
                }
            }
            Err(err) => {
                last_error = Some(anyhow!(err));
            }
        }
        thread::sleep(policy.retry);
    }
    Err(last_error.unwrap_or_else(|| anyhow!("timeout"))).with_context(|| {
        format!(
            "failed to complete initial cang attach handshake with ready socket '{}'",
            socket_path.display()
        )
    })
}

fn attach_stream_with_policy(
    mut stream: UnixStream,
    force: bool,
    relay: bool,
    input_policy: AttachInputPolicy,
) -> Result<AttachOutcome> {
    write_relay_preamble(&mut stream, force, relay)?;
    match read_initial_hello(&mut stream)? {
        InitialHello::Ready => attach_stream_after_hello(stream, input_policy, None),
        InitialHello::ClosedBeforeHandshake => bail!(
            "cang task already has an attached client (the relay refused this one); run 'cang attach --force' to take the session over"
        ),
        InitialHello::Busy if !force => bail!("cang task already has an attached client"),
        InitialHello::Busy => {
            trace_event_from_env("host", "force-attach", "direction=host-to-guest");
            write_frame(&mut stream, &Frame::ForceAttach)?;
            match read_initial_hello(&mut stream)? {
                InitialHello::Ready => attach_stream_after_hello(stream, input_policy, None),
                _ => bail!(
                    "cang task did not release its attached client for a forced takeover; the guest init in this image may predate cang attach --force"
                ),
            }
        }
    }
}

/// Tell the worker's relay socket whether this client may take the port.
///
/// The relay is byte-transparent for everything after this byte, and the vsock
/// attach socket does not read a preamble at all, so this is written only for the
/// relay (`map pty-on-console`, ticket 02's `Busy`/`ForceAttach` policy).
fn write_relay_preamble(stream: &mut UnixStream, force: bool, relay: bool) -> Result<()> {
    if !relay {
        return Ok(());
    }
    let byte = if force {
        cang_attach_protocol::RELAY_PREAMBLE_FORCE
    } else {
        cang_attach_protocol::RELAY_PREAMBLE_ATTACH
    };
    std::io::Write::write_all(stream, &[byte])
        .context("failed to announce this client to the console-port relay")?;
    Ok(())
}

enum InitialHello {
    Ready,
    ClosedBeforeHandshake,
    Busy,
}

fn read_initial_hello(stream: &mut UnixStream) -> Result<InitialHello> {
    match read_frame(stream)? {
        Some(Frame::Hello { version }) if version == PROTOCOL_VERSION => Ok(InitialHello::Ready),
        Some(Frame::Hello { version }) => bail!(
            "cang attach protocol version mismatch: host supports {PROTOCOL_VERSION}, guest reported {version}"
        ),
        Some(Frame::Busy) => Ok(InitialHello::Busy),
        Some(Frame::Error(message)) => bail!("cang attach failed: {message}"),
        Some(frame) => bail!("unexpected first cang attach frame: {frame:?}"),
        None => Ok(InitialHello::ClosedBeforeHandshake),
    }
}

fn attach_stream_after_hello(
    mut stream: UnixStream,
    input_policy: AttachInputPolicy,
    exit_observer: ExitObserver<'_>,
) -> Result<AttachOutcome> {
    let initial_size = terminal_size(libc::STDIN_FILENO);
    let mut raw = RawTerminalMode::enter(libc::STDIN_FILENO)?;
    write_initial_attach_frames(&mut stream, initial_size)?;
    let (writer, writer_thread) = InputSink::spawn(stream.try_clone()?)?;
    let active = Arc::new(AtomicBool::new(true));
    // Set by this client's stdin the moment it sends the guest a `Detach`, and
    // the reader's only reason to stop. See `proxy_remote_loop`.
    let detach = Arc::new(AtomicBool::new(false));
    let stdin_sink = writer.clone();
    let stdin_active = active.clone();
    let stdin_input_policy = input_policy.clone();
    let stdin_detach = detach.clone();
    let stdin_thread = thread::Builder::new()
        .name("cang-stdin".into())
        .spawn(move || proxy_stdin(stdin_sink, stdin_active, stdin_input_policy, stdin_detach))
        .expect("spawn stdin proxy");

    let outcome = proxy_remote(stream, &input_policy, exit_observer, &detach, &writer);
    tracing::debug!("attach teardown: remote loop done");
    if let Some(raw) = raw.as_mut() {
        raw.restore_now();
    }
    tracing::debug!("attach teardown: terminal restored");
    stop_attach_inputs(&active, stdin_thread, writer, writer_thread);
    tracing::debug!("attach teardown: inputs stopped");
    outcome
}

fn attach_stream_after_hello_daemon(
    stream: UnixStream,
    input_policy: AttachInputPolicy,
    exit_observer: ExitObserver<'_>,
) -> Result<AttachOutcome> {
    attach_stream_after_hello_daemon_with_tty_check(stream, input_policy, exit_observer, || {
        daemon_bootstrap_tty_available(libc::STDIN_FILENO, libc::STDOUT_FILENO)
    })
}

fn attach_stream_after_hello_daemon_with_tty_check(
    mut stream: UnixStream,
    input_policy: AttachInputPolicy,
    exit_observer: ExitObserver<'_>,
    tty_available: impl FnOnce() -> bool,
) -> Result<AttachOutcome> {
    ensure_daemon_bootstrap_tty(tty_available)?;
    let initial_size = terminal_size(libc::STDIN_FILENO);
    let mut raw = RawTerminalMode::enter(libc::STDIN_FILENO)?;
    write_initial_attach_frames(&mut stream, initial_size)?;
    let (writer, writer_thread) = InputSink::spawn(stream.try_clone()?)?;
    let active = Arc::new(AtomicBool::new(true));
    let detach = Arc::new(AtomicBool::new(false));
    let stdin_sink = writer.clone();
    let stdin_active = active.clone();
    let stdin_input_policy = input_policy.clone();
    let stdin_detach = detach.clone();
    let stdin_thread = thread::Builder::new()
        .name("cang-stdin".into())
        .spawn(move || proxy_stdin(stdin_sink, stdin_active, stdin_input_policy, stdin_detach))
        .expect("spawn stdin proxy");

    let mut stdout = std::io::stdout().lock();
    let outcome = proxy_remote_until_daemon_idle(
        &mut stream,
        &writer,
        &mut stdout,
        DAEMON_BOOTSTRAP_TIMEOUT,
        DAEMON_OUTPUT_IDLE_TIMEOUT,
        AttachProxyOptions {
            input_policy: &input_policy,
            exit_observer,
            detach: &detach,
        },
    );
    if let Some(raw) = raw.as_mut() {
        raw.restore_now();
    }
    stop_attach_inputs(&active, stdin_thread, writer, writer_thread);
    outcome
}

fn ensure_daemon_bootstrap_tty(tty_available: impl FnOnce() -> bool) -> Result<()> {
    if tty_available() {
        Ok(())
    } else {
        bail!(
            "cang --daemon requires stdin and stdout to be connected to a TTY for target terminal initialization"
        )
    }
}

fn daemon_bootstrap_tty_available(stdin_fd: i32, stdout_fd: i32) -> bool {
    is_tty(stdin_fd) && is_tty(stdout_fd)
}

fn is_tty(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

fn write_initial_attach_frames<W>(writer: &mut W, initial_size: Option<TerminalSize>) -> Result<()>
where
    W: Write,
{
    if let Some(size) = initial_size {
        trace_event_from_env(
            "host",
            "resize",
            &format!(
                "direction=host-to-guest-initial rows={} cols={}",
                size.rows, size.cols
            ),
        );
        write_frame(
            writer,
            &Frame::Resize {
                rows: size.rows,
                cols: size.cols,
            },
        )?;
    }
    trace_event_from_env("host", "attach", "direction=host-to-guest");
    write_frame(writer, &Frame::Attach)
}

/// Stop the reader's input side: the stdin proxy first, then the writer.
///
/// The proxy parks in `poll` for one tick at a time and only leaves its loop
/// when the shared flag says stop. Joining it without setting that flag blocks
/// until the *terminal* closes, which is what a finished session used to look
/// like: the guest had exited, `logout` had been printed, and the CLI sat in
/// `futex_do_wait` on the join for as long as the caller's terminal stayed
/// open (measured: 57 s to 6 min). Both entry points call this so the flag
/// cannot be forgotten on one of them again.
fn stop_attach_inputs(
    active: &AtomicBool,
    stdin_thread: thread::JoinHandle<Result<()>>,
    writer: InputSink,
    writer_thread: thread::JoinHandle<()>,
) {
    active.store(false, Ordering::Release);
    let _ = stdin_thread.join();
    writer.report();
    writer.interrupt_writer();
    drop(writer);
    let _ = writer_thread.join();
}

fn proxy_stdin(
    sink: InputSink,
    active: Arc<AtomicBool>,
    input_policy: AttachInputPolicy,
    detach: Arc<AtomicBool>,
) -> Result<()> {
    let mut filter = DetachFilter::default();
    let mut input = std::io::stdin().lock();
    let mut buf = [0u8; IO_BUF_SIZE];
    let mut last_size = terminal_size(libc::STDIN_FILENO);
    let stdin_is_tty = is_tty(libc::STDIN_FILENO);

    while active.load(Ordering::Acquire) {
        if let Some(size) = terminal_size_changed(&mut last_size) {
            trace_event_from_env(
                "host",
                "resize",
                &format!(
                    "direction=host-to-guest-live rows={} cols={}",
                    size.rows, size.cols
                ),
            );
            write_to_guest(
                &sink,
                Frame::Resize {
                    rows: size.rows,
                    cols: size.cols,
                },
            )?;
        }
        match wait_for_stdin(ATTACH_IO_POLL_MS)? {
            StdinReadiness::TimedOut => {
                let mut output = Vec::new();
                filter.flush_incomplete_escape_sequence(&mut output);
                write_host_input_data_to_guest(
                    &sink,
                    &input_policy,
                    "host-to-guest-stdin-flush",
                    output,
                    &active,
                    &mut || service_terminal_size(&sink, &mut last_size),
                )?;
                continue;
            }
            StdinReadiness::Readable => {}
        }
        let n = match input.read(&mut buf) {
            Ok(0) => {
                let mut output = Vec::new();
                filter.flush_pending(&mut output);
                let _ = write_host_input_data_to_guest(
                    &sink,
                    &input_policy,
                    "host-to-guest-stdin-eof",
                    output,
                    &active,
                    &mut || service_terminal_size(&sink, &mut last_size),
                );
                match input_policy.stdin_eof_action(stdin_is_tty) {
                    StdinEofAction::Detach => {
                        trace_event_from_env(
                            "host",
                            "detach",
                            "direction=host-to-guest reason=stdin-eof",
                        );
                        let _ = write_to_guest(&sink, Frame::Detach);
                        detach.store(true, Ordering::Release);
                    }
                    StdinEofAction::SendEndOfInput => {
                        trace_event_from_env(
                            "host",
                            "stdin-eof",
                            "direction=host-to-guest reason=stdin-eof action=end-input",
                        );
                        // The guest command reads the managed PTY, not the host's
                        // stdin, so EOF has to arrive as the PTY's own
                        // end-of-input byte for a command that reads stdin to
                        // finish instead of waiting forever.
                        let _ = write_host_input_data_to_guest(
                            &sink,
                            &input_policy,
                            "host-to-guest-stdin-end-of-input",
                            vec![PTY_END_OF_INPUT_BYTE],
                            &active,
                            &mut || service_terminal_size(&sink, &mut last_size),
                        );
                    }
                    StdinEofAction::Nothing => {
                        trace_event_from_env(
                            "host",
                            "stdin-eof",
                            "direction=host-to-guest reason=stdin-eof action=keep-session",
                        );
                    }
                }
                return Ok(());
            }
            Ok(n) => n,
            Err(err) => return Err(err).context("failed to read host terminal stdin"),
        };
        let mut output = Vec::with_capacity(n);
        let detached = filter.push(&buf[..n], &mut output);
        if stdin_is_tty {
            // A terminal pty that hits EOF under a launcher such as `script`
            // hands the reader a NUL byte before EOF; it is not a keystroke and
            // must not be forwarded into the guest terminal (where echo would
            // put it in front of the command's own first line).
            output.retain(|byte| *byte != 0);
        }
        if detached {
            write_host_input_data_to_guest(
                &sink,
                &input_policy,
                "host-to-guest-stdin-detach",
                output,
                &active,
                &mut || service_terminal_size(&sink, &mut last_size),
            )?;
            trace_event_from_env(
                "host",
                "detach",
                "direction=host-to-guest reason=detach-key",
            );
            write_to_guest(&sink, Frame::Detach)?;
            // The guest has been told; the reader stops for it. It must not wait
            // for the pump to answer, because the pump's answer is the greeting
            // it parks for the *next* client (`handle_remote_control_frame`).
            detach.store(true, Ordering::Release);
            return Ok(());
        }
        write_host_input_data_to_guest(
            &sink,
            &input_policy,
            "host-to-guest-stdin",
            output,
            &active,
            &mut || service_terminal_size(&sink, &mut last_size),
        )?;
    }
    Ok(())
}

/// Keep the terminal size served while a data frame waits for room in its lane.
///
/// Called from the proxy's send path, so a resize is produced even when input is
/// backing up: control frames are unbounded and the writer drains them first.
fn service_terminal_size(sink: &InputSink, last_size: &mut Option<TerminalSize>) -> Result<()> {
    if let Some(size) = terminal_size_changed(last_size) {
        trace_event_from_env(
            "host",
            "resize",
            &format!(
                "direction=host-to-guest-waiting rows={} cols={}",
                size.rows, size.cols
            ),
        );
        sink.control(Frame::Resize {
            rows: size.rows,
            cols: size.cols,
        });
    }
    Ok(())
}

fn write_host_input_data_to_guest(
    sink: &InputSink,
    input_policy: &AttachInputPolicy,
    trace_label: &str,
    output: Vec<u8>,
    active: &AtomicBool,
    service: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    let output = input_policy.filter_host_input(output);
    if output.is_empty() {
        return Ok(());
    }
    trace_data_from_env("host", trace_label, &output);
    send_data_waiting(sink, Frame::Data(output), active, service)
}

/// Send a data frame, serving `service` while the lane is full.
///
/// The data lane is bounded, so a stalled session parks this proxy. Without
/// `service` the proxy is head-of-line blocked there: it cannot read its terminal
/// size, so a resize is not merely late, it is never produced - measured in the
/// pressure arm (the guest saw only the attach-time `Resize` while the pipe
/// saturated). Control frames are unbounded, so the service routine can put one
/// in front of the backlog while this frame waits for room.
fn send_data_waiting(
    sink: &InputSink,
    frame: Frame,
    active: &AtomicBool,
    service: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    let mut frame = Some(frame);
    loop {
        // A session that is ending must not wait here: this loop is what the
        // teardown joins, so parking it past the stop flag would hang the exit
        // exactly as the unbounded send once did.
        if !active.load(Ordering::Acquire) {
            return Ok(());
        }
        match sink.data_try(frame.take().expect("frame while waiting"))? {
            Ok(()) => return Ok(()),
            Err(returned) => {
                frame = Some(returned);
                service()?;
                std::thread::sleep(Duration::from_millis(INPUT_PUSH_RETRY_MS));
            }
        }
    }
}

fn strip_focus_input(input: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len());
    let mut remaining = input;
    while !remaining.is_empty() {
        if remaining.starts_with(FOCUS_GAINED_INPUT) || remaining.starts_with(FOCUS_LOST_INPUT) {
            remaining = &remaining[FOCUS_GAINED_INPUT.len()..];
        } else {
            output.push(remaining[0]);
            remaining = &remaining[1..];
        }
    }
    output
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// One writer thread for everything the CLI sends to the guest, so a blocked data
/// write no longer holds the lock that `Resize` and `Detach` need (map
/// `pty-on-console`, ticket 06).
///
/// Two lanes: `control` is unbounded and always drained first, `data` is bounded
/// and is what a stalled socket parks. The counters say what the terminal
/// experienced - the deepest data backlog and the time the writer spent blocked -
/// instead of leaving it implicit.
#[derive(Clone)]
struct InputSink {
    control: mpsc::Sender<Frame>,
    data: mpsc::SyncSender<Frame>,
    /// An owned duplicate keeps the descriptor alive until teardown, so shutdown
    /// cannot race descriptor reuse after the writer exits. Hand-built lane tests
    /// have no socket and use `None`.
    cancel: Option<Arc<UnixStream>>,
    queued: Arc<AtomicUsize>,
    high_water: Arc<AtomicUsize>,
    blocked_micros: Arc<AtomicU64>,
}

impl InputSink {
    /// Start the writer on `stream`'s write half. The caller keeps the handle to
    /// join it once stdin stops feeding.
    fn spawn(stream: UnixStream) -> std::io::Result<(Self, thread::JoinHandle<()>)> {
        let cancel = Arc::new(stream.try_clone()?);
        let (control_tx, control_rx) = mpsc::channel::<Frame>();
        let (data_tx, data_rx) = mpsc::sync_channel::<Frame>(INPUT_DATA_QUEUE_DEPTH);
        let queued = Arc::new(AtomicUsize::new(0));
        let high_water = Arc::new(AtomicUsize::new(0));
        let blocked_micros = Arc::new(AtomicU64::new(0));
        let writer_queued = queued.clone();
        let writer_high_water = high_water.clone();
        let writer_blocked = blocked_micros.clone();
        let mut writer = stream;
        let handle = thread::Builder::new()
            .name("cang-out".into())
            .spawn(move || {
                drain_input_frames(
                    &control_rx,
                    &data_rx,
                    &mut writer,
                    &writer_queued,
                    &writer_high_water,
                    &writer_blocked,
                );
            })
            .expect("spawn input writer");
        Ok((
            Self {
                control: control_tx,
                data: data_tx,
                cancel: Some(cancel),
                queued,
                high_water,
                blocked_micros,
            },
            handle,
        ))
    }

    fn control(&self, frame: Frame) {
        let _ = self.control.send(frame);
    }

    /// Wake a writer already parked in `write(2)`. Dropping the channels only
    /// helps a writer waiting for its next frame; it cannot interrupt the current
    /// socket write.
    fn interrupt_writer(&self) {
        if let Some(stream) = &self.cancel {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Offer a data frame without waiting for room, giving it back when the lane
    /// is full so the caller can serve something else meanwhile.
    fn data_try(&self, frame: Frame) -> Result<std::result::Result<(), Frame>> {
        self.queue_data(frame)
    }

    fn queue_data(&self, frame: Frame) -> Result<std::result::Result<(), Frame>> {
        // Count before the send: the writer may receive and decrement as soon
        // as the frame enters the channel. Counting afterwards can race the
        // writer's decrement and wrap the shared counter in a debug build.
        let depth = self
            .queued
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        match self.data.try_send(frame) {
            Ok(()) => {
                let high = self.high_water.load(Ordering::Relaxed);
                if depth > high {
                    self.high_water.store(depth, Ordering::Relaxed);
                }
                Ok(Ok(()))
            }
            Err(mpsc::TrySendError::Full(frame)) => {
                self.queued.fetch_sub(1, Ordering::Relaxed);
                Ok(Err(frame))
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.queued.fetch_sub(1, Ordering::Relaxed);
                bail!("attach input writer stopped")
            }
        }
    }

    fn report(&self) {
        trace_event_from_env(
            "host",
            "input_writer",
            &format!(
                "data_high_water={} writer_blocked_ms={}",
                self.high_water.load(Ordering::Relaxed),
                self.blocked_micros.load(Ordering::Relaxed) / 1000
            ),
        );
    }
}

/// Drain the two input lanes into `writer`: control first, every time round, so a
/// resize or a detach is never behind a data backlog. Returns when both lanes are
/// closed (stdin stopped) or the writer fails.
fn drain_input_frames<W: Write>(
    control: &mpsc::Receiver<Frame>,
    data: &mpsc::Receiver<Frame>,
    writer: &mut W,
    queued: &AtomicUsize,
    high_water: &AtomicUsize,
    blocked_micros: &AtomicU64,
) {
    loop {
        while let Ok(frame) = control.try_recv() {
            let started = Instant::now();
            if write_frame(writer, &frame).is_err() {
                return;
            }
            let elapsed = started.elapsed();
            if elapsed > Duration::from_micros(500) {
                blocked_micros.fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
            }
        }
        match data.recv_timeout(Duration::from_millis(INPUT_QUEUE_POLL_MS)) {
            Ok(frame) => {
                let started = Instant::now();
                if write_frame(writer, &frame).is_err() {
                    return;
                }
                let elapsed = started.elapsed();
                if elapsed > Duration::from_micros(500) {
                    blocked_micros.fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
                }
                queued.fetch_sub(1, Ordering::Relaxed);
                let depth = queued.load(Ordering::Relaxed);
                if depth > high_water.load(Ordering::Relaxed) {
                    high_water.store(depth, Ordering::Relaxed);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}
fn write_to_guest(sink: &InputSink, frame: Frame) -> Result<()> {
    sink.control(frame);
    Ok(())
}

enum StdinReadiness {
    Readable,
    TimedOut,
}

fn wait_for_stdin(timeout_ms: i32) -> Result<StdinReadiness> {
    let mut pollfd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if rc > 0 {
            return Ok(StdinReadiness::Readable);
        }
        if rc == 0 {
            return Ok(StdinReadiness::TimedOut);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err).context("failed to poll host terminal stdin");
    }
}

fn terminal_size_changed(last_size: &mut Option<TerminalSize>) -> Option<TerminalSize> {
    size_changed(terminal_size(libc::STDIN_FILENO), last_size)
}

fn size_changed(
    current: Option<TerminalSize>,
    last_size: &mut Option<TerminalSize>,
) -> Option<TerminalSize> {
    if current.is_some() && current != *last_size {
        *last_size = current;
        current
    } else {
        None
    }
}

/// How much guest output the attach loop may hold while the host's terminal is
/// not draining, before it stops reading the attach stream.
///
/// The loop used to write every frame straight into the terminal, so a terminal
/// that stopped accepting bytes - a stopped `script`, a tmux pane whose reader
/// was descheduled, a `/paused` consumer - blocked the *reader* with it. Input
/// then queued behind output it was never waiting for. This bound lets the
/// reader absorb a burst (up to this many bytes) and keeps the failure honest
/// when the terminal is hopeless: the bound is reached, the loop blocks, and the
/// profile line records how long it was blocked.
const OUTBOUND_MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;

/// What the outbound writer did, merged into the attach profile at the end.
#[derive(Debug, Default, Clone, Copy)]
pub(in crate::runtime::session) struct OutboundStats {
    pub(in crate::runtime::session) deferred_writes: u64,
    pub(in crate::runtime::session) pending_max_bytes: usize,
    pub(in crate::runtime::session) blocked_total: Duration,
    pub(in crate::runtime::session) blocked_max: Duration,
    pub(in crate::runtime::session) writes: u64,
    pub(in crate::runtime::session) write_total: Duration,
    pub(in crate::runtime::session) write_max: Duration,
    pub(in crate::runtime::session) flushes: u64,
    pub(in crate::runtime::session) flush_total: Duration,
    pub(in crate::runtime::session) flush_max: Duration,
}

enum OutboundMessage {
    Data(Vec<u8>, bool),
    Stop,
}

#[derive(Default)]
struct OutboundState {
    pending: std::collections::VecDeque<OutboundMessage>,
    pending_bytes: usize,
    closed: bool,
    stats: OutboundStats,
}

/// The bounded queue between the attach reader and the terminal writer.
struct OutboundQueue {
    state: Mutex<OutboundState>,
    space: Condvar,
    ready: Condvar,
}

impl OutboundQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(OutboundState::default()),
            space: Condvar::new(),
            ready: Condvar::new(),
        }
    }

    fn push(&self, message: OutboundMessage, byte_count: usize) {
        let mut state = self.state.lock().expect("outbound state lock");
        while !state.closed && state.pending_bytes >= OUTBOUND_MAX_PENDING_BYTES {
            let blocked_since = Instant::now();
            state = self.space.wait(state).expect("outbound state lock");
            state.stats.blocked_total += blocked_since.elapsed();
            state.stats.blocked_max = state.stats.blocked_max.max(blocked_since.elapsed());
        }
        if state.closed {
            return;
        }
        if byte_count > 0 && !state.pending.is_empty() {
            state.stats.deferred_writes += 1;
        }
        state.pending_bytes = state.pending_bytes.saturating_add(byte_count);
        state.stats.pending_max_bytes = state.stats.pending_max_bytes.max(state.pending_bytes);
        state.pending.push_back(message);
        self.ready.notify_one();
    }

    fn next(&self) -> Option<OutboundMessage> {
        let mut state = self.state.lock().expect("outbound state lock");
        loop {
            if let Some(message) = state.pending.pop_front() {
                match &message {
                    OutboundMessage::Data(bytes, _) => {
                        state.pending_bytes = state.pending_bytes.saturating_sub(bytes.len());
                    }
                    OutboundMessage::Stop => {}
                }
                self.space.notify_all();
                return Some(message);
            }
            if state.closed {
                return None;
            }
            state = self.ready.wait(state).expect("outbound state lock");
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().expect("outbound state lock");
        let stop_pending = state
            .pending
            .iter()
            .any(|message| matches!(message, OutboundMessage::Stop));
        if !stop_pending {
            state.pending.push_back(OutboundMessage::Stop);
        }
        state.closed = true;
        drop(state);
        self.ready.notify_all();
        self.space.notify_all();
    }

    fn stats(&self) -> OutboundStats {
        self.state.lock().expect("outbound state lock").stats
    }

    fn pending_bytes(&self) -> usize {
        self.state
            .lock()
            .expect("outbound state lock")
            .pending_bytes
    }
}

/// A `Write` sink that hangs the bytes on the outbound queue instead of in the
/// terminal, so the attach reader never waits on the host's terminal.
pub(in crate::runtime::session) struct QueuedStdout {
    queue: Arc<OutboundQueue>,
}

impl QueuedStdout {
    /// Start the writer thread that owns `sink`.
    ///
    /// The thread is detached from the attach stream's lifetime: it is stopped
    /// by [`QueuedStdout::finish`], which drains what is left and returns the
    /// stats, so a caller can report the terminal's behaviour after the loop.
    fn start<W: Write + Send + 'static>(sink: W) -> std::io::Result<Self> {
        let queue = Arc::new(OutboundQueue::new());
        let writer_queue = queue.clone();
        std::thread::Builder::new()
            .name("cang-attach-out".to_owned())
            .spawn(move || write_outbound(sink, writer_queue))
            .map_err(|err| {
                std::io::Error::other(format!("failed to start attach writer: {err}"))
            })?;
        Ok(Self { queue })
    }

    /// Stop the writer, wait for it to drain, and report what it saw.
    fn finish(&self) -> OutboundStats {
        self.queue.close();
        // Give the writer a bounded moment to drain what it still holds; a
        // terminal that is still not accepting writes must not hold the attach
        // exit hostage.
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline && self.queue.pending_bytes() > 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.queue.stats()
    }
}

fn write_outbound<W: Write>(mut sink: W, queue: Arc<OutboundQueue>) {
    while let Some(message) = queue.next() {
        match message {
            OutboundMessage::Stop => break,
            OutboundMessage::Data(bytes, flush) => {
                // A flush travels as an empty payload: it must not be counted as
                // a terminal write, only as a flush.
                if !bytes.is_empty() {
                    let started = Instant::now();
                    let wrote = sink.write_all(&bytes);
                    let write_elapsed = started.elapsed();
                    {
                        let mut state = queue.state.lock().expect("outbound state lock");
                        state.stats.writes += 1;
                        state.stats.write_total += write_elapsed;
                        state.stats.write_max = state.stats.write_max.max(write_elapsed);
                    }
                    if wrote.is_err() {
                        break;
                    }
                }
                if flush {
                    let started = Instant::now();
                    if sink.flush().is_err() {
                        break;
                    }
                    let flush_elapsed = started.elapsed();
                    let mut state = queue.state.lock().expect("outbound state lock");
                    state.stats.flushes += 1;
                    state.stats.flush_total += flush_elapsed;
                    state.stats.flush_max = state.stats.flush_max.max(flush_elapsed);
                }
            }
        }
    }
}

impl Write for QueuedStdout {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let len = buf.len();
        self.queue
            .push(OutboundMessage::Data(buf.to_vec(), false), len);
        Ok(len)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.queue.push(OutboundMessage::Data(Vec::new(), true), 0);
        Ok(())
    }
}

fn proxy_remote(
    mut stream: UnixStream,
    input_policy: &AttachInputPolicy,
    exit_observer: ExitObserver<'_>,
    detach: &AtomicBool,
    writer: &InputSink,
) -> Result<AttachOutcome> {
    // The terminal is a thread's job, not the reader's: the reader keeps taking
    // frames (and stdin keeps flowing) while this side drains.
    let mut profiler = HostAttachProfiler::from_process_env();
    let mut sink = QueuedStdout::start(std::io::stdout())?;
    let mut source = UnixRemoteFrameReader::new(&mut stream);
    let result = proxy_remote_loop(
        &mut source,
        &mut sink,
        &mut profiler,
        input_policy,
        exit_observer,
        detach,
        Some(writer),
    );
    let stats = sink.finish();
    profiler.merge_outbound(stats);
    let mut stderr = std::io::stderr().lock();
    if let Err(err) = profiler.report_to(&mut stderr) {
        return Err(err).context("failed to write cang attach profile report");
    }
    result
}

/// A detach flag no test sets: the helpers below keep their old shapes for the
/// flows that are not about a client leaving.
#[cfg(test)]
static NOT_DETACHED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
fn proxy_remote_unix_with_profile<W, E>(
    stream: &mut UnixStream,
    stdout: &mut W,
    stderr: &mut E,
    profiler: HostAttachProfiler,
    input_policy: &AttachInputPolicy,
    exit_observer: ExitObserver<'_>,
) -> Result<AttachOutcome>
where
    W: Write,
    E: Write,
{
    proxy_remote_unix_with_profile_and_detach(
        stream,
        stdout,
        stderr,
        profiler,
        input_policy,
        exit_observer,
        &NOT_DETACHED,
    )
}

#[cfg(test)]
fn proxy_remote_unix_with_profile_and_detach<W, E>(
    stream: &mut UnixStream,
    stdout: &mut W,
    stderr: &mut E,
    mut profiler: HostAttachProfiler,
    input_policy: &AttachInputPolicy,
    exit_observer: ExitObserver<'_>,
    detach: &AtomicBool,
) -> Result<AttachOutcome>
where
    W: Write,
    E: Write,
{
    let mut source = UnixRemoteFrameReader::new(stream);
    let result = proxy_remote_loop(
        &mut source,
        stdout,
        &mut profiler,
        input_policy,
        exit_observer,
        detach,
        None,
    );
    let report = profiler.report_to(stderr);
    if let Err(err) = report {
        return Err(err).context("failed to write cang attach profile report");
    }
    result
}

#[cfg(test)]
fn proxy_remote_with_profile<R, W, E>(
    stream: &mut R,
    stdout: &mut W,
    stderr: &mut E,
    mut profiler: HostAttachProfiler,
) -> Result<AttachOutcome>
where
    R: Read,
    W: Write,
    E: Write,
{
    let mut source = BlockingRemoteFrameReader::new(stream);
    let result = proxy_remote_loop(
        &mut source,
        stdout,
        &mut profiler,
        &AttachInputPolicy::default(),
        None,
        &NOT_DETACHED,
        None,
    );
    let report = profiler.report_to(stderr);
    if let Err(err) = report {
        return Err(err).context("failed to write cang attach profile report");
    }
    result
}

fn proxy_remote_loop<S, W>(
    source: &mut S,
    stdout: &mut W,
    profiler: &mut HostAttachProfiler,
    input_policy: &AttachInputPolicy,
    exit_observer: ExitObserver<'_>,
    detach: &AtomicBool,
    writer: Option<&InputSink>,
) -> Result<AttachOutcome>
where
    S: RemoteFrameSource,
    W: Write,
{
    loop {
        // Leaving is this client's own decision: once its stdin has sent the
        // guest a `Detach` there is nothing left to wait for. The session the
        // pump keeps running is not this terminal's any more, and the pump will
        // answer with the greeting it parks for the *next* client - which is not
        // a session end and must not be read as one.
        if detach.load(Ordering::Acquire) {
            trace_event_from_env(
                "host",
                "detach",
                "direction=host-to-guest reason=client-detached",
            );
            return Ok(AttachOutcome::Detached);
        }
        if !source.wait_readable(DETACH_POLL)? {
            continue;
        }
        let frame = source.read_frame(profiler)?;
        match frame {
            Some(Frame::Data(data)) => {
                input_policy.observe_guest_output(&data);
                trace_data_from_env("host", "guest-to-host-stdout", &data);
                let mut batch = StdoutBatch::new();
                batch.push_data(data, profiler);
                loop {
                    if batch.is_full() {
                        batch.flush_to(stdout, profiler)?;
                        break;
                    }
                    match source.try_read_frame(profiler)? {
                        TryRemoteFrame::Frame(Frame::Data(data)) => {
                            input_policy.observe_guest_output(&data);
                            trace_data_from_env("host", "guest-to-host-stdout", &data);
                            if !batch.can_accept(data.len()) {
                                batch.flush_to(stdout, profiler)?;
                            }
                            batch.push_data(data, profiler);
                        }
                        TryRemoteFrame::Frame(frame) => {
                            batch.flush_to(stdout, profiler)?;
                            match handle_remote_control_frame(frame, exit_observer)? {
                                Some(outcome) => return Ok(outcome),
                                None => reattach_idle_pump(writer),
                            }
                            break;
                        }
                        TryRemoteFrame::NotReady => {
                            batch.flush_to(stdout, profiler)?;
                            break;
                        }
                        TryRemoteFrame::Eof => {
                            batch.flush_to(stdout, profiler)?;
                            return Ok(AttachOutcome::Detached);
                        }
                    }
                }
            }
            Some(frame) => match handle_remote_control_frame(frame, exit_observer)? {
                Some(outcome) => return Ok(outcome),
                None => reattach_idle_pump(writer),
            },
            None => return Ok(AttachOutcome::Detached),
        }
    }
}

trait RemoteFrameSource {
    fn read_frame(&mut self, profiler: &mut HostAttachProfiler) -> Result<Option<Frame>>;
    fn try_read_frame(&mut self, profiler: &mut HostAttachProfiler) -> Result<TryRemoteFrame>;
    /// Wait until a frame could be read, or `timeout` passes. `false` means the
    /// wait ended with nothing to read, which is what lets the reader notice a
    /// detach instead of parking on a silent guest.
    fn wait_readable(&mut self, _timeout: Duration) -> Result<bool> {
        Ok(true)
    }
}

enum TryRemoteFrame {
    Frame(Frame),
    NotReady,
    Eof,
}

#[cfg(test)]
struct BlockingRemoteFrameReader<'a, R> {
    stream: &'a mut R,
}

#[cfg(test)]
impl<'a, R> BlockingRemoteFrameReader<'a, R> {
    fn new(stream: &'a mut R) -> Self {
        Self { stream }
    }
}

#[cfg(test)]
impl<R: Read> RemoteFrameSource for BlockingRemoteFrameReader<'_, R> {
    fn read_frame(&mut self, profiler: &mut HostAttachProfiler) -> Result<Option<Frame>> {
        read_profiled_frame(self.stream, profiler)
    }

    fn try_read_frame(&mut self, _profiler: &mut HostAttachProfiler) -> Result<TryRemoteFrame> {
        Ok(TryRemoteFrame::NotReady)
    }
}

struct UnixRemoteFrameReader<'a> {
    stream: &'a mut UnixStream,
    buffer: Vec<u8>,
}

impl<'a> UnixRemoteFrameReader<'a> {
    fn new(stream: &'a mut UnixStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    fn read_frame_blocking(&mut self) -> Result<Option<Frame>> {
        let mut scratch = [0u8; IO_BUF_SIZE];
        loop {
            if let Some(frame) = self.decode_buffered_frame()? {
                return Ok(Some(frame));
            }
            match self.stream.read(&mut scratch) {
                Ok(0) if self.buffer.is_empty() => return Ok(None),
                Ok(0) => bail!("truncated cang attach protocol frame"),
                Ok(n) => self.buffer.extend_from_slice(&scratch[..n]),
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err).context("failed to read cang attach stream"),
            }
        }
    }

    fn try_read_frame_now(&mut self) -> Result<TryRemoteFrame> {
        let mut scratch = [0u8; IO_BUF_SIZE];
        loop {
            if let Some(frame) = self.decode_buffered_frame()? {
                return Ok(TryRemoteFrame::Frame(frame));
            }
            let rc = unsafe {
                libc::recv(
                    self.stream.as_raw_fd(),
                    scratch.as_mut_ptr().cast(),
                    scratch.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if rc > 0 {
                let n = usize::try_from(rc).expect("positive recv result fits usize");
                self.buffer.extend_from_slice(&scratch[..n]);
                continue;
            }
            if rc == 0 {
                if self.buffer.is_empty() {
                    return Ok(TryRemoteFrame::Eof);
                }
                bail!("truncated cang attach protocol frame");
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                ErrorKind::WouldBlock => return Ok(TryRemoteFrame::NotReady),
                ErrorKind::Interrupted => continue,
                _ => return Err(err).context("failed to drain cang attach stream"),
            }
        }
    }

    fn decode_buffered_frame(&mut self) -> Result<Option<Frame>> {
        if self.buffer.len() < FRAME_HEADER_LEN {
            return Ok(None);
        }
        let payload_len = u32::from_be_bytes([
            self.buffer[1],
            self.buffer[2],
            self.buffer[3],
            self.buffer[4],
        ]) as usize;
        if payload_len > MAX_ATTACH_PAYLOAD_LEN {
            bail!("cang attach protocol frame payload exceeds maximum length");
        }
        let frame_len = FRAME_HEADER_LEN + payload_len;
        if self.buffer.len() < frame_len {
            return Ok(None);
        }
        let frame_bytes: Vec<u8> = self.buffer.drain(..frame_len).collect();
        let mut cursor = std::io::Cursor::new(frame_bytes);
        let frame = read_frame(&mut cursor)?
            .ok_or_else(|| anyhow!("buffered frame decoded as clean EOF"))?;
        Ok(Some(frame))
    }
}

impl RemoteFrameSource for UnixRemoteFrameReader<'_> {
    fn read_frame(&mut self, profiler: &mut HostAttachProfiler) -> Result<Option<Frame>> {
        if profiler.is_enabled() {
            let started = Instant::now();
            let frame = self.read_frame_blocking();
            profiler.record_frame_read(started.elapsed());
            frame
        } else {
            self.read_frame_blocking()
        }
    }

    fn try_read_frame(&mut self, profiler: &mut HostAttachProfiler) -> Result<TryRemoteFrame> {
        if profiler.is_enabled() {
            let started = Instant::now();
            let frame = self.try_read_frame_now();
            if matches!(
                frame,
                Ok(TryRemoteFrame::Frame(_)) | Ok(TryRemoteFrame::Eof)
            ) {
                profiler.record_frame_read(started.elapsed());
            }
            frame
        } else {
            self.try_read_frame_now()
        }
    }

    fn wait_readable(&mut self, timeout: Duration) -> Result<bool> {
        // A whole frame may already be buffered from the batcher's last read.
        if !self.buffer.is_empty() {
            return Ok(true);
        }
        Ok(matches!(
            wait_for_remote_frame(self.stream.as_raw_fd(), timeout)?,
            RemoteReadiness::Readable
        ))
    }
}

fn read_profiled_frame<R: Read>(
    stream: &mut R,
    profiler: &mut HostAttachProfiler,
) -> Result<Option<Frame>> {
    if profiler.is_enabled() {
        let started = Instant::now();
        let frame = read_frame(stream);
        profiler.record_frame_read(started.elapsed());
        frame
    } else {
        read_frame(stream)
    }
}

struct StdoutBatch {
    bytes: Vec<u8>,
    frames: usize,
}

impl StdoutBatch {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            frames: 0,
        }
    }

    fn can_accept(&self, byte_count: usize) -> bool {
        self.frames == 0
            || (self.frames < HOST_OUTPUT_BATCH_MAX_FRAMES
                && self.bytes.len().saturating_add(byte_count) <= HOST_OUTPUT_BATCH_MAX_BYTES)
    }

    fn is_full(&self) -> bool {
        self.frames >= HOST_OUTPUT_BATCH_MAX_FRAMES
            || self.bytes.len() >= HOST_OUTPUT_BATCH_MAX_BYTES
    }

    fn push_data(&mut self, data: Vec<u8>, profiler: &mut HostAttachProfiler) {
        profiler.record_data_frame(data.len());
        self.frames += 1;
        self.bytes.extend(data);
    }

    fn flush_to<W: Write>(
        &mut self,
        stdout: &mut W,
        profiler: &mut HostAttachProfiler,
    ) -> Result<()> {
        if self.bytes.is_empty() {
            return Ok(());
        }
        let byte_count = self.bytes.len();
        let frame_count = self.frames;
        if profiler.is_enabled() {
            let started = Instant::now();
            stdout.write_all(&self.bytes)?;
            profiler.record_stdout_write(started.elapsed());
            let started = Instant::now();
            stdout.flush()?;
            profiler.record_stdout_flush(started.elapsed());
        } else {
            stdout.write_all(&self.bytes)?;
            stdout.flush()?;
        }
        profiler.record_stdout_batch(frame_count, byte_count);
        self.bytes.clear();
        self.frames = 0;
        Ok(())
    }
}

/// What a control frame decided about this session.
///
/// `None` means the frame said nothing about it ending - see `Frame::Hello`.
fn handle_remote_control_frame(
    frame: Frame,
    exit_observer: ExitObserver<'_>,
) -> Result<Option<AttachOutcome>> {
    let outcome = match frame {
        Frame::Exit { code } => {
            observe_exit(exit_observer, code)?;
            AttachOutcome::Exited(code)
        }
        Frame::Detach => AttachOutcome::Detached,
        // The pump greets a client only while it has no session to serve, and it
        // parks a fresh `Hello` per return to idle - so one of those reaches a
        // client that was still attached when the pump left its session. That is
        // not a session end, but it is not nothing either: the caller re-attaches
        // for it (`reattach_idle_pump`), because a client that stays attached to an
        // idle pump waits for frames nothing will send. (It used to be ignored here,
        // which is the silent freeze `cang attach --force` was the only escape from;
        // before that it was an error, so `ctrl-\ ctrl-\` failed the launch with
        // `unexpected cang attach frame from guest: Hello { version: 1 }`.)
        Frame::Hello { version } => {
            trace_event_from_env(
                "host",
                "hello",
                &format!("direction=guest-to-host-stdout version={version}"),
            );
            return Ok(None);
        }
        Frame::Busy => bail!("cang task already has an attached client"),
        Frame::Error(message) => bail!("cang attach failed: {message}"),
        frame => bail!("unexpected cang attach frame from guest: {frame:?}"),
    };
    Ok(Some(outcome))
}

/// Say the session is still wanted, when the pump greets us mid-session.
///
/// A `Hello` on an attached stream means the pump has no session to serve: it
/// parks one on every return to idle, and every way a session can end under this
/// client - a detach queued for it by the relay, a takeover, the client being
/// judged gone and replaced - leaves exactly this frame on the wire. Ignoring it
/// is a freeze with no owner: the socket stays open, the pump sits idle, and
/// nothing is ever sent again, so the only escape used to be a human running
/// `cang attach --force` from a second terminal. Answering costs one control
/// frame; the pump's idle handshake then serves this client again, and the
/// repaint it performs on attach restores the screen.
///
/// The size goes first: a re-attached session starts from the PTY's own winsize,
/// and would otherwise sit at whatever the first attach happened to set.
fn reattach_idle_pump(writer: Option<&InputSink>) {
    let Some(writer) = writer else {
        // No input lane (a proxy with no terminal): the greeting keeps its old
        // meaning, "not a session end", and nothing can be re-sent.
        return;
    };
    if let Some(size) = terminal_size(libc::STDIN_FILENO) {
        trace_event_from_env(
            "host",
            "resize",
            &format!(
                "direction=host-to-guest-reattach rows={} cols={}",
                size.rows, size.cols
            ),
        );
        let _ = write_to_guest(
            writer,
            Frame::Resize {
                rows: size.rows,
                cols: size.cols,
            },
        );
    }
    trace_event_from_env(
        "host",
        "reattach",
        "direction=host-to-guest reason=pump-idle",
    );
    let _ = write_to_guest(writer, Frame::Attach);
}

fn proxy_remote_until_daemon_idle<W: Write>(
    stream: &mut UnixStream,
    writer: &InputSink,
    stdout: &mut W,
    startup_timeout: Duration,
    idle_timeout: Duration,
    options: AttachProxyOptions<'_>,
) -> Result<AttachOutcome> {
    let mut stderr = std::io::stderr().lock();
    proxy_remote_until_daemon_idle_with_profile(
        stream,
        writer,
        stdout,
        &mut stderr,
        DaemonIdleTimeouts {
            startup: startup_timeout,
            idle: idle_timeout,
        },
        HostAttachProfiler::from_process_env(),
        options,
    )
}

#[derive(Debug, Clone, Copy)]
struct DaemonIdleTimeouts {
    startup: Duration,
    idle: Duration,
}

fn proxy_remote_until_daemon_idle_with_profile<W: Write, E: Write>(
    stream: &mut UnixStream,
    writer: &InputSink,
    stdout: &mut W,
    stderr: &mut E,
    timeouts: DaemonIdleTimeouts,
    mut profiler: HostAttachProfiler,
    options: AttachProxyOptions<'_>,
) -> Result<AttachOutcome> {
    let result = proxy_remote_until_daemon_idle_loop(
        stream,
        writer,
        stdout,
        timeouts,
        &mut profiler,
        options,
    );
    let report = profiler.report_to(stderr);
    if let Err(err) = report {
        return Err(err).context("failed to write cang attach profile report");
    }
    result
}

fn proxy_remote_until_daemon_idle_loop<W: Write>(
    stream: &mut UnixStream,
    writer: &InputSink,
    stdout: &mut W,
    timeouts: DaemonIdleTimeouts,
    profiler: &mut HostAttachProfiler,
    options: AttachProxyOptions<'_>,
) -> Result<AttachOutcome> {
    let startup_deadline = Instant::now() + timeouts.startup;
    let mut saw_output = false;
    loop {
        // A detach during the bootstrap is the same decision as anywhere else.
        if options.detach.load(Ordering::Acquire) {
            return Ok(AttachOutcome::Detached);
        }
        let timeout = if saw_output {
            timeouts.idle
        } else {
            startup_deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_default()
        };
        match wait_for_remote_frame(stream.as_raw_fd(), timeout)? {
            RemoteReadiness::TimedOut if saw_output => {
                write_to_guest(writer, Frame::Detach)?;
                return Ok(AttachOutcome::Detached);
            }
            RemoteReadiness::TimedOut => {
                bail!(
                    "timed out waiting for initial output from cang --daemon bootstrap before detach"
                );
            }
            RemoteReadiness::Readable => {}
        }
        let frame = read_profiled_frame(stream, profiler)?;
        match frame {
            Some(Frame::Data(data)) => {
                options.input_policy.observe_guest_output(&data);
                trace_data_from_env("host", "guest-to-host-stdout", &data);
                let mut batch = StdoutBatch::new();
                batch.push_data(data, profiler);
                batch.flush_to(stdout, profiler)?;
                saw_output = true;
            }
            Some(Frame::Exit { code }) => {
                observe_exit(options.exit_observer, code)?;
                return Ok(AttachOutcome::Exited(code));
            }
            Some(Frame::Detach) | None => return Ok(AttachOutcome::Detached),
            // The greeting the pump parks per return to idle is not a session
            // end; the idle timeout below is what ends the bootstrap attach.
            Some(Frame::Hello { version }) => {
                trace_event_from_env(
                    "host",
                    "hello",
                    &format!("direction=guest-to-host-stdout version={version}"),
                );
            }
            Some(Frame::Busy) => bail!("cang task already has an attached client"),
            Some(Frame::Error(message)) => bail!("cang attach failed: {message}"),
            Some(frame) => bail!("unexpected cang attach frame from guest: {frame:?}"),
        }
    }
}

enum RemoteReadiness {
    Readable,
    TimedOut,
}

fn wait_for_remote_frame(fd: i32, timeout: Duration) -> Result<RemoteReadiness> {
    let timeout_ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if rc > 0 {
            return Ok(RemoteReadiness::Readable);
        }
        if rc == 0 {
            return Ok(RemoteReadiness::TimedOut);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err).context("failed to poll cang attach stream");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TerminalSize {
    rows: u16,
    cols: u16,
}

fn terminal_size(fd: i32) -> Option<TerminalSize> {
    let mut winsize = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut winsize) };
    if rc == 0 && winsize.ws_row > 0 && winsize.ws_col > 0 {
        Some(TerminalSize {
            rows: winsize.ws_row,
            cols: winsize.ws_col,
        })
    } else {
        None
    }
}

#[derive(Debug)]
struct RawTerminalMode {
    fd: i32,
    output_fd: i32,
    original: libc::termios,
    active: bool,
}

impl RawTerminalMode {
    fn enter(fd: i32) -> Result<Option<Self>> {
        if !is_tty(fd) {
            return Ok(None);
        }
        let mut original = unsafe { std::mem::zeroed::<libc::termios>() };
        if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
            return Err(std::io::Error::last_os_error()).context("failed to read terminal mode");
        }
        let mut raw = original;
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to enter raw terminal mode");
        }
        Ok(Some(Self {
            fd,
            output_fd: libc::STDOUT_FILENO,
            original,
            active: true,
        }))
    }

    fn restore_now(&mut self) {
        if self.active {
            let terminal_reset =
                b"\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1049l";
            let _ = unsafe {
                libc::write(
                    self.output_fd,
                    terminal_reset.as_ptr().cast(),
                    terminal_reset.len(),
                )
            };
            let _ = unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.original) };
            self.active = false;
        }
    }
}

impl Drop for RawTerminalMode {
    fn drop(&mut self) {
        self.restore_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cang_attach_protocol::{DETACH_PREFIX_BYTE, DETACH_SUFFIX_BYTE};
    use std::os::fd::FromRawFd;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    #[test]
    fn default_attach_input_policy_preserves_focus_reports() {
        let input = b"a\x1b[Ib\x1b[Oc".to_vec();

        let output = AttachInputPolicy::default().filter_host_input(input.clone());

        assert_eq!(output, input);
    }

    #[test]
    fn attach_input_policy_suppresses_exact_focus_reports() {
        let policy = AttachInputPolicy::new(true, false);

        let output = policy.filter_host_input(b"a\x1b[Ib\x1b[Oc".to_vec());

        assert_eq!(output, b"abc");
    }

    #[test]
    fn attach_input_policy_preserves_non_focus_escape_input() {
        let policy = AttachInputPolicy::new(true, false);
        let input = b"\x1b[0n\x1b[?62;22;52c\x1b[74;1R\x1b\x1b[".to_vec();

        let output = policy.filter_host_input(input.clone());

        assert_eq!(output, input);
    }

    #[test]
    fn attach_input_policy_preserves_mixed_non_focus_order() {
        let policy = AttachInputPolicy::new(true, false);

        let output = policy.filter_host_input(b"pre\x1b[0n\x1b[Imid\x1b[74;1R\x1b[Opost".to_vec());

        assert_eq!(output, b"pre\x1b[0nmid\x1b[74;1Rpost");
    }

    #[test]
    fn focus_report_guard_suppresses_focus_reports_after_focus_enable_output() {
        let policy = AttachInputPolicy::new(false, true);
        let now = Instant::now();

        policy.observe_guest_output_at(b"\x1b[?1004h", now);
        let output = policy.filter_host_input_at(b"\x1b[I\x1b[O".to_vec(), now);

        assert!(output.is_empty());
    }

    #[test]
    fn focus_report_guard_clears_after_forwarding_non_focus_input() {
        let policy = AttachInputPolicy::new(false, true);
        let now = Instant::now();

        policy.observe_guest_output_at(b"\x1b[?1004h", now);
        let first = policy.filter_host_input_at(b"\x1b[Ia".to_vec(), now);
        let second = policy.filter_host_input_at(b"\x1b[O".to_vec(), now);

        assert_eq!(first, b"a");
        assert_eq!(second, b"\x1b[O");
    }

    #[test]
    fn focus_report_guard_clears_within_same_input_batch() {
        let policy = AttachInputPolicy::new(false, true);
        let now = Instant::now();

        policy.observe_guest_output_at(b"\x1b[?1004h", now);
        let output = policy.filter_host_input_at(b"\x1b[Ia\x1b[Ob".to_vec(), now);

        assert_eq!(output, b"a\x1b[Ob");
    }

    #[test]
    fn focus_report_guard_preserves_batch_when_non_focus_precedes_focus() {
        let policy = AttachInputPolicy::new(false, true);
        let now = Instant::now();

        policy.observe_guest_output_at(b"\x1b[?1004h", now);
        let output = policy.filter_host_input_at(b"a\x1b[I".to_vec(), now);

        assert_eq!(output, b"a\x1b[I");
    }

    #[test]
    fn focus_report_guard_expires_after_bounded_window() {
        let policy = AttachInputPolicy::new(false, true);
        let now = Instant::now();

        policy.observe_guest_output_at(b"\x1b[?1004h", now);
        let output = policy.filter_host_input_at(
            b"\x1b[I".to_vec(),
            now + FOCUS_REPORT_GUARD_WINDOW + Duration::from_millis(1),
        );

        assert_eq!(output, b"\x1b[I");
    }

    #[test]
    fn focus_report_guard_restarts_after_reasserted_focus_enable_output() {
        let policy = AttachInputPolicy::new(false, true);
        let now = Instant::now();

        policy.observe_guest_output_at(b"\x1b[?1004h", now);
        policy.observe_guest_output_at(b"\x1b[?1004h", now + Duration::from_millis(600));
        let output = policy.filter_host_input_at(b"\x1b[I".to_vec(), now + Duration::from_secs(1));

        assert!(output.is_empty());
    }

    #[test]
    fn focus_report_guard_detects_focus_enable_split_across_output_chunks() {
        let policy = AttachInputPolicy::new(false, true);
        let now = Instant::now();

        policy.observe_guest_output_at(b"\x1b[?", now);
        assert_eq!(
            policy.filter_host_input_at(b"\x1b[I".to_vec(), now),
            b"\x1b[I"
        );
        policy.observe_guest_output_at(b"1004h", now);

        assert!(
            policy
                .filter_host_input_at(b"\x1b[I".to_vec(), now)
                .is_empty()
        );
    }

    #[test]
    fn no_focus_input_takes_precedence_over_focus_report_guard_timeout() {
        let policy = AttachInputPolicy::new(true, true);
        let now = Instant::now();

        policy.observe_guest_output_at(b"\x1b[?1004h", now);
        let output = policy.filter_host_input_at(
            b"a\x1b[Ib\x1b[Oc".to_vec(),
            now + FOCUS_REPORT_GUARD_WINDOW + Duration::from_millis(1),
        );

        assert_eq!(output, b"abc");
    }

    #[test]
    fn attach_outcome_messages_are_user_visible() {
        assert_eq!(AttachOutcome::Detached.message(), "cang: detached\n");
        assert_eq!(
            AttachOutcome::Exited(3).message(),
            "cang: session exited with status 3\n"
        );
    }

    #[test]
    fn raw_terminal_restore_now_disables_mouse_tracking_and_disarms_drop_fallback() {
        let mut pipe_fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        let mut raw = RawTerminalMode {
            fd: -1,
            output_fd: pipe_fds[1],
            original: unsafe { std::mem::zeroed() },
            active: true,
        };

        raw.restore_now();
        raw.restore_now();
        unsafe { libc::close(pipe_fds[1]) };
        let mut output = Vec::new();
        unsafe { std::fs::File::from_raw_fd(pipe_fds[0]) }
            .read_to_end(&mut output)
            .unwrap();

        assert_eq!(
            output,
            b"\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1049l"
        );
        assert!(!raw.active);
    }

    #[test]
    fn detach_filter_passes_normal_bytes_until_escape() {
        let mut filter = DetachFilter::default();
        let mut output = Vec::new();
        assert!(!filter.push(b"abc", &mut output));
        assert_eq!(output, b"abc");
        assert!(filter.push(
            &[b'd', DETACH_PREFIX_BYTE, DETACH_SUFFIX_BYTE, b'e'],
            &mut output
        ));
        assert_eq!(output, b"abcd");
    }

    #[test]
    fn terminal_size_changed_reports_only_real_changes() {
        let mut previous = Some(TerminalSize { rows: 24, cols: 80 });
        assert_eq!(
            size_changed(Some(TerminalSize { rows: 24, cols: 80 }), &mut previous),
            None
        );
        assert_eq!(previous, Some(TerminalSize { rows: 24, cols: 80 }));
        let changed = Some(TerminalSize {
            rows: 40,
            cols: 120,
        });
        assert_eq!(size_changed(changed, &mut previous), changed);
        assert_eq!(previous, changed);
    }

    #[test]
    fn post_ready_connect_policy_is_tiny_and_distinct_from_reconnect() {
        let post_ready = ConnectPolicy::post_ready();
        let reconnect = ConnectPolicy::reconnect();

        assert!(post_ready.timeout <= Duration::from_millis(250));
        assert!(post_ready.retry <= Duration::from_millis(25));
        assert!(post_ready.timeout < reconnect.timeout);
        assert!(post_ready.retry < reconnect.retry);
    }

    #[test]
    fn post_ready_attach_retries_socket_close_before_handshake() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("attach.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            // The relay dies after the client announced itself: the client wrote its
            // preamble into a socket that then closed.
            take_relay_preamble(&mut first, cang_attach_protocol::RELAY_PREAMBLE_ATTACH);
            drop(first);

            let (mut client, _) = listener.accept().unwrap();
            take_relay_preamble(&mut client, cang_attach_protocol::RELAY_PREAMBLE_ATTACH);
            write_frame(
                &mut client,
                &Frame::Hello {
                    version: PROTOCOL_VERSION,
                },
            )
            .unwrap();
            assert_eq!(read_frame(&mut client).unwrap(), Some(Frame::Attach));
            write_frame(&mut client, &Frame::Exit { code: 7 }).unwrap();
        });

        let outcome =
            attach_to_ready_socket_with_input_policy(&socket, false, test_attach_policy()).unwrap();

        assert_eq!(outcome, AttachOutcome::Exited(7));
        server.join().unwrap();
    }

    #[test]
    fn initial_attach_frames_send_resize_before_command_start_signal() {
        let mut bytes = Vec::new();
        write_initial_attach_frames(
            &mut bytes,
            Some(TerminalSize {
                rows: 30,
                cols: 100,
            }),
        )
        .unwrap();
        let mut cursor = std::io::Cursor::new(bytes);

        assert_eq!(
            read_frame(&mut cursor).unwrap(),
            Some(Frame::Resize {
                rows: 30,
                cols: 100
            })
        );
        assert_eq!(read_frame(&mut cursor).unwrap(), Some(Frame::Attach));
    }

    #[test]
    fn initial_attach_frames_send_attach_when_resize_unknown() {
        let mut bytes = Vec::new();
        write_initial_attach_frames(&mut bytes, None).unwrap();
        let mut cursor = std::io::Cursor::new(bytes);

        assert_eq!(read_frame(&mut cursor).unwrap(), Some(Frame::Attach));
    }

    #[test]
    fn daemon_bootstrap_requires_tty_fds() {
        let file = tempfile::tempfile().unwrap();

        assert!(!daemon_bootstrap_tty_available(
            file.as_raw_fd(),
            file.as_raw_fd()
        ));
    }

    #[test]
    fn stopping_the_attach_inputs_does_not_wait_for_the_terminal_to_close() {
        // The proxy parks in `poll` until the flag says stop; without that flag
        // the join waits for the terminal itself to close, which is how a
        // finished session kept the CLI alive for minutes.
        let active = Arc::new(AtomicBool::new(true));
        let proxy_flag = active.clone();
        let stdin_thread = thread::Builder::new()
            .name("test-stdin".into())
            .spawn(move || {
                while proxy_flag.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            })
            .expect("spawn proxy stand-in");
        let (stream, _peer) = UnixStream::pair().expect("pair");
        let (writer, writer_thread) = InputSink::spawn(stream).expect("input sink");

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let teardown_flag = active.clone();
        thread::spawn(move || {
            stop_attach_inputs(&teardown_flag, stdin_thread, writer, writer_thread);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("teardown of the input side must not wait for the terminal to close");
    }

    #[test]
    fn daemon_tty_failure_closes_without_sending_attach() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let server_thread = thread::spawn(move || {
            assert_eq!(read_frame(&mut server).unwrap(), None);
        });

        let err = attach_stream_after_hello_daemon_with_tty_check(
            client,
            AttachInputPolicy::default(),
            None,
            || false,
        )
        .expect_err("daemon attach should fail when TTY bootstrap is unavailable");

        assert!(
            format!("{err:#}").contains("requires stdin and stdout"),
            "unexpected error: {err:#}"
        );
        server_thread.join().unwrap();
    }

    #[test]
    fn daemon_remote_proxy_detaches_after_first_output_idle() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let (writer, _writer_thread) = InputSink::spawn(client.try_clone().unwrap()).unwrap();
        let server_thread = thread::spawn(move || {
            write_frame(&mut server, &Frame::Data(b"fish> ".to_vec())).unwrap();
            assert_eq!(read_frame(&mut server).unwrap(), Some(Frame::Detach));
        });
        let mut output = Vec::new();

        let outcome = proxy_remote_until_daemon_idle(
            &mut client,
            &writer,
            &mut output,
            Duration::from_secs(1),
            Duration::from_millis(20),
            AttachProxyOptions {
                input_policy: &AttachInputPolicy::default(),
                exit_observer: None,
                detach: &NOT_DETACHED,
            },
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Detached);
        assert_eq!(output, b"fish> ");
        server_thread.join().unwrap();
    }

    #[test]
    fn daemon_remote_proxy_observes_focus_enable_for_report_guard() {
        let policy = AttachInputPolicy::new(false, true);
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let (writer, _writer_thread) = InputSink::spawn(client.try_clone().unwrap()).unwrap();
        let server_thread = thread::spawn(move || {
            write_frame(&mut server, &Frame::Data(b"\x1b[?1004h".to_vec())).unwrap();
            assert_eq!(read_frame(&mut server).unwrap(), Some(Frame::Detach));
        });
        let mut output = Vec::new();

        let outcome = proxy_remote_until_daemon_idle(
            &mut client,
            &writer,
            &mut output,
            Duration::from_secs(1),
            Duration::from_millis(20),
            AttachProxyOptions {
                input_policy: &policy,
                exit_observer: None,
                detach: &NOT_DETACHED,
            },
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Detached);
        assert_eq!(output, b"\x1b[?1004h");
        assert!(policy.filter_host_input(b"\x1b[I".to_vec()).is_empty());
        server_thread.join().unwrap();
    }

    #[test]
    fn daemon_remote_proxy_returns_exit_before_idle_detach() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let (writer, _writer_thread) = InputSink::spawn(client.try_clone().unwrap()).unwrap();
        let server_thread = thread::spawn(move || {
            write_frame(&mut server, &Frame::Data(b"booting".to_vec())).unwrap();
            write_frame(&mut server, &Frame::Exit { code: 9 }).unwrap();
        });
        let mut output = Vec::new();

        let outcome = proxy_remote_until_daemon_idle(
            &mut client,
            &writer,
            &mut output,
            Duration::from_secs(1),
            Duration::from_millis(200),
            AttachProxyOptions {
                input_policy: &AttachInputPolicy::default(),
                exit_observer: None,
                detach: &NOT_DETACHED,
            },
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Exited(9));
        assert_eq!(output, b"booting");
        server_thread.join().unwrap();
    }

    #[test]
    fn daemon_remote_proxy_times_out_without_initial_output() {
        let (mut client, _server) = UnixStream::pair().unwrap();
        let (writer, _writer_thread) = InputSink::spawn(client.try_clone().unwrap()).unwrap();
        let mut output = Vec::new();

        let err = proxy_remote_until_daemon_idle(
            &mut client,
            &writer,
            &mut output,
            Duration::from_millis(20),
            Duration::from_millis(20),
            AttachProxyOptions {
                input_policy: &AttachInputPolicy::default(),
                exit_observer: None,
                detach: &NOT_DETACHED,
            },
        )
        .expect_err("daemon bootstrap should require initial output before detach");

        assert!(
            format!("{err:#}").contains("timed out waiting for initial output"),
            "unexpected error: {err:#}"
        );
        assert!(output.is_empty());
    }

    #[test]
    fn post_ready_attach_retries_transient_busy_from_readiness_probe_teardown() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("attach.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            take_relay_preamble(&mut first, cang_attach_protocol::RELAY_PREAMBLE_ATTACH);
            write_frame(&mut first, &Frame::Busy).unwrap();

            let (mut client, _) = listener.accept().unwrap();
            take_relay_preamble(&mut client, cang_attach_protocol::RELAY_PREAMBLE_ATTACH);
            write_frame(
                &mut client,
                &Frame::Hello {
                    version: PROTOCOL_VERSION,
                },
            )
            .unwrap();
            assert_eq!(read_frame(&mut client).unwrap(), Some(Frame::Attach));
            write_frame(&mut client, &Frame::Exit { code: 0 }).unwrap();
        });

        let outcome =
            attach_to_ready_socket_with_input_policy(&socket, false, test_attach_policy()).unwrap();

        assert_eq!(outcome, AttachOutcome::Exited(0));
        server.join().unwrap();
    }

    #[test]
    fn forced_attach_takes_the_session_over_from_a_busy_guest() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("attach.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            take_relay_preamble(&mut client, cang_attach_protocol::RELAY_PREAMBLE_FORCE);
            write_frame(&mut client, &Frame::Busy).unwrap();
            assert_eq!(read_frame(&mut client).unwrap(), Some(Frame::ForceAttach));
            write_frame(
                &mut client,
                &Frame::Hello {
                    version: PROTOCOL_VERSION,
                },
            )
            .unwrap();
            assert_eq!(read_frame(&mut client).unwrap(), Some(Frame::Attach));
            write_frame(&mut client, &Frame::Exit { code: 0 }).unwrap();
        });

        let outcome = attach_to_socket_under_test(&socket, true).unwrap();

        assert_eq!(outcome, AttachOutcome::Exited(0));
        server.join().unwrap();
    }

    /// The policy these tests attach with.
    ///
    /// The harness's own stdin is at EOF, and the interactive default reads that
    /// as "the caller's terminal is gone, detach now" - which can win the race
    /// against the exit frame under test. The launcher policy keeps the session
    /// and hands the guest PTY the end-of-input byte, so the frames decide.
    fn test_attach_policy() -> AttachInputPolicy {
        AttachInputPolicy::default().end_session_input_on_stdin_eof()
    }

    /// Attach through the relay, with the policy above.
    fn attach_to_socket_under_test(socket: &Path, force: bool) -> Result<AttachOutcome> {
        let stream = connect_with_retry(socket, ConnectPolicy::reconnect())?;
        attach_stream_with_policy(stream, force, true, test_attach_policy())
    }

    /// Consume the client's preamble the way the relay does.
    ///
    /// Every session socket is a relay now, so a fake server in these tests must
    /// read (and can assert on) the one byte the CLI sends before the frames.
    fn take_relay_preamble(client: &mut UnixStream, expected: u8) {
        let mut byte = [0u8; 1];
        std::io::Read::read_exact(client, &mut byte).expect("preamble");
        assert_eq!(byte[0], expected, "the client announces itself first");
    }

    #[test]
    fn busy_guest_refuses_attach_without_force() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("attach.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            take_relay_preamble(&mut client, cang_attach_protocol::RELAY_PREAMBLE_ATTACH);
            write_frame(&mut client, &Frame::Busy).unwrap();
        });

        let err = attach_to_socket_with_policy(&socket, false, AttachInputPolicy::default())
            .expect_err("busy session must refuse attach");

        assert!(
            format!("{err:#}").contains("already has an attached client"),
            "unexpected error: {err:#}"
        );
        server.join().unwrap();
    }

    #[test]
    fn forced_attach_reports_a_refused_takeover() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("attach.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            take_relay_preamble(&mut client, cang_attach_protocol::RELAY_PREAMBLE_FORCE);
            write_frame(&mut client, &Frame::Busy).unwrap();
            assert_eq!(read_frame(&mut client).unwrap(), Some(Frame::ForceAttach));
        });

        let err = attach_to_socket_with_policy(&socket, true, AttachInputPolicy::default())
            .expect_err("refused takeover must fail");

        assert!(
            format!("{err:#}").contains("did not release its attached client"),
            "unexpected error: {err:#}"
        );
        server.join().unwrap();
    }

    #[test]
    fn proxy_remote_records_exit_before_returning_exited_outcome() {
        let mut stream = Vec::new();
        write_frame(&mut stream, &Frame::Exit { code: 130 }).unwrap();
        let mut stream = std::io::Cursor::new(stream);
        let mut stdout = Vec::new();
        let mut profiler = HostAttachProfiler::new(false);
        let observed = std::cell::Cell::new(None);
        let observer = |code| {
            observed.set(Some(code));
            Ok(())
        };

        let outcome = proxy_remote_loop(
            &mut BlockingRemoteFrameReader::new(&mut stream),
            &mut stdout,
            &mut profiler,
            &AttachInputPolicy::default(),
            Some(&observer),
            &NOT_DETACHED,
            None,
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Exited(130));
        assert_eq!(observed.get(), Some(130));
        assert!(stdout.is_empty());
    }

    /// A greeting mid-session is the pump saying "I have no session for you".
    ///
    /// Ignoring it leaves the client attached to an idle pump: the socket stays
    /// open and nothing is ever sent again, which is the freeze `cang attach
    /// --force` was the only escape from. The client must answer with `Attach`
    /// and keep serving whatever frames follow.
    #[test]
    fn a_mid_session_greeting_re_attaches_instead_of_ending_the_session() {
        let (client, mut server) = UnixStream::pair().expect("pair");
        // A re-attach that never comes must fail this test rather than park it.
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let (writer, _writer_thread) = InputSink::spawn(client).expect("input sink");

        let mut remote = Vec::new();
        write_frame(&mut remote, &Frame::Data(b"first".to_vec())).unwrap();
        write_frame(
            &mut remote,
            &Frame::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        write_frame(&mut remote, &Frame::Data(b"second".to_vec())).unwrap();
        let mut cursor = std::io::Cursor::new(remote);
        let mut stdout = Vec::new();
        let mut profiler = HostAttachProfiler::new(false);

        let outcome = proxy_remote_loop(
            &mut BlockingRemoteFrameReader::new(&mut cursor),
            &mut stdout,
            &mut profiler,
            &AttachInputPolicy::default(),
            None,
            &NOT_DETACHED,
            Some(&writer),
        )
        .unwrap();

        assert_eq!(
            outcome,
            AttachOutcome::Detached,
            "the stream's end is what ends the session"
        );
        assert_eq!(
            stdout, b"firstsecond",
            "frames after the greeting are still served"
        );
        // The re-attach itself: at most a `Resize` (only when this test's stdin is
        // a terminal) and then exactly one `Attach`. A second greeting would be a
        // second re-attach, and this stream has only one.
        loop {
            let frame = match read_frame(&mut server) {
                Ok(frame) => frame,
                Err(err) => panic!("no re-attach frame reached the guest: {err:#}"),
            };
            match frame {
                Some(Frame::Resize { .. }) => continue,
                Some(Frame::Attach) => break,
                other => panic!("unexpected frame before the re-attach: {other:?}"),
            }
        }
    }

    #[test]
    fn attach_profile_proxy_preserves_stdout_and_reports_to_stderr() {
        let mut stream = Vec::new();
        write_frame(&mut stream, &Frame::Data(b"hello".to_vec())).unwrap();
        write_frame(&mut stream, &Frame::Detach).unwrap();
        let mut stream = std::io::Cursor::new(stream);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let outcome = proxy_remote_with_profile(
            &mut stream,
            &mut stdout,
            &mut stderr,
            HostAttachProfiler::new(true),
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Detached);
        assert_eq!(stdout, b"hello");
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(stderr.starts_with("cang attach profile role=host "));
        assert!(stderr.contains("frames=1"));
        assert!(stderr.contains("bytes=5"));
        assert!(stderr.contains("frame_max_bytes=5"));
        assert!(stderr.contains("frame_avg_bytes=5"));
        assert!(stderr.contains("stdout_batches=1"));
        assert!(stderr.contains("stdout_batch_frames_max=1"));
        assert!(stderr.contains("stdout_batch_bytes_max=5"));
        assert!(stderr.contains("stdout_batch_frames_avg=1"));
        assert!(stderr.contains("stdout_write_count=1"));
        assert!(stderr.contains("stdout_write_total_us="));
        assert!(stderr.contains("stdout_flush_count=1"));
        assert!(stderr.contains("stdout_flush_total_us="));
    }

    #[derive(Default)]
    struct CountingWriter {
        bytes: Vec<u8>,
        writes: usize,
        flushes: usize,
    }

    impl Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    fn encoded_frame(frame: &Frame) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, frame).unwrap();
        bytes
    }

    #[test]
    fn unix_remote_proxy_batches_consecutive_ready_data_frames() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        write_frame(&mut server, &Frame::Data(b"ab".to_vec())).unwrap();
        write_frame(&mut server, &Frame::Data(b"cd".to_vec())).unwrap();
        write_frame(&mut server, &Frame::Data(b"ef".to_vec())).unwrap();
        write_frame(&mut server, &Frame::Detach).unwrap();
        let mut stdout = CountingWriter::default();
        let mut stderr = Vec::new();

        let outcome = proxy_remote_unix_with_profile(
            &mut client,
            &mut stdout,
            &mut stderr,
            HostAttachProfiler::new(true),
            &AttachInputPolicy::default(),
            None,
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Detached);
        assert_eq!(stdout.bytes, b"abcdef");
        assert_eq!(stdout.writes, 1);
        assert_eq!(stdout.flushes, 1);
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(stderr.contains("frames=3"));
        assert!(stderr.contains("bytes=6"));
        assert!(stderr.contains("stdout_batches=1"));
        assert!(stderr.contains("stdout_batch_frames_max=3"));
        assert!(stderr.contains("stdout_batch_bytes_max=6"));
        assert!(stderr.contains("stdout_batch_frames_avg=3"));
        assert!(stderr.contains("stdout_write_count=1"));
        assert!(stderr.contains("stdout_flush_count=1"));
    }

    #[test]
    fn unix_remote_proxy_observes_focus_enable_for_report_guard() {
        let policy = AttachInputPolicy::new(false, true);
        let (mut client, mut server) = UnixStream::pair().unwrap();
        write_frame(&mut server, &Frame::Data(b"\x1b[?1004h".to_vec())).unwrap();
        write_frame(&mut server, &Frame::Detach).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let outcome = proxy_remote_unix_with_profile(
            &mut client,
            &mut stdout,
            &mut stderr,
            HostAttachProfiler::new(true),
            &policy,
            None,
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Detached);
        assert_eq!(stdout, b"\x1b[?1004h");
        assert!(policy.filter_host_input(b"\x1b[I".to_vec()).is_empty());
    }

    struct NotifyingWriter {
        bytes: Vec<u8>,
        first_flush: Option<mpsc::Sender<()>>,
    }

    impl NotifyingWriter {
        fn new(first_flush: mpsc::Sender<()>) -> Self {
            Self {
                bytes: Vec::new(),
                first_flush: Some(first_flush),
            }
        }
    }

    impl Write for NotifyingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self.bytes == b"first"
                && let Some(tx) = self.first_flush.take()
            {
                tx.send(()).unwrap();
            }
            Ok(())
        }
    }

    #[test]
    fn unix_remote_proxy_flushes_before_waiting_for_partial_next_frame() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let first = encoded_frame(&Frame::Data(b"first".to_vec()));
        let second = encoded_frame(&Frame::Data(b"second".to_vec()));
        let detach = encoded_frame(&Frame::Detach);
        let (flushed_tx, flushed_rx) = mpsc::channel();
        let server_thread = thread::spawn(move || {
            server.write_all(&first).unwrap();
            server.write_all(&second[..3]).unwrap();
            flushed_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("first frame should flush before partial second frame completes");
            server.write_all(&second[3..]).unwrap();
            server.write_all(&detach).unwrap();
        });
        let mut stdout = NotifyingWriter::new(flushed_tx);
        let mut stderr = Vec::new();

        let outcome = proxy_remote_unix_with_profile(
            &mut client,
            &mut stdout,
            &mut stderr,
            HostAttachProfiler::new(true),
            &AttachInputPolicy::default(),
            None,
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Detached);
        assert_eq!(stdout.bytes, b"firstsecond");
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(stderr.contains("frames=2"));
        assert!(stderr.contains("stdout_batches=2"));
        server_thread.join().unwrap();
    }

    #[test]
    fn unix_remote_proxy_does_not_set_nonblocking_on_shared_socket() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let mut stdin_writer_clone = client.try_clone().unwrap();
        assert!(!fd_is_nonblocking(client.as_raw_fd()));
        assert!(!fd_is_nonblocking(stdin_writer_clone.as_raw_fd()));
        let server_thread = thread::spawn(move || {
            write_frame(&mut server, &Frame::Data(b"ready".to_vec())).unwrap();
            write_frame(&mut server, &Frame::Detach).unwrap();
            assert_eq!(read_frame(&mut server).unwrap(), Some(Frame::Detach));
        });
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let outcome = proxy_remote_unix_with_profile(
            &mut client,
            &mut stdout,
            &mut stderr,
            HostAttachProfiler::new(true),
            &AttachInputPolicy::default(),
            None,
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Detached);
        assert_eq!(stdout, b"ready");
        assert!(!fd_is_nonblocking(client.as_raw_fd()));
        assert!(!fd_is_nonblocking(stdin_writer_clone.as_raw_fd()));
        write_frame(&mut stdin_writer_clone, &Frame::Detach).unwrap();
        server_thread.join().unwrap();
    }

    fn fd_is_nonblocking(fd: i32) -> bool {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0, "F_GETFL failed");
        flags & libc::O_NONBLOCK != 0
    }

    #[test]
    fn stdin_eof_detaches_an_interactive_session() {
        let policy = AttachInputPolicy::default();

        assert_eq!(policy.stdin_eof_action(false), StdinEofAction::Detach);
        assert_eq!(policy.stdin_eof_action(true), StdinEofAction::Detach);
    }

    #[test]
    fn stdin_eof_ends_the_input_of_a_launcher_command_session() {
        let policy = AttachInputPolicy::default().end_session_input_on_stdin_eof();

        assert_eq!(
            policy.stdin_eof_action(false),
            StdinEofAction::SendEndOfInput
        );
        // A host terminal that returns EOF is a closed terminal, not a finished
        // input stream, so no end-of-input byte is invented for it.
        assert_eq!(policy.stdin_eof_action(true), StdinEofAction::Nothing);
    }

    #[test]
    fn launcher_frame_stream_relays_output_before_the_exit_status() {
        // A `cang -- <command>` launch streams the payload's merged output first
        // and its exit status last; both have to survive the attach proxy, and
        // stdout must be flushed before the status ends the proxy.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        write_frame(&mut server, &Frame::Data(b"HI-OUT\r\n".to_vec())).unwrap();
        write_frame(&mut server, &Frame::Data(b"HI-ERR\r\n".to_vec())).unwrap();
        write_frame(&mut server, &Frame::Exit { code: 3 }).unwrap();
        let mut stdout = CountingWriter::default();
        let mut stderr = Vec::new();

        let outcome = proxy_remote_unix_with_profile(
            &mut client,
            &mut stdout,
            &mut stderr,
            HostAttachProfiler::new(false),
            &AttachInputPolicy::default().end_session_input_on_stdin_eof(),
            None,
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Exited(3));
        assert_eq!(stdout.bytes, b"HI-OUT\r\nHI-ERR\r\n");
        assert_eq!(stdout.flushes, 1);
    }

    #[test]
    fn unix_remote_proxy_flushes_data_before_exit() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        write_frame(&mut server, &Frame::Data(b"booting".to_vec())).unwrap();
        write_frame(&mut server, &Frame::Exit { code: 17 }).unwrap();
        let mut stdout = CountingWriter::default();
        let mut stderr = Vec::new();

        let outcome = proxy_remote_unix_with_profile(
            &mut client,
            &mut stdout,
            &mut stderr,
            HostAttachProfiler::new(true),
            &AttachInputPolicy::default(),
            None,
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Exited(17));
        assert_eq!(stdout.bytes, b"booting");
        assert_eq!(stdout.writes, 1);
        assert_eq!(stdout.flushes, 1);
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(stderr.contains("stdout_batches=1"));
        assert!(stderr.contains("stdout_write_count=1"));
        assert!(stderr.contains("stdout_flush_count=1"));
    }

    #[test]
    fn attach_profile_proxy_is_quiet_when_disabled() {
        let mut stream = Vec::new();
        write_frame(&mut stream, &Frame::Data(b"hello".to_vec())).unwrap();
        write_frame(&mut stream, &Frame::Detach).unwrap();
        let mut stream = std::io::Cursor::new(stream);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let outcome = proxy_remote_with_profile(
            &mut stream,
            &mut stdout,
            &mut stderr,
            HostAttachProfiler::new(false),
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Detached);
        assert_eq!(stdout, b"hello");
        assert!(stderr.is_empty());
    }

    #[test]
    fn a_greeting_in_the_middle_of_a_session_is_not_a_session_end() {
        // The pump parks a `Hello` for whichever client attaches next, and one can
        // reach a client that is already attached: the pump re-parks the moment it
        // sees this client's detach, and a client that read a parked greeting
        // without attaching leaves one behind. Treating it as the session end (or
        // as an error, which is what this used to be) broke `ctrl-\ ctrl-\` on a
        // live guest: the launch failed with `unexpected cang attach frame from
        // guest: Hello { version: 1 }` instead of detaching.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        write_frame(&mut server, &Frame::Data(b"before".to_vec())).unwrap();
        write_frame(
            &mut server,
            &Frame::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        write_frame(&mut server, &Frame::Data(b"after".to_vec())).unwrap();
        write_frame(&mut server, &Frame::Exit { code: 0 }).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let outcome = proxy_remote_unix_with_profile(
            &mut client,
            &mut stdout,
            &mut stderr,
            HostAttachProfiler::new(false),
            &AttachInputPolicy::default(),
            None,
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Exited(0));
        assert_eq!(
            stdout, b"beforeafter",
            "the greeting is not output, and the frames around it still arrive"
        );
    }

    #[test]
    fn a_client_detach_ends_the_attach_without_a_frame_from_the_guest() {
        // `ctrl-\ ctrl-\` must give the terminal back even when the guest says
        // nothing more: the pump may be busy with the payload, blocked on its PTY,
        // or simply still painting. The client's own stdin is what ends the attach.
        let (mut client, _server) = UnixStream::pair().unwrap();
        let detach = Arc::new(AtomicBool::new(false));
        let flag = detach.clone();
        let setter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            flag.store(true, Ordering::Release);
        });
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let started = Instant::now();
        let outcome = proxy_remote_unix_with_profile_and_detach(
            &mut client,
            &mut stdout,
            &mut stderr,
            HostAttachProfiler::new(false),
            &AttachInputPolicy::default(),
            None,
            &detach,
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Detached);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a detach may not wait for the guest; it took {:?}",
            started.elapsed()
        );
        assert!(stdout.is_empty());
        setter.join().unwrap();
    }

    #[test]
    fn daemon_attach_profile_reports_output_path() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let (writer, _writer_thread) = InputSink::spawn(client.try_clone().unwrap()).unwrap();
        let server_thread = thread::spawn(move || {
            write_frame(&mut server, &Frame::Data(b"ready".to_vec())).unwrap();
            assert_eq!(read_frame(&mut server).unwrap(), Some(Frame::Detach));
        });
        let mut output = Vec::new();
        let mut stderr = Vec::new();

        let outcome = proxy_remote_until_daemon_idle_with_profile(
            &mut client,
            &writer,
            &mut output,
            &mut stderr,
            DaemonIdleTimeouts {
                startup: Duration::from_secs(1),
                idle: Duration::from_millis(20),
            },
            HostAttachProfiler::new(true),
            AttachProxyOptions {
                input_policy: &AttachInputPolicy::default(),
                exit_observer: None,
                detach: &NOT_DETACHED,
            },
        )
        .unwrap();

        assert_eq!(outcome, AttachOutcome::Detached);
        assert_eq!(output, b"ready");
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(stderr.contains("role=host"));
        assert!(stderr.contains("frame_max_bytes=5"));
        assert!(stderr.contains("stdout_batches=1"));
        assert!(stderr.contains("stdout_write_count=1"));
        assert!(stderr.contains("stdout_flush_count=1"));
        server_thread.join().unwrap();
    }

    #[test]
    fn attach_teardown_interrupts_a_blocked_socket_writer() {
        let (client, server) = UnixStream::pair().expect("socket pair");
        // Keep the kernel buffers small so the writer reliably reaches a blocking
        // write while the peer deliberately refuses to read.
        for stream in [&client, &server] {
            let size: libc::c_int = 4096;
            let rc = unsafe {
                libc::setsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&size as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            assert_eq!(
                rc,
                0,
                "set socket send buffer: {}",
                std::io::Error::last_os_error()
            );
        }
        let (writer, writer_thread) = InputSink::spawn(client).expect("input sink");
        let payload = vec![7u8; 64 * 1024];
        while let Ok(()) = writer
            .data_try(Frame::Data(payload.clone()))
            .expect("offer input")
        {}
        std::thread::sleep(Duration::from_millis(50));

        let active = Arc::new(AtomicBool::new(true));
        let stdin_active = active.clone();
        let stdin_thread = thread::spawn(move || {
            while stdin_active.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        });
        let (done_tx, done_rx) = mpsc::channel();
        let stopper = thread::spawn(move || {
            stop_attach_inputs(&active, stdin_thread, writer, writer_thread);
            let _ = done_tx.send(());
        });
        let stopped = done_rx.recv_timeout(Duration::from_millis(250)).is_ok();
        if !stopped {
            // Clean up the intentionally blocked pre-fix writer before failing.
            drop(server);
        }
        stopper.join().expect("teardown thread");
        assert!(stopped, "teardown waited on the blocked socket writer");
    }
}

#[cfg(test)]
mod outbound_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingSink {
        written: Arc<Mutex<Vec<u8>>>,
        flushes: Arc<AtomicUsize>,
    }

    impl Write for CountingSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.written.lock().expect("buffer").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn counting_sink() -> (CountingSink, Arc<Mutex<Vec<u8>>>, Arc<AtomicUsize>) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let flushes = Arc::new(AtomicUsize::new(0));
        (
            CountingSink {
                written: written.clone(),
                flushes: flushes.clone(),
            },
            written,
            flushes,
        )
    }

    /// The reader writes to a queue and returns immediately; the writer thread
    /// delivers every byte, in order, and reports it.
    #[test]
    fn queued_stdout_delivers_every_byte_in_order() {
        let (sink, written, flushes) = counting_sink();
        let mut queued = QueuedStdout::start(sink).expect("writer starts");
        queued.write_all(b"hello ").expect("queued write");
        queued.write_all(b"world").expect("queued write");
        queued.flush().expect("queued flush");
        let stats = queued.finish();
        assert_eq!(&written.lock().expect("buffer")[..], b"hello world");
        assert_eq!(
            flushes.load(Ordering::SeqCst),
            1,
            "one flush reached the sink"
        );
        assert_eq!(stats.writes, 2, "two writes reached the sink");
        assert_eq!(stats.flushes, 1);
    }

    /// A `write` that lands while earlier output is still queued is counted as
    /// deferred: that is the number that says the terminal - not the reader -
    /// held the bytes.
    #[test]
    fn a_write_behind_pending_output_is_counted_as_deferred() {
        let (sink, written, _flushes) = counting_sink();
        let mut queued = QueuedStdout::start(sink).expect("writer starts");
        // Park the writer on the first byte so later writes queue behind it.
        queued.write_all(&[0u8; 8]).expect("queued write");
        for _ in 0..200 {
            queued.write_all(b"frame").expect("queued write");
        }
        let stats = queued.finish();
        assert_eq!(written.lock().expect("buffer").len(), 8 + 200 * 5);
        assert!(
            stats.deferred_writes > 0,
            "a write that landed behind pending output must be counted: {stats:?}"
        );
    }

    /// The queue is bounded: the reader blocks rather than growing without limit,
    /// and the block is recorded instead of looking like a slow terminal read.
    #[test]
    fn the_queue_bounds_what_a_stalled_terminal_can_hold() {
        struct BlockingSink {
            gate: Arc<(Mutex<bool>, Condvar)>,
        }
        impl Write for BlockingSink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let (lock, ready) = &*self.gate;
                let mut open = lock.lock().expect("gate");
                while !*open {
                    open = ready.wait(open).expect("gate");
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let queued = QueuedStdout::start(BlockingSink { gate: gate.clone() }).expect("starts");
        let queue = queued.queue.clone();

        // Fill past the bound from another thread: it must stop, not allocate.
        let writer_queue = queue.clone();
        let filler = std::thread::spawn(move || {
            let chunk = vec![7u8; 1024 * 1024];
            for _ in 0..(OUTBOUND_MAX_PENDING_BYTES / (1024 * 1024) + 2) {
                writer_queue.push(OutboundMessage::Data(chunk.clone(), false), chunk.len());
            }
        });
        std::thread::sleep(Duration::from_millis(100));
        let pending = queue.pending_bytes();
        assert!(
            pending <= OUTBOUND_MAX_PENDING_BYTES + 2 * 1024 * 1024,
            "pending output stays near the bound, saw {pending}"
        );

        // Release the sink so the blocked filler can finish and the test can end.
        {
            let (lock, ready) = &*gate;
            *lock.lock().expect("gate") = true;
            ready.notify_all();
        }
        filler.join().expect("filler ends");
        let stats = queued.finish();
        assert!(stats.blocked_total > Duration::ZERO || stats.pending_max_bytes > 0);
    }

    /// A writer that records frames and blocks its first `write` until released,
    /// so a test can queue a control frame while a data write is in flight.
    struct GatedWriter {
        log: Arc<Mutex<Vec<u8>>>,
        gate: Arc<(Mutex<bool>, Condvar)>,
        blocked_once: Arc<AtomicBool>,
    }

    impl std::io::Write for GatedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if !self.blocked_once.swap(true, Ordering::SeqCst) {
                let (lock, cond) = &*self.gate;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cond.wait(released).unwrap();
                }
            }
            self.log.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_input_counters_report_the_pressure_a_stalled_session_applies() {
        // The pressure arm (a payload that stops reading) turns these two numbers
        // into a trace line at teardown. Drive the same counters deterministically
        // here instead of through a VM: a writer that stalls, a producer that
        // keeps offering input.
        let (control_tx, control_rx) = mpsc::channel::<Frame>();
        let (data_tx, data_rx) = mpsc::sync_channel::<Frame>(INPUT_DATA_QUEUE_DEPTH);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let writer = GatedWriter {
            log: Arc::new(Mutex::new(Vec::new())),
            gate: gate.clone(),
            blocked_once: Arc::new(AtomicBool::new(true)),
        };
        let queued = Arc::new(AtomicUsize::new(0));
        let high_water = Arc::new(AtomicUsize::new(0));
        let blocked_micros = Arc::new(AtomicU64::new(0));
        let (queued_w, high_w, blocked_w) =
            (queued.clone(), high_water.clone(), blocked_micros.clone());
        let thread = std::thread::spawn(move || {
            let mut writer = writer;
            drain_input_frames(
                &control_rx,
                &data_rx,
                &mut writer,
                &queued_w,
                &high_w,
                &blocked_w,
            );
        });

        // Offer input until the lane refuses it: that is the producer parking.
        let mut offered = 0;
        let mut stopped = false;
        while !stopped {
            match data_tx.try_send(Frame::Data(b"pressure".to_vec())) {
                Ok(()) => {
                    queued.fetch_add(1, Ordering::Relaxed);
                    offered += 1;
                }
                Err(mpsc::TrySendError::Full(_)) | Err(mpsc::TrySendError::Disconnected(_)) => {
                    stopped = true;
                }
            }
        }
        assert!(stopped, "the bounded lane must eventually refuse input");
        assert!(
            offered + 1 >= INPUT_DATA_QUEUE_DEPTH,
            "the lane accepted {offered} frames before parking the producer"
        );

        // Release the gate and drain: the writer's backlog is what the counters
        // report, and the high-water mark is the depth the lane actually reached.
        {
            let (lock, cond) = &*gate;
            *lock.lock().unwrap() = true;
            cond.notify_all();
        }
        thread::sleep(Duration::from_millis(80));
        drop(data_tx);
        drop(control_tx);
        let _ = thread.join();

        // The writer holds one frame while it is parked, so the queue itself
        // peaks one short of the lane's capacity: the two together are the bound.
        let high = high_water.load(Ordering::Relaxed);
        assert!(
            high + 1 >= INPUT_DATA_QUEUE_DEPTH,
            "the lane held {high} queued frames plus one in flight, expected \
             the full depth of {INPUT_DATA_QUEUE_DEPTH}"
        );
    }

    #[test]
    fn a_parked_send_leaves_when_the_session_stops() {
        // The teardown joins the stdin proxy, so a proxy parked on a full lane
        // would hold the exit hostage - the same shape as the unbounded send
        // that waited for the terminal to close.
        let (control, _control_rx) = mpsc::channel();
        let (data_tx, _data_rx) = mpsc::sync_channel::<Frame>(1);
        let sink = InputSink {
            control,
            data: data_tx,
            cancel: None,
            queued: Arc::new(AtomicUsize::new(0)),
            high_water: Arc::new(AtomicUsize::new(0)),
            blocked_micros: Arc::new(AtomicU64::new(0)),
        };
        sink.data_try(Frame::Data(b"fills the lane".to_vec()))
            .expect("fill the lane")
            .expect("the lane had room");

        let active = AtomicBool::new(true);
        let (done_tx, done_rx) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                send_data_waiting(
                    &sink,
                    Frame::Data(b"never delivered".to_vec()),
                    &active,
                    &mut || Ok(()),
                )
                .expect("a stopped session must not fail the send");
                let _ = done_tx.send(());
            });
            thread::sleep(Duration::from_millis(50));
            active.store(false, Ordering::Release);
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("the parked send must leave once the session stops")
        });
    }

    #[test]
    fn a_full_data_lane_still_serves_the_send_path() {
        // The proxy parks while its data lane is full. Without running the
        // service routine there, a resize is not merely late - it is never
        // produced, which is what the pressure arm measured (the guest saw only
        // the attach-time resize while the pipe saturated).
        let (control, _control_rx) = mpsc::channel();
        let (data_tx, data_rx) = mpsc::sync_channel::<Frame>(1);
        let sink = InputSink {
            control,
            data: data_tx,
            cancel: None,
            queued: Arc::new(AtomicUsize::new(0)),
            high_water: Arc::new(AtomicUsize::new(0)),
            blocked_micros: Arc::new(AtomicU64::new(0)),
        };
        sink.data_try(Frame::Data(b"fills the lane".to_vec()))
            .expect("fill the lane")
            .expect("the lane had room");

        let serviced = Arc::new(AtomicUsize::new(0));
        let counter = serviced.clone();
        thread::scope(|scope| {
            let parked = scope.spawn(|| {
                let active = AtomicBool::new(true);
                send_data_waiting(
                    &sink,
                    Frame::Data(b"parked frame".to_vec()),
                    &active,
                    &mut || {
                        counter.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    },
                )
            });
            // Wait for the parked send to service at least twice, then make room.
            let deadline = Instant::now() + Duration::from_secs(2);
            while serviced.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(
                serviced.load(Ordering::Relaxed) >= 2,
                "the send path must service while its lane is full"
            );
            data_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("the lane's frame");
            parked.join().expect("parked send completes")
        })
        .expect("the crowded lane still accepts the frame");
    }

    #[test]
    fn a_control_frame_jumps_a_data_backlog() {
        // Ticket 06: with a data write parked in the writer, a `Resize` queued
        // afterwards must still go out before the rest of the data backlog.
        let (control_tx, control_rx) = mpsc::channel::<Frame>();
        let (data_tx, data_rx) = mpsc::sync_channel::<Frame>(64);
        let log = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let blocked_once = Arc::new(AtomicBool::new(false));
        let writer = GatedWriter {
            log: log.clone(),
            gate: gate.clone(),
            blocked_once: blocked_once.clone(),
        };
        let queued = Arc::new(AtomicUsize::new(0));
        let high_water = Arc::new(AtomicUsize::new(0));
        let blocked_micros = Arc::new(AtomicU64::new(0));
        let (queued_w, high_w, blocked_w) =
            (queued.clone(), high_water.clone(), blocked_micros.clone());
        let thread = std::thread::spawn(move || {
            let mut writer = writer;
            drain_input_frames(
                &control_rx,
                &data_rx,
                &mut writer,
                &queued_w,
                &high_w,
                &blocked_w,
            );
        });

        // The writer parks on the first data frame.
        queued.fetch_add(1, Ordering::Relaxed);
        data_tx
            .send(Frame::Data(b"first".to_vec()))
            .expect("queue data");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !blocked_once.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            blocked_once.load(Ordering::SeqCst),
            "the writer never parked"
        );

        // While it is parked, queue more data and then a control frame.
        for _ in 0..4 {
            queued.fetch_add(1, Ordering::Relaxed);
            data_tx
                .send(Frame::Data(b"later".to_vec()))
                .expect("queue data");
        }
        control_tx
            .send(Frame::Resize {
                rows: 40,
                cols: 120,
            })
            .expect("queue control");

        // Release the parked write and let the lanes drain.
        {
            let (lock, cond) = &*gate;
            *lock.lock().unwrap() = true;
            cond.notify_all();
        }
        drop(data_tx);
        drop(control_tx);
        let _ = thread.join();

        let bytes = log.lock().unwrap().clone();
        let mut frames = Vec::new();
        let mut remaining: &[u8] = &bytes;
        while let Ok(Some(frame)) = cang_attach_protocol::read_frame(&mut remaining) {
            frames.push(frame);
        }
        assert_eq!(
            frames.len(),
            6,
            "one first data frame, four more and one resize: {frames:?}"
        );
        assert!(matches!(frames[0], Frame::Data(_)));
        assert!(
            matches!(
                frames[1],
                Frame::Resize {
                    rows: 40,
                    cols: 120
                }
            ),
            "the resize must be the very next frame after the in-flight write: {frames:?}"
        );
        assert_eq!(
            frames[2..]
                .iter()
                .filter(|f| matches!(f, Frame::Data(_)))
                .count(),
            4,
            "the remaining data follows the resize"
        );
    }
}
