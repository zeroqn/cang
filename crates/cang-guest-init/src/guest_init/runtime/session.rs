use anyhow::{Context, Result, bail};
use cang_attach_protocol::{
    Frame, PROTOCOL_VERSION, read_frame,
    terminal_trace::{trace_data_from_env, trace_event_from_env},
    write_frame,
};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

use crate::guest_init::runtime::attach_profile::{self, GuestAttachProfiler};
use crate::guest_init::runtime::exit_status;
use crate::guest_init::runtime::pty_port::{PortFlush, PortRead, PortTransport};
use crate::guest_init::runtime::vsock::VsockListener;

use crate::guest_init::components::env::GuestPermissions;
use crate::guest_init::components::fdwatch;
use crate::guest_init::components::home::identity::DevIdentity;
use crate::guest_init::process;

const IO_BUF_SIZE: usize = 16 * 1024;
const POLL_TIMEOUT_MS: i32 = 100;
const PTY_INPUT_WRITE_POLL_TIMEOUT_MS: i32 = 10;
/// How many read chunks the attached PTY reader thread may queue ahead of the
/// session loop. Deep enough that the loop's normalize, parse and frame-write
/// work overlaps the next read instead of leaving the master idle, shallow
/// enough that a resize or detach never waits behind a large backlog.
const ATTACHED_PTY_READER_QUEUE_DEPTH: usize = 4;
/// How much queued output the session loop coalesces into one attach frame.
const ATTACHED_PTY_COALESCE_MAX_BYTES: usize = 256 * 1024;

/// How long the final drain keeps waiting for the line discipline to hand over
/// the last bytes of a child's output before the `Exit` frame goes out.
///
/// The master reports the slave's hangup as `EIO` once the child is gone and the
/// tty buffer has drained, so `EIO`/`EOF` end the drain. A bare `EAGAIN` means
/// only that the bytes are not in the buffer yet: the `OPOST`-expanded newline of
/// a child's final line routinely arrives in a read of its own, and ending the
/// drain there would let the `Exit` frame precede it and drop that line's ending.
const FINAL_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);
const DEFAULT_TERMINAL_ROWS: u16 = 24;
const DEFAULT_TERMINAL_COLS: u16 = 80;
const MIN_TERMINAL_STATE_ROWS: u16 = 2;
const TERMINAL_SCROLLBACK_ROWS: usize = 2_000;
const PTY_RAW_PASSTHROUGH_ENV: &str = "CANG_PTY_RAW_PASSTHROUGH";
const LAUNCHER_TERMINFO_ENV: &str = "CANG_LAUNCHER_TERMINFO";
const GUEST_DEBUG_ENV: &str = "CANG_GUEST_DEBUG";
const ENTER_ALTERNATE_SCREEN: &[u8] = b"\x1b[?1049h";
const EXIT_ALTERNATE_SCREEN: &[u8] = b"\x1b[?1049l";
// Reset attributes, home the cursor, and clear the visible viewport before
// replaying the tracked terminal state so stale host-terminal cells disappear.
const CLEAR_VISIBLE_SCREEN: &[u8] = b"\x1b[m\x1b[H\x1b[J";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::guest_init) struct ManagedSessionConfig {
    pub(in crate::guest_init) port: u32,
    pub(in crate::guest_init) protocol_version: u16,
    pub(in crate::guest_init) attach_profile: bool,
}

pub(in crate::guest_init) fn run(
    command: &[String],
    identity: &DevIdentity,
    permissions: GuestPermissions,
    drop_to_identity: bool,
    config: ManagedSessionConfig,
) -> Result<()> {
    if config.protocol_version != PROTOCOL_VERSION {
        bail!(
            "cang attach protocol version mismatch: guest supports {PROTOCOL_VERSION}, host requested {}",
            config.protocol_version
        );
    }
    // A resident supervisor must outlive guest memory pressure: libkrun's init
    // reboots the guest when the image entrypoint exits, so an OOM kill of this
    // process would look like the task finishing. The detached workers protect
    // themselves the same way (see `runtime::protected_worker_label`).
    process::protect_from_oom("guest session supervisor");
    managed_debug(&format!("starting port={}", config.port));
    managed_debug("vsock bind begin");
    let listener = VsockListener::bind(config.port)?;
    managed_debug("vsock bind complete");
    let modes = SessionModes {
        pty_forwarding: PtyForwardingMode::from_process_env(),
        launcher_terminfo: LauncherTerminfo::from_process_env(),
    };
    attach_profile::clear_process_env();
    PtyForwardingMode::clear_process_env();
    LauncherTerminfo::clear_process_env();
    run_pre_start_event_loop(
        command,
        identity,
        permissions,
        drop_to_identity,
        listener,
        config.attach_profile,
        modes,
    )
}

/// How long a busy-rejected client has to answer with a forced-takeover request
/// before the session drops its connection.
const FORCE_ATTACH_WAIT_MS: i32 = 500;

/// Read the answer a busy-rejected client sends back, if it sends one at all.
///
/// The rejection frame goes out first, so an ordinary client still fails fast;
/// only a client that was just told the session is busy has anything to say, and
/// `cang attach --force` says it immediately.
fn forced_takeover_requested(client: &mut File) -> Result<bool> {
    let mut pollfd = libc::pollfd {
        fd: client.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pollfd, 1, FORCE_ATTACH_WAIT_MS) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(err).context("managed session force-attach poll failed");
    }
    if rc == 0 {
        return Ok(false);
    }
    Ok(matches!(read_frame(client)?, Some(Frame::ForceAttach)))
}

/// The two guest-side presentation modes a managed session runs under: how PTY
/// output is normalized, and whether the PTY carries a terminal session or a
/// launcher command's data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SessionModes {
    pty_forwarding: PtyForwardingMode,
    launcher_terminfo: LauncherTerminfo,
}

/// How the payload's PTY is configured, which depends on what started cang.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LauncherTerminfo {
    /// A terminal session: `cang`, or `cang -- <command>` from a terminal. The
    /// line discipline keeps its terminal defaults.
    Terminal,
    /// A command launcher from a script: the caller's stdout is data, so the PTY
    /// must not expand newlines or echo the caller's stdin back into the output.
    DataPipe,
}

impl LauncherTerminfo {
    fn from_process_env() -> Self {
        Self::from_env_value(std::env::var(LAUNCHER_TERMINFO_ENV).ok().as_deref())
    }

    fn from_env_value(value: Option<&str>) -> Self {
        match value.filter(|value| pty_raw_passthrough_env_value_enabled(value)) {
            Some(_) => Self::DataPipe,
            None => Self::Terminal,
        }
    }

    fn clear_process_env() {
        // SAFETY: guest-init consumes this launcher flag during single-threaded
        // managed-session setup before forking the user command.
        unsafe { std::env::remove_var(LAUNCHER_TERMINFO_ENV) };
    }
}

fn managed_debug(message: &str) {
    if std::env::var(GUEST_DEBUG_ENV).ok().as_deref() == Some("1") {
        eprintln!("cang-guest-init: debug: managed session {message}");
    }
}

fn run_pre_start_event_loop(
    command: &[String],
    identity: &DevIdentity,
    permissions: GuestPermissions,
    drop_to_identity: bool,
    listener: VsockListener,
    attach_profile: bool,
    modes: SessionModes,
) -> Result<()> {
    let pty_forwarding_mode = modes.pty_forwarding;
    let launcher_terminfo = modes.launcher_terminfo;
    if let Some(port_name) = pty_console_port_from_env() {
        // The console-port arm (map `pty-on-console`, ticket 05) has no vsock
        // pre-start handshake: the host worker owns the listener and the
        // readiness gate, so the guest starts the payload straight away and
        // serves it over the port.
        return run_console_port_session(
            command,
            identity,
            permissions,
            drop_to_identity,
            &port_name,
            attach_profile,
            modes,
        );
    }

    loop {
        managed_debug("pre-start accept begin");
        let client = listener.accept()?;
        managed_debug("pre-start accept complete");
        match handle_pre_start_client(client)? {
            PreStartClientResult::Wait => continue,
            PreStartClientResult::Start {
                mut client,
                initial_size,
            } => {
                let pty = match Pty::open() {
                    Ok(pty) => pty,
                    Err(err) => {
                        let _ = write_frame(&mut client, &Frame::Error(format!("{err:#}")));
                        return Err(err);
                    }
                };
                if let Err(err) = apply_launcher_terminfo(pty.master.as_raw_fd(), launcher_terminfo)
                {
                    let _ = write_frame(&mut client, &Frame::Error(format!("{err:#}")));
                    return Err(err);
                }
                let effective_size =
                    match apply_initial_winsize(pty.master.as_raw_fd(), initial_size) {
                        Ok(size) => size,
                        Err(err) => {
                            let _ = write_frame(&mut client, &Frame::Error(format!("{err:#}")));
                            return Err(err);
                        }
                    };
                let child =
                    match spawn_pty_child(&pty, command, identity, permissions, drop_to_identity) {
                        Ok(child) => child,
                        Err(err) => {
                            let _ = write_frame(&mut client, &Frame::Error(format!("{err:#}")));
                            return Err(err);
                        }
                    };
                let mut terminal_state = TerminalState::new(effective_size);
                let first = serve_attached_client(
                    &pty.master,
                    child,
                    client,
                    &listener,
                    &mut terminal_state,
                    attach_profile,
                    pty_forwarding_mode,
                )?;
                let result = match first {
                    ClientResult::Takeover(client) => serve_session_clients(
                        &pty.master,
                        child,
                        client,
                        &listener,
                        &mut terminal_state,
                        attach_profile,
                        pty_forwarding_mode,
                    )?,
                    result => result,
                };
                match result {
                    ClientResult::Detached | ClientResult::Idle => {
                        return run_event_loop(
                            pty.master,
                            child,
                            listener,
                            terminal_state,
                            attach_profile,
                            pty_forwarding_mode,
                        );
                    }
                    ClientResult::ChildExited(code) => exit_status::report_and_exit(code),
                    ClientResult::Takeover(_) => {
                        unreachable!("a forced takeover is served, not returned")
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PtyForwardingMode {
    Normalized,
    RawPassthrough,
}

impl PtyForwardingMode {
    fn from_process_env() -> Self {
        Self::from_env_value(std::env::var(PTY_RAW_PASSTHROUGH_ENV).ok().as_deref())
    }

    fn from_env_value(value: Option<&str>) -> Self {
        match value.filter(|value| pty_raw_passthrough_env_value_enabled(value)) {
            Some(_) => Self::RawPassthrough,
            None => Self::Normalized,
        }
    }

    fn clear_process_env() {
        // SAFETY: guest-init consumes this diagnostic flag during single-threaded
        // managed-session setup before forking the user shell.
        unsafe { std::env::remove_var(PTY_RAW_PASSTHROUGH_ENV) };
    }
}

fn pty_raw_passthrough_env_value_enabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PtySize {
    rows: u16,
    cols: u16,
}

impl Default for PtySize {
    fn default() -> Self {
        Self {
            rows: DEFAULT_TERMINAL_ROWS,
            cols: DEFAULT_TERMINAL_COLS,
        }
    }
}

struct TerminalState {
    parser: vt100::Parser,
    output_normalizer: TerminalOutputNormalizer,
}

impl TerminalState {
    fn new(size: PtySize) -> Self {
        Self {
            parser: vt100::Parser::new(
                size.rows.max(MIN_TERMINAL_STATE_ROWS),
                size.cols,
                TERMINAL_SCROLLBACK_ROWS,
            ),
            output_normalizer: TerminalOutputNormalizer::default(),
        }
    }

    fn normalize_output(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.output_normalizer.normalize(bytes)
    }

    fn record_normalized_output(&mut self, normalized: &[u8]) {
        self.parser.process(normalized);
    }

    fn record_output(&mut self, bytes: &[u8]) -> Vec<u8> {
        let normalized = self.normalize_output(bytes);
        self.record_normalized_output(&normalized);
        normalized
    }

    fn resize(&mut self, size: PtySize) {
        self.parser
            .screen_mut()
            .set_size(size.rows.max(MIN_TERMINAL_STATE_ROWS), size.cols);
    }

    #[cfg(test)]
    fn size(&self) -> PtySize {
        let (rows, cols) = self.parser.screen().size();
        PtySize { rows, cols }
    }

    fn render_restore(&self) -> Vec<u8> {
        let screen = self.parser.screen();
        let mut restore = Vec::new();
        if screen.alternate_screen() {
            restore.extend_from_slice(ENTER_ALTERNATE_SCREEN);
        } else {
            restore.extend_from_slice(EXIT_ALTERNATE_SCREEN);
        }
        restore.extend_from_slice(CLEAR_VISIBLE_SCREEN);
        restore.extend(screen.contents_formatted());
        restore.extend(screen.cursor_state_formatted());
        restore.extend(screen.attributes_formatted());
        restore.extend(screen.input_mode_formatted());
        restore
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharacterSet {
    Ascii,
    DecSpecialGraphics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphicSet {
    G0,
    G1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NormalizerState {
    Ground,
    Escape,
    DesignateG0,
    DesignateG1,
    EscapePassthrough,
    CsiPassthrough,
    StringPassthrough,
    StringPassthroughEscaped,
}

#[derive(Debug)]
struct TerminalOutputNormalizer {
    g0: CharacterSet,
    g1: CharacterSet,
    active: GraphicSet,
    state: NormalizerState,
}

impl Default for TerminalOutputNormalizer {
    fn default() -> Self {
        Self {
            g0: CharacterSet::Ascii,
            g1: CharacterSet::Ascii,
            active: GraphicSet::G0,
            state: NormalizerState::Ground,
        }
    }
}

impl TerminalOutputNormalizer {
    fn normalize(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            self.process_byte(byte, &mut output);
        }
        output
    }

    fn process_byte(&mut self, byte: u8, output: &mut Vec<u8>) {
        match self.state {
            NormalizerState::Ground => self.process_ground_byte(byte, output),
            NormalizerState::Escape => self.process_escape_byte(byte, output),
            NormalizerState::DesignateG0 => {
                self.process_designation_byte(byte, CharacterSetDesignator::G0, b'(', output)
            }
            NormalizerState::DesignateG1 => {
                self.process_designation_byte(byte, CharacterSetDesignator::G1, b')', output)
            }
            NormalizerState::EscapePassthrough => {
                output.push(byte);
                if is_escape_final_byte(byte) {
                    self.state = NormalizerState::Ground;
                }
            }
            NormalizerState::CsiPassthrough => {
                output.push(byte);
                if is_csi_final_byte(byte) {
                    self.state = NormalizerState::Ground;
                }
            }
            NormalizerState::StringPassthrough => {
                output.push(byte);
                match byte {
                    0x07 => self.state = NormalizerState::Ground,
                    0x1b => self.state = NormalizerState::StringPassthroughEscaped,
                    _ => {}
                }
            }
            NormalizerState::StringPassthroughEscaped => {
                output.push(byte);
                self.state = if byte == b'\\' {
                    NormalizerState::Ground
                } else {
                    NormalizerState::StringPassthrough
                };
            }
        }
    }

    fn process_ground_byte(&mut self, byte: u8, output: &mut Vec<u8>) {
        match byte {
            0x0e => self.active = GraphicSet::G1,
            0x0f => self.active = GraphicSet::G0,
            0x1b => self.state = NormalizerState::Escape,
            0x20..=0x7e if self.active_charset() == CharacterSet::DecSpecialGraphics => {
                if let Some(mapped) = dec_special_graphics_utf8(byte) {
                    output.extend_from_slice(mapped.as_bytes());
                } else {
                    output.push(byte);
                }
            }
            _ => output.push(byte),
        }
    }

    fn process_escape_byte(&mut self, byte: u8, output: &mut Vec<u8>) {
        match byte {
            b'(' => self.state = NormalizerState::DesignateG0,
            b')' => self.state = NormalizerState::DesignateG1,
            b'[' => {
                output.extend_from_slice(b"\x1b[");
                self.state = NormalizerState::CsiPassthrough;
            }
            b']' | b'P' | b'_' | b'^' | b'X' => {
                output.extend_from_slice(&[0x1b, byte]);
                self.state = NormalizerState::StringPassthrough;
            }
            b'c' => {
                self.reset();
                output.extend_from_slice(b"\x1bc");
                self.state = NormalizerState::Ground;
            }
            0x20..=0x2f => {
                output.extend_from_slice(&[0x1b, byte]);
                self.state = NormalizerState::EscapePassthrough;
            }
            _ => {
                output.extend_from_slice(&[0x1b, byte]);
                self.state = NormalizerState::Ground;
            }
        }
    }

    fn process_designation_byte(
        &mut self,
        byte: u8,
        designator: CharacterSetDesignator,
        intermediate: u8,
        output: &mut Vec<u8>,
    ) {
        match byte {
            b'0' => self.set_charset(designator, CharacterSet::DecSpecialGraphics),
            b'B' => self.set_charset(designator, CharacterSet::Ascii),
            _ => output.extend_from_slice(&[0x1b, intermediate, byte]),
        }
        self.state = NormalizerState::Ground;
    }

    fn active_charset(&self) -> CharacterSet {
        match self.active {
            GraphicSet::G0 => self.g0,
            GraphicSet::G1 => self.g1,
        }
    }

    fn set_charset(&mut self, designator: CharacterSetDesignator, charset: CharacterSet) {
        match designator {
            CharacterSetDesignator::G0 => self.g0 = charset,
            CharacterSetDesignator::G1 => self.g1 = charset,
        }
    }

    fn reset(&mut self) {
        self.g0 = CharacterSet::Ascii;
        self.g1 = CharacterSet::Ascii;
        self.active = GraphicSet::G0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharacterSetDesignator {
    G0,
    G1,
}

fn is_escape_final_byte(byte: u8) -> bool {
    (0x30..=0x7e).contains(&byte)
}

fn is_csi_final_byte(byte: u8) -> bool {
    (0x40..=0x7e).contains(&byte)
}

fn dec_special_graphics_utf8(byte: u8) -> Option<&'static str> {
    match byte {
        b'+' => Some("→"),
        b',' => Some("←"),
        b'-' => Some("↑"),
        b'.' => Some("↓"),
        b'0' => Some("▮"),
        b'`' => Some("◆"),
        b'a' => Some("▒"),
        b'b' => Some("␉"),
        b'c' => Some("␌"),
        b'd' => Some("␍"),
        b'e' => Some("␊"),
        b'f' => Some("°"),
        b'g' => Some("±"),
        b'h' => Some("␤"),
        b'i' => Some("␋"),
        b'j' => Some("┘"),
        b'k' => Some("┐"),
        b'l' => Some("┌"),
        b'm' => Some("└"),
        b'n' => Some("┼"),
        b'o' => Some("⎺"),
        b'p' => Some("⎻"),
        b'q' => Some("─"),
        b'r' => Some("⎼"),
        b's' => Some("⎽"),
        b't' => Some("├"),
        b'u' => Some("┤"),
        b'v' => Some("┴"),
        b'w' => Some("┬"),
        b'x' => Some("│"),
        b'y' => Some("≤"),
        b'z' => Some("≥"),
        b'{' => Some("π"),
        b'|' => Some("≠"),
        b'}' => Some("£"),
        b'~' => Some("·"),
        _ => None,
    }
}

enum PreStartClientResult<T> {
    Wait,
    Start {
        client: T,
        initial_size: Option<PtySize>,
    },
}

fn handle_pre_start_client<T>(mut client: T) -> Result<PreStartClientResult<T>>
where
    T: Read + Write,
{
    managed_debug("pre-start hello write begin");
    write_frame(
        &mut client,
        &Frame::Hello {
            version: PROTOCOL_VERSION,
        },
    )?;
    managed_debug("pre-start hello write complete");
    let mut initial_size = None;
    loop {
        match read_frame(&mut client)? {
            Some(Frame::Attach) => {
                managed_debug("pre-start attach received");
                trace_event_from_env("guest", "attach", "direction=host-to-guest-pre-start");
                return Ok(PreStartClientResult::Start {
                    client,
                    initial_size,
                });
            }
            Some(Frame::Resize { rows, cols }) => {
                trace_event_from_env(
                    "guest",
                    "resize",
                    &format!("direction=host-to-guest-pre-start rows={rows} cols={cols}"),
                );
                initial_size = Some(PtySize { rows, cols });
            }
            Some(Frame::Detach) | None => {
                managed_debug("pre-start readiness probe detached");
                return Ok(PreStartClientResult::Wait);
            }
            Some(frame) => {
                write_frame(
                    &mut client,
                    &Frame::Error(format!("expected attach frame, got {frame:?}")),
                )?;
                return Ok(PreStartClientResult::Wait);
            }
        }
    }
}

/// The console-port arm's transport selector: a virtio-console port name.
const PROTO_PTY_CONSOLE_PORT_ENV: &str = "CANG_PTY_CONSOLE_PORT";

fn pty_console_port_from_env() -> Option<String> {
    let value = std::env::var_os(PROTO_PTY_CONSOLE_PORT_ENV)?;
    let name = value.to_string_lossy().into_owned();
    if name.is_empty() { None } else { Some(name) }
}

/// Start the payload and serve it over a console port, without the vsock
/// pre-start handshake (map `pty-on-console`, ticket 05 prototype).
fn run_console_port_session(
    command: &[String],
    identity: &DevIdentity,
    permissions: GuestPermissions,
    drop_to_identity: bool,
    port_name: &str,
    attach_profile: bool,
    modes: SessionModes,
) -> Result<()> {
    // Readiness for this arm is this file, not the vsock attach socket. Write a
    // "starting" marker first, so a host that times out can tell "the pump began
    // and wedged" from "the guest never got this far", and turn an early failure
    // into a `failed` line instead of silence: the launch refuses to attach until
    // this file says `ready`, so a silent failure reads as a transport problem.
    let mut port = match PortTransport::open_by_name(port_name) {
        Ok(port) => port,
        Err(err) => {
            write_pty_port_status(
                "failed",
                &format!("reason=cannot-open-port\nport={port_name}\nerror={err:#}\n"),
            );
            return Err(err)
                .with_context(|| format!("failed to open the console port '{port_name}'"));
        }
    };
    write_pty_port_status("starting", &format!("port={port_name}\n"));
    trace_event_from_env(
        "guest",
        "console-port-open",
        &format!("port={port_name} direction=guest-to-host"),
    );
    if let Some(device) = port.device_path() {
        write_pty_port_status(
            "ready",
            &format!(
                "port={port_name}\ndevice={}\npump=console-port\n",
                device.display()
            ),
        );
    }
    let pty = Pty::open().context("failed to open the console-port session PTY")?;
    apply_launcher_terminfo(pty.master.as_raw_fd(), modes.launcher_terminfo)?;
    let effective_size = apply_initial_winsize(pty.master.as_raw_fd(), None)?;
    let child = spawn_pty_child(&pty, command, identity, permissions, drop_to_identity)?;
    let mut terminal_state = TerminalState::new(effective_size);
    match serve_attached_client_over_port(
        &pty.master,
        child,
        &mut port,
        &mut terminal_state,
        attach_profile,
        modes.pty_forwarding,
        false,
    )? {
        ClientResult::ChildExited(code) => exit_status::report_and_exit(code),
        _ => run_port_event_loop(
            pty.master,
            child,
            port,
            terminal_state,
            attach_profile,
            modes.pty_forwarding,
        ),
    }
}

/// Announce the console-port pump on the status channel, so the host's readiness
/// gate has a fact to read instead of a guest vsock socket that this arm never
/// binds (map `pty-on-console`, ticket 02's host half).
fn write_pty_port_status(state: &str, detail: &str) {
    let path =
        std::path::Path::new(crate::guest_init::components::env::RUN_DIR).join("pty-port.status");
    if let Some(parent) = path.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        eprintln!(
            "cang-guest-init: failed to create '{}': {err}",
            parent.display()
        );
        return;
    }
    if let Err(err) = std::fs::write(&path, format!("state={state}\n{detail}")) {
        eprintln!(
            "cang-guest-init: failed to write '{}': {err}",
            path.display()
        );
    }
}

/// Wait on the console port alone: the host owns the listener, so the only
/// thing to wait for is the port waking up or the host going away.
fn run_port_event_loop(
    master: File,
    child: libc::pid_t,
    mut port: PortTransport,
    mut terminal_state: TerminalState,
    attach_profile: bool,
    pty_forwarding_mode: PtyForwardingMode,
) -> Result<()> {
    let fd_env = fdwatch::ProcFdEnv;
    let mut fd_watch = fdwatch::FdWatch::new(fdwatch::DEFAULT_WATCH_INTERVAL);
    // The session that just ended left no greeting behind: park one, so a client
    // that arrives later is greeted without having to wake the pump first (the
    // worker relay strips its preamble, so it has nothing else to say yet).
    let mut greeting_pending = true;
    queue_greeting(&mut port)?;
    loop {
        if let Some(tick) = fd_watch.poll(Instant::now(), &fd_env) {
            fdwatch::record_and_warn(&tick);
        }
        if let Some(code) = reap_child(child)? {
            exit_status::report_and_exit(code);
        }
        let mut fds = [
            libc::pollfd {
                fd: port.as_raw_fd(),
                events: port.poll_events(),
                revents: 0,
            },
            libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc =
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, POLL_TIMEOUT_MS) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("console port session poll failed");
        }
        if fds[1].revents & libc::POLLIN != 0 {
            drain_detached_pty_output(master.as_raw_fd(), &mut terminal_state)?;
        }
        if fds[0].revents != 0 {
            let result = serve_attached_client_over_port(
                &master,
                child,
                &mut port,
                &mut terminal_state,
                attach_profile,
                pty_forwarding_mode,
                greeting_pending,
            )?;
            match result {
                ClientResult::Detached => {
                    // The session consumed the greeting; park a fresh one for
                    // whoever attaches next, then keep the payload running.
                    queue_greeting(&mut port)?;
                    greeting_pending = true;
                    continue;
                }
                ClientResult::Idle => {
                    // Nothing was served - a client that vanished without a
                    // detach makes the relay send one, and that stray detach
                    // lands here. The greeting parked for the next client is
                    // untouched, so parking another would duplicate it.
                    greeting_pending = true;
                    continue;
                }
                ClientResult::ChildExited(code) => exit_status::report_and_exit(code),
                ClientResult::Takeover(_) => {
                    unreachable!("the console port has no takeover path")
                }
            }
        }
    }
}

/// The control-port's post-start handshake: greet the host with `Hello` and wait
/// for its `Attach`, the way the vsock session does. A `Resize` before `Attach`
/// is applied and the wait continues; `Detach` or a closed host ends it.
/// Leave the pump's greeting in the port's outbound stream.
///
/// This is the only thing that tells a client the pump is alive, and the pump can
/// only greet when it is *entered* - which happens when the port has readable
/// data. A client that arrives after a detach has nothing to say yet (the worker
/// relay strips its preamble), so the pump keeps a greeting parked in the port
/// while it is idle: without it, a second `cang attach` to the same task waited
/// for a `Hello` that the pump had no reason to send.
fn queue_greeting(port: &mut PortTransport) -> Result<()> {
    port.queue_frame(&Frame::Hello {
        version: PROTOCOL_VERSION,
    })?;
    if port.flush_queued()? == PortFlush::Stalled {
        trace_event_from_env(
            "guest",
            "console-port-stall",
            &format!(
                "phase=handshake stalls={} queued={}",
                port.stalls(),
                port.queued_bytes()
            ),
        );
    }
    trace_event_from_env("guest", "hello", "direction=guest-to-host-port");
    Ok(())
}

fn port_post_start_handshake(
    master: &File,
    port: &mut PortTransport,
    terminal_state: &mut TerminalState,
    greeting_pending: bool,
) -> Result<bool> {
    if !greeting_pending {
        queue_greeting(port)?;
    }
    let mut frames: Vec<Frame> = Vec::new();
    loop {
        frames.clear();
        match port.read_frames(&mut frames)? {
            PortRead::HostGone => return Ok(false),
            PortRead::Frames | PortRead::WouldBlock => {}
        }
        for frame in frames.drain(..) {
            match frame {
                Frame::Attach => {
                    trace_event_from_env("guest", "attach", "direction=host-to-guest-port");
                    return Ok(true);
                }
                Frame::Resize { rows, cols } => {
                    trace_event_from_env(
                        "guest",
                        "resize",
                        &format!("direction=host-to-guest-post-start rows={rows} cols={cols}"),
                    );
                    set_winsize(master.as_raw_fd(), rows, cols)
                        .context("failed to size the console-port handshake PTY")?;
                    terminal_state.resize(PtySize { rows, cols });
                }
                Frame::Detach => {
                    trace_event_from_env("guest", "detach", "direction=host-to-guest-port");
                    return Ok(false);
                }
                other => trace_event_from_env(
                    "guest",
                    "console-port-unexpected-frame",
                    &format!("phase=handshake frame={other:?}"),
                ),
            }
        }
        let mut fds = [libc::pollfd {
            fd: port.as_raw_fd(),
            events: port.poll_events(),
            revents: 0,
        }];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, POLL_TIMEOUT_MS) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("console port handshake poll failed");
        }
    }
}

/// The attached session over a console port: one poll set over the port, the
/// PTY reader channel keeps its own thread and the depth-4 queue.
fn serve_attached_client_over_port(
    master: &File,
    child: libc::pid_t,
    port: &mut PortTransport,
    terminal_state: &mut TerminalState,
    attach_profile: bool,
    pty_forwarding_mode: PtyForwardingMode,
    greeting_pending: bool,
) -> Result<ClientResult> {
    if !port_post_start_handshake(master, port, terminal_state, greeting_pending)? {
        // The host went away before it attached: nothing to serve, and the
        // greeting parked for it is still there.
        return Ok(ClientResult::Idle);
    }
    crate::guest_init::runtime::priority::prioritise_current_thread(
        "session-pty-port-pump",
        crate::guest_init::runtime::priority::INTERACTIVE_NICE,
    );
    let mut profiler = GuestAttachProfiler::new(attach_profile);
    let reader_stats = Arc::new(attach_profile::PtyReaderStats::new());
    let (chunk_sender, chunk_receiver) = mpsc::sync_channel(ATTACHED_PTY_READER_QUEUE_DEPTH);
    let reader =
        AttachedPtyReader::spawn(duplicate_file(master)?, chunk_sender, reader_stats.clone())?;
    let mut pty_input = PtyInputThread::spawn(master)?;
    let fd_env = fdwatch::ProcFdEnv;
    let mut fd_watch = fdwatch::FdWatch::new(fdwatch::DEFAULT_WATCH_INTERVAL);
    let mut frames: Vec<Frame> = Vec::new();
    let mut host_gone = false;
    loop {
        if let Some(tick) = fd_watch.poll(Instant::now(), &fd_env) {
            fdwatch::record_and_warn(&tick);
        }
        // Input first: a resize must land before the next output batch.
        frames.clear();
        match port.read_frames(&mut frames)? {
            PortRead::HostGone => host_gone = true,
            PortRead::Frames | PortRead::WouldBlock => {}
        }
        for frame in frames.drain(..) {
            match frame {
                Frame::Data(data) => {
                    trace_data_from_env("guest", "host-to-guest-pty-input", &data);
                    // Handed to the input thread, which may block on the PTY
                    // without stopping this loop.
                    pty_input.data(data);
                }
                Frame::Resize { rows, cols } => {
                    trace_event_from_env(
                        "guest",
                        "resize",
                        &format!("direction=host-to-guest-attached rows={rows} cols={cols}"),
                    );
                    pty_input.resize(rows, cols);
                    terminal_state.resize(PtySize { rows, cols });
                }
                Frame::Detach => {
                    trace_event_from_env("guest", "detach", "direction=host-to-guest");
                    host_gone = true;
                }
                Frame::Attach => {
                    trace_event_from_env("guest", "console-port-attach", "direction=host-to-guest");
                }
                other => trace_event_from_env(
                    "guest",
                    "console-port-unexpected-frame",
                    &format!("frame={other:?}"),
                ),
            }
        }
        if host_gone {
            let _ = profiler.report_to(&mut std::io::stderr().lock());
            finish_attach_profile(&mut profiler, &reader_stats);
            reader.shutdown(chunk_receiver);
            pty_input.shutdown();
            return Ok(ClientResult::Detached);
        }

        let first_chunk =
            match chunk_receiver.recv_timeout(Duration::from_millis(POLL_TIMEOUT_MS as u64)) {
                Ok(chunk) => {
                    profiler.record_pty_readable();
                    Some(chunk)
                }
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => Some(AttachedPtyChunk::Eof),
            };
        let batch = coalesce_attached_pty_output(
            &chunk_receiver,
            first_chunk,
            ATTACHED_PTY_COALESCE_MAX_BYTES,
        );
        let drained = batch.chunks > 0;
        if drained {
            profiler.record_pty_drain(
                batch.chunks,
                batch.stop == AttachedPtyCoalesceStop::Empty,
                batch.stop == AttachedPtyCoalesceStop::ByteBound,
            );
        }

        if let Some(code) = reap_child(child)? {
            forward_attached_pty_batch(
                &batch,
                port,
                terminal_state,
                &mut profiler,
                pty_forwarding_mode,
            );
            final_drain_attached_pty_output(
                &chunk_receiver,
                port,
                terminal_state,
                &mut profiler,
                pty_forwarding_mode,
            );
            let _ = write_frame(port, &Frame::Exit { code });
            let _ = port.flush_queued();
            finish_attach_profile(&mut profiler, &reader_stats);
            reader.shutdown(chunk_receiver);
            pty_input.shutdown();
            return Ok(ClientResult::ChildExited(code));
        }

        if drained {
            trace_event_from_env(
                "guest",
                "pty_burst",
                &format!(
                    "direction=pty-to-guest-init bytes={} chunks={} stop={}",
                    batch.bytes.len(),
                    batch.chunks,
                    batch.stop.as_trace_value()
                ),
            );
            forward_attached_pty_batch(
                &batch,
                port,
                terminal_state,
                &mut profiler,
                pty_forwarding_mode,
            );
        }
        // One attempt per round; a stall is counted by the transport and the
        // poll below waits for POLLOUT to retry it.
        let flushed = port.flush_queued()?;
        if flushed == PortFlush::Stalled {
            trace_event_from_env(
                "guest",
                "console-port-stall",
                &format!(
                    "direction=guest-to-host stalls={} queued={}",
                    port.stalls(),
                    port.queued_bytes()
                ),
            );
        }

        let mut fds = [libc::pollfd {
            fd: port.as_raw_fd(),
            events: port.poll_events(),
            revents: 0,
        }];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, POLL_TIMEOUT_MS) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("console port session poll failed");
        }
    }
}

fn run_event_loop(
    master: File,
    child: libc::pid_t,
    listener: VsockListener,
    mut terminal_state: TerminalState,
    attach_profile: bool,
    pty_forwarding_mode: PtyForwardingMode,
) -> Result<()> {
    let fd_env = fdwatch::ProcFdEnv;
    let mut fd_watch = fdwatch::FdWatch::new(fdwatch::DEFAULT_WATCH_INTERVAL);
    loop {
        if let Some(tick) = fd_watch.poll(Instant::now(), &fd_env) {
            fdwatch::record_and_warn(&tick);
        }
        if let Some(code) = reap_child(child)? {
            // The session ended while nobody was attached, so the status is
            // reported to the VMM instead of to an attach client.
            exit_status::report_and_exit(code);
        }
        let mut fds = [
            libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc =
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, POLL_TIMEOUT_MS) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("managed session poll failed");
        }
        if fds[1].revents & libc::POLLIN != 0 {
            drain_detached_pty_output(master.as_raw_fd(), &mut terminal_state)?;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let client = listener.accept()?;
            match serve_session_clients(
                &master,
                child,
                client,
                &listener,
                &mut terminal_state,
                attach_profile,
                pty_forwarding_mode,
            )? {
                // The port's `Idle` cannot originate here (this is the vsock
                // path), but it means the same thing as `Detached`: wait for the
                // next client.
                ClientResult::Detached | ClientResult::Idle => continue,
                ClientResult::ChildExited(code) => exit_status::report_and_exit(code),
                ClientResult::Takeover(_) => {
                    unreachable!("a forced takeover is served, not returned")
                }
            }
        }
    }
}

#[derive(Debug)]
enum ClientResult {
    /// A served session ended; the session's greeting is spent, so a new one
    /// must be parked before the next client can attach.
    Detached,
    /// The post-start handshake ended before any session was served (the host
    /// went away, or a stray detach arrived). A greeting is already parked, and
    /// parking another would leave a second `Hello` in the client's stream.
    Idle,
    ChildExited(i32),
    /// `cang attach --force` took the session over from the client that held it.
    /// The new client has only been told the session was busy, so it still needs
    /// the post-start handshake before it can be served.
    Takeover(File),
}

/// PTY input for the console-port session, on its own thread.
///
/// Writing host input into the pty can block (a payload that stops reading fills
/// the buffer), and the pump must not block there: it is the only thing that
/// forwards output, reaps the payload and reports its exit. The vsock arm has
/// always done this with a dedicated input thread; the port arm now matches it.
/// The channel is unbounded so the pump can never park on the hand-off; in
/// practice it holds what the transport has already buffered.
enum PtyInput {
    Data(Vec<u8>),
    Resize { rows: u16, cols: u16 },
}

struct PtyInputThread {
    sender: mpsc::Sender<PtyInput>,
    handle: Option<thread::JoinHandle<()>>,
}

impl PtyInputThread {
    fn spawn(master: &File) -> Result<Self> {
        let mut writer = duplicate_file(master)?;
        let (sender, receiver) = mpsc::channel::<PtyInput>();
        let handle = thread::Builder::new()
            .name("session-pty-port-input".to_owned())
            .spawn(move || {
                crate::guest_init::runtime::priority::prioritise_current_thread(
                    "session-pty-port-input",
                    crate::guest_init::runtime::priority::INTERACTIVE_NICE,
                );
                while let Ok(frame) = receiver.recv() {
                    match frame {
                        PtyInput::Data(data) => {
                            if let Err(err) = write_all_retrying_would_block(&mut writer, &data) {
                                eprintln!(
                                    "cang-guest-init: failed to write session PTY input: {err:#}"
                                );
                                return;
                            }
                        }
                        PtyInput::Resize { rows, cols } => {
                            if let Err(err) = set_winsize(writer.as_raw_fd(), rows, cols) {
                                eprintln!(
                                    "cang-guest-init: failed to size the session PTY: {err:#}"
                                );
                                return;
                            }
                        }
                    }
                }
            })
            .context("failed to spawn the console-port PTY input thread")?;
        Ok(Self {
            sender,
            handle: Some(handle),
        })
    }

    fn data(&self, data: Vec<u8>) {
        let _ = self.sender.send(PtyInput::Data(data));
    }

    fn resize(&self, rows: u16, cols: u16) {
        let _ = self.sender.send(PtyInput::Resize { rows, cols });
    }

    /// Stop handing input over. The thread is deliberately *not* joined: it may
    /// be parked in a write to a PTY whose payload stopped reading, and waiting
    /// for it would put the pump back where it started.
    fn shutdown(&mut self) {
        let (dead_sender, _dead_receiver) = mpsc::channel();
        let _ = std::mem::replace(&mut self.sender, dead_sender);
        self.handle.take(); // dropped, not joined: it ends with the process
    }
}

/// Serve a client through its post-start handshake and attached session, and
/// keep serving whatever client takes the session over from it.
fn serve_session_clients(
    master: &File,
    child: libc::pid_t,
    mut client: File,
    listener: &VsockListener,
    terminal_state: &mut TerminalState,
    attach_profile: bool,
    pty_forwarding_mode: PtyForwardingMode,
) -> Result<ClientResult> {
    loop {
        match serve_client(
            master,
            child,
            client,
            listener,
            terminal_state,
            attach_profile,
            pty_forwarding_mode,
        )? {
            ClientResult::Takeover(next_client) => client = next_client,
            result => return Ok(result),
        }
    }
}

fn serve_client(
    master: &File,
    child: libc::pid_t,
    mut client: File,
    listener: &VsockListener,
    terminal_state: &mut TerminalState,
    attach_profile: bool,
    pty_forwarding_mode: PtyForwardingMode,
) -> Result<ClientResult> {
    write_frame(
        &mut client,
        &Frame::Hello {
            version: PROTOCOL_VERSION,
        },
    )?;
    if !read_post_start_attach_request(master, &mut client, terminal_state)? {
        return Ok(ClientResult::Detached);
    }
    drain_detached_pty_output(master.as_raw_fd(), terminal_state)?;
    let restore = terminal_state.render_restore();
    if !restore.is_empty() {
        trace_data_from_env("guest", "restore-to-host-output", &restore);
        write_frame(&mut client, &Frame::Data(restore))?;
    }
    let foreground_pgid = unsafe { libc::tcgetpgrp(master.as_raw_fd()) };
    if foreground_pgid < 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to read managed PTY foreground process group");
    }
    if unsafe { libc::kill(-foreground_pgid, libc::SIGWINCH) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to request managed PTY foreground redraw");
    }
    serve_attached_client(
        master,
        child,
        client,
        listener,
        terminal_state,
        attach_profile,
        pty_forwarding_mode,
    )
}

fn read_post_start_attach_request<T>(
    master: &File,
    client: &mut T,
    terminal_state: &mut TerminalState,
) -> Result<bool>
where
    T: Read + Write,
{
    loop {
        match read_frame(client)? {
            Some(Frame::Attach) => {
                trace_event_from_env("guest", "attach", "direction=host-to-guest-post-start");
                return Ok(true);
            }
            Some(Frame::Resize { rows, cols }) => {
                trace_event_from_env(
                    "guest",
                    "resize",
                    &format!("direction=host-to-guest-post-start rows={rows} cols={cols}"),
                );
                let size = PtySize { rows, cols };
                set_winsize(master.as_raw_fd(), rows, cols)?;
                terminal_state.resize(size);
            }
            Some(Frame::Detach) | None => return Ok(false),
            Some(frame) => {
                write_frame(
                    client,
                    &Frame::Error(format!("expected attach frame, got {frame:?}")),
                )?;
                return Ok(false);
            }
        }
    }
}

fn serve_attached_client(
    master: &File,
    child: libc::pid_t,
    mut client: File,
    listener: &VsockListener,
    terminal_state: &mut TerminalState,
    attach_profile: bool,
    pty_forwarding_mode: PtyForwardingMode,
) -> Result<ClientResult> {
    crate::guest_init::runtime::priority::prioritise_current_thread(
        "session-pty-pump",
        crate::guest_init::runtime::priority::INTERACTIVE_NICE,
    );
    let mut profiler = GuestAttachProfiler::new(attach_profile);
    let active = Arc::new(AtomicBool::new(true));
    let reader_active = active.clone();
    let (resize_tx, resize_rx) = mpsc::channel();
    let mut client_reader = client.try_clone()?;
    let mut pty_writer = duplicate_file(master)?;
    let input_thread = thread::spawn(move || -> Result<()> {
        crate::guest_init::runtime::priority::prioritise_current_thread(
            "session-pty-input",
            crate::guest_init::runtime::priority::INTERACTIVE_NICE,
        );
        while reader_active.load(Ordering::SeqCst) {
            match read_frame(&mut client_reader)? {
                Some(Frame::Data(data)) => {
                    trace_data_from_env("guest", "host-to-guest-pty-input", &data);
                    write_all_retrying_would_block(&mut pty_writer, &data)?;
                }
                Some(Frame::Resize { rows, cols }) => {
                    trace_event_from_env(
                        "guest",
                        "resize",
                        &format!("direction=host-to-guest-attached rows={rows} cols={cols}"),
                    );
                    set_winsize(pty_writer.as_raw_fd(), rows, cols)?;
                    let _ = resize_tx.send(PtySize { rows, cols });
                }
                Some(Frame::Detach) | None => {
                    trace_event_from_env("guest", "detach", "direction=host-to-guest");
                    break;
                }
                Some(Frame::Attach) => {
                    trace_event_from_env("guest", "attach", "direction=host-to-guest-attached");
                }
                Some(frame) => bail!("unexpected attach client frame: {frame:?}"),
            }
        }
        reader_active.store(false, Ordering::SeqCst);
        Ok(())
    });

    let reader_stats = Arc::new(attach_profile::PtyReaderStats::new());
    let (chunk_sender, chunk_receiver) = mpsc::sync_channel(ATTACHED_PTY_READER_QUEUE_DEPTH);
    let reader =
        AttachedPtyReader::spawn(duplicate_file(master)?, chunk_sender, reader_stats.clone())?;
    let fd_env = fdwatch::ProcFdEnv;
    let mut fd_watch = fdwatch::FdWatch::new(fdwatch::DEFAULT_WATCH_INTERVAL);
    while active.load(Ordering::SeqCst) {
        if let Some(tick) = fd_watch.poll(Instant::now(), &fd_env) {
            fdwatch::record_and_warn(&tick);
        }
        apply_pending_resizes(&resize_rx, terminal_state);

        let first_chunk =
            match chunk_receiver.recv_timeout(Duration::from_millis(POLL_TIMEOUT_MS as u64)) {
                Ok(chunk) => {
                    profiler.record_pty_readable();
                    Some(chunk)
                }
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => Some(AttachedPtyChunk::Eof),
            };
        let batch = coalesce_attached_pty_output(
            &chunk_receiver,
            first_chunk,
            ATTACHED_PTY_COALESCE_MAX_BYTES,
        );
        let drained = batch.chunks > 0;
        if drained {
            profiler.record_pty_drain(
                batch.chunks,
                batch.stop == AttachedPtyCoalesceStop::Empty,
                batch.stop == AttachedPtyCoalesceStop::ByteBound,
            );
        }

        if let Some(code) = reap_child(child)? {
            forward_attached_pty_batch(
                &batch,
                &mut client,
                terminal_state,
                &mut profiler,
                pty_forwarding_mode,
            );
            final_drain_attached_pty_output(
                &chunk_receiver,
                &mut client,
                terminal_state,
                &mut profiler,
                pty_forwarding_mode,
            );
            let _ = write_frame(&mut client, &Frame::Exit { code });
            finish_attach_profile(&mut profiler, &reader_stats);
            stop_client_input(&active, client.as_raw_fd(), input_thread);
            reader.shutdown(chunk_receiver);
            return Ok(ClientResult::ChildExited(code));
        }

        let mut listener_fds = [libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        let rc = unsafe { libc::poll(listener_fds.as_mut_ptr(), 1, 0) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("managed session client poll failed");
        }
        if rc > 0
            && listener_fds[0].revents & libc::POLLIN != 0
            && let Ok(mut extra_client) = listener.accept()
        {
            let _ = write_frame(&mut extra_client, &Frame::Busy);
            if forced_takeover_requested(&mut extra_client)? {
                trace_event_from_env("guest", "force-attach", "direction=host-to-guest-takeover");
                let _ = write_frame(&mut client, &Frame::Detach);
                forward_attached_pty_batch(
                    &batch,
                    &mut client,
                    terminal_state,
                    &mut profiler,
                    pty_forwarding_mode,
                );
                apply_pending_resizes(&resize_rx, terminal_state);
                finish_attach_profile(&mut profiler, &reader_stats);
                stop_client_input(&active, client.as_raw_fd(), input_thread);
                reader.shutdown(chunk_receiver);
                return Ok(ClientResult::Takeover(extra_client));
            }
        }

        if !drained {
            continue;
        }
        trace_event_from_env(
            "guest",
            "pty_burst",
            &format!(
                "direction=pty-to-guest-init bytes={} chunks={} stop={}",
                batch.bytes.len(),
                batch.chunks,
                batch.stop.as_trace_value()
            ),
        );
        if !forward_and_record_pty_output(
            &batch.bytes,
            &mut client,
            terminal_state,
            &mut profiler,
            pty_forwarding_mode,
        ) {
            break;
        }
    }
    apply_pending_resizes(&resize_rx, terminal_state);
    let _ = profiler.report_to(&mut std::io::stderr().lock());
    stop_client_input(&active, client.as_raw_fd(), input_thread);
    Ok(ClientResult::Detached)
}

/// PTY output that has been normalized and written to the attach client.
struct ForwardedPtyOutput {
    parser_bytes: Vec<u8>,
    write_succeeded: bool,
    normalize_elapsed: Duration,
}

/// One chunk of PTY output handed from the reader thread to the session loop.
#[derive(Debug)]
enum AttachedPtyChunk {
    Data(Vec<u8>),
    Eof,
    /// The reader could not continue; the reason is recorded as a trace event.
    Failed,
}

/// Why the session loop stopped coalescing queued output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachedPtyCoalesceStop {
    /// Nothing more was queued at that instant.
    Empty,
    /// The coalesce byte bound was reached; more output may still be queued.
    ByteBound,
    /// The reader thread reported the end of the PTY stream.
    Ended,
}

impl AttachedPtyCoalesceStop {
    fn as_trace_value(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::ByteBound => "byte_bound",
            Self::Ended => "ended",
        }
    }
}

/// Output coalesced into one attach frame.
#[derive(Debug)]
struct AttachedPtyBatch {
    bytes: Vec<u8>,
    chunks: usize,
    stop: AttachedPtyCoalesceStop,
}

/// A thread parked in `read(2)` on the PTY master, plus the pipe that stops it.
///
/// The session loop used to drain at most a few reads itself and then normalize,
/// parse and write one frame before reading again, which left the master idle
/// between reads. A reader thread that does nothing but read keeps the tty
/// drained - a plain `script(1)` loop reads the same kernel PTY at several
/// hundred MB/s - so the loop's per-byte work overlaps the next read instead of
/// stalling it.
struct AttachedPtyReader {
    stop: Option<File>,
    handle: Option<thread::JoinHandle<()>>,
}

impl AttachedPtyReader {
    fn spawn(
        master: File,
        chunks: mpsc::SyncSender<AttachedPtyChunk>,
        stats: Arc<attach_profile::PtyReaderStats>,
    ) -> Result<Self> {
        let mut fds = [0; 2];
        // SAFETY: `pipe2` fills two descriptor numbers that this call then owns.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to create attached PTY reader stop pipe");
        }
        let stop_read = unsafe { File::from_raw_fd(fds[0]) };
        let stop_write = unsafe { File::from_raw_fd(fds[1]) };
        let handle = thread::Builder::new()
            .name("cang-pty-reader".to_owned())
            .spawn(move || attached_pty_reader_loop(master, stop_read, chunks, stats))
            .context("failed to spawn attached PTY reader")?;
        Ok(Self {
            stop: Some(stop_write),
            handle: Some(handle),
        })
    }

    /// Stop the reader and wait for it.
    ///
    /// The queue is dropped first because the reader can be parked in
    /// `Sender::send` when the session ends with a full queue, and only a
    /// disconnected receiver wakes that; the stop pipe covers the case where it
    /// is parked in `poll`.
    fn shutdown(mut self, chunks: mpsc::Receiver<AttachedPtyChunk>) {
        drop(chunks);
        drop(self.stop.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn attached_pty_reader_loop(
    mut master: File,
    stop: File,
    chunks: mpsc::SyncSender<AttachedPtyChunk>,
    stats: Arc<attach_profile::PtyReaderStats>,
) {
    let mut buf = [0u8; IO_BUF_SIZE];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop.as_raw_fd(),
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
            trace_event_from_env("guest", "pty_reader_failed", &format!("reason={err}"));
            let _ = chunks.send(AttachedPtyChunk::Failed);
            return;
        }
        // The stop pipe is the only reason the session drops its write end, so
        // any event on it means this reader is no longer wanted.
        if fds[1].revents != 0 {
            return;
        }
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
            continue;
        }
        let read_started = Instant::now();
        match master.read(&mut buf) {
            Ok(0) => {
                let _ = chunks.send(AttachedPtyChunk::Eof);
                return;
            }
            Ok(n) => {
                stats.record_read(n, read_started.elapsed(), IO_BUF_SIZE);
                if chunks
                    .send(AttachedPtyChunk::Data(buf[..n].to_vec()))
                    .is_err()
                {
                    return;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            // A master whose slave side closed reports `EIO` in place of EOF.
            Err(err) if err.raw_os_error() == Some(libc::EIO) => {
                let _ = chunks.send(AttachedPtyChunk::Eof);
                return;
            }
            Err(err) => {
                trace_event_from_env("guest", "pty_reader_failed", &format!("reason={err}"));
                let _ = chunks.send(AttachedPtyChunk::Failed);
                return;
            }
        }
    }
}

/// Coalesce whatever the reader thread has already queued into one frame.
fn coalesce_attached_pty_output(
    chunks: &mpsc::Receiver<AttachedPtyChunk>,
    first: Option<AttachedPtyChunk>,
    max_bytes: usize,
) -> AttachedPtyBatch {
    let mut bytes = Vec::new();
    let mut coalesced = 0;
    let mut stop = AttachedPtyCoalesceStop::Empty;
    let mut pending = first;
    loop {
        let chunk = match pending.take() {
            Some(chunk) => chunk,
            None => match chunks.try_recv() {
                Ok(chunk) => chunk,
                // An empty queue ends one coalesce round; a disconnected one
                // means the reader is gone and the child's last bytes are queued.
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    stop = AttachedPtyCoalesceStop::Ended;
                    break;
                }
            },
        };
        match chunk {
            AttachedPtyChunk::Data(data) => {
                coalesced += 1;
                bytes.extend_from_slice(&data);
                if bytes.len() >= max_bytes {
                    stop = AttachedPtyCoalesceStop::ByteBound;
                    break;
                }
            }
            AttachedPtyChunk::Eof | AttachedPtyChunk::Failed => {
                stop = AttachedPtyCoalesceStop::Ended;
                break;
            }
        }
    }
    AttachedPtyBatch {
        bytes,
        chunks: coalesced,
        stop,
    }
}

fn forward_attached_pty_batch(
    batch: &AttachedPtyBatch,
    client: &mut impl Write,
    terminal_state: &mut TerminalState,
    profiler: &mut GuestAttachProfiler,
    mode: PtyForwardingMode,
) {
    if batch.bytes.is_empty() {
        return;
    }
    let _ = forward_and_record_pty_output(&batch.bytes, client, terminal_state, profiler, mode);
}

/// Forward whatever the reader thread still hands over once the child exited.
///
/// The child can exit between two reads with its last output still in the
/// master, and the reader thread reports `EIO` in place of EOF, so this drains
/// the queue until the reader reports the end or the bounded wait expires -
/// before the `Exit` frame goes out.
fn final_drain_attached_pty_output(
    chunks: &mpsc::Receiver<AttachedPtyChunk>,
    client: &mut impl Write,
    terminal_state: &mut TerminalState,
    profiler: &mut GuestAttachProfiler,
    mode: PtyForwardingMode,
) {
    let deadline = Instant::now() + FINAL_DRAIN_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        let first = match chunks.recv_timeout(remaining) {
            Ok(chunk) => Some(chunk),
            Err(mpsc::RecvTimeoutError::Timeout) => return,
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(AttachedPtyChunk::Eof),
        };
        let batch = coalesce_attached_pty_output(chunks, first, ATTACHED_PTY_COALESCE_MAX_BYTES);
        if batch.chunks > 0 {
            profiler.record_pty_drain(
                batch.chunks,
                batch.stop == AttachedPtyCoalesceStop::Empty,
                batch.stop == AttachedPtyCoalesceStop::ByteBound,
            );
        }
        forward_attached_pty_batch(&batch, client, terminal_state, profiler, mode);
        if batch.stop == AttachedPtyCoalesceStop::Ended || batch.chunks == 0 {
            return;
        }
    }
}

/// Merge the reader thread's counters into the profile and print it.
fn finish_attach_profile(
    profiler: &mut GuestAttachProfiler,
    reader_stats: &Arc<attach_profile::PtyReaderStats>,
) {
    profiler.merge_pty_reader(&reader_stats.snapshot());
    let _ = profiler.report_to(&mut std::io::stderr().lock());
}

fn forward_and_record_pty_output(
    bytes: &[u8],
    client: &mut impl Write,
    terminal_state: &mut TerminalState,
    profiler: &mut GuestAttachProfiler,
    mode: PtyForwardingMode,
) -> bool {
    let forwarded = normalize_and_write_pty_output(bytes, client, terminal_state, profiler, mode);
    let write_succeeded = forwarded.write_succeeded;
    record_forwarded_pty_output(&forwarded, terminal_state, profiler);
    write_succeeded
}

fn normalize_and_write_pty_output(
    bytes: &[u8],
    client: &mut impl Write,
    terminal_state: &mut TerminalState,
    profiler: &mut GuestAttachProfiler,
    mode: PtyForwardingMode,
) -> ForwardedPtyOutput {
    let normalize_started = Instant::now();
    let normalized = terminal_state.normalize_output(bytes);
    let normalize_elapsed = normalize_started.elapsed();
    match mode {
        PtyForwardingMode::Normalized => {
            trace_data_from_env("guest", "pty-to-host-normalized-output", &normalized);
            let frame_bytes = normalized.len();
            let frame = Frame::Data(normalized);

            let frame_write_started = Instant::now();
            let write_succeeded = write_frame(client, &frame).is_ok();
            profiler.record_frame_write(frame_bytes, frame_write_started.elapsed());

            let Frame::Data(parser_bytes) = frame else {
                unreachable!("live PTY output frame must be data");
            };
            ForwardedPtyOutput {
                parser_bytes,
                write_succeeded,
                normalize_elapsed,
            }
        }
        PtyForwardingMode::RawPassthrough => {
            trace_data_from_env("guest", "pty-to-host-raw-output", bytes);
            trace_data_from_env("guest", "pty-to-parser-normalized-output", &normalized);
            let frame_bytes = bytes.len();
            let frame = Frame::Data(bytes.to_vec());

            let frame_write_started = Instant::now();
            let write_succeeded = write_frame(client, &frame).is_ok();
            profiler.record_frame_write(frame_bytes, frame_write_started.elapsed());

            ForwardedPtyOutput {
                parser_bytes: normalized,
                write_succeeded,
                normalize_elapsed,
            }
        }
    }
}

fn record_forwarded_pty_output(
    forwarded: &ForwardedPtyOutput,
    terminal_state: &mut TerminalState,
    profiler: &mut GuestAttachProfiler,
) {
    let parser_started = Instant::now();
    terminal_state.record_normalized_output(&forwarded.parser_bytes);
    let parser_elapsed = parser_started.elapsed();
    profiler.record_terminal_processing(forwarded.normalize_elapsed, parser_elapsed);
}

fn apply_pending_resizes(resize_rx: &mpsc::Receiver<PtySize>, terminal_state: &mut TerminalState) {
    while let Ok(size) = resize_rx.try_recv() {
        trace_event_from_env(
            "guest",
            "resize",
            &format!(
                "direction=applied-to-terminal-state rows={} cols={}",
                size.rows, size.cols
            ),
        );
        terminal_state.resize(size);
    }
}

fn stop_client_input(
    active: &AtomicBool,
    client_fd: RawFd,
    input_thread: thread::JoinHandle<Result<()>>,
) {
    active.store(false, Ordering::SeqCst);
    let _ = unsafe { libc::shutdown(client_fd, libc::SHUT_RDWR) };
    let _ = input_thread.join();
}

fn write_all_retrying_would_block(file: &mut File, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        match file.write(data) {
            Ok(0) => bail!("failed to write PTY input: zero-length write"),
            Ok(n) => data = &data[n..],
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                poll_fd(
                    file.as_raw_fd(),
                    libc::POLLOUT,
                    PTY_INPUT_WRITE_POLL_TIMEOUT_MS,
                )
                .context("failed waiting for managed PTY input to become writable")?;
            }
            Err(err) => return Err(err).context("failed to write PTY input"),
        }
    }
    Ok(())
}

fn drain_detached_pty_output(master_fd: RawFd, terminal_state: &mut TerminalState) -> Result<()> {
    let mut file = duplicate_fd(master_fd)?;
    set_nonblocking(file.as_raw_fd(), true)?;
    let result = drain_nonblocking(&mut file, terminal_state);
    let restore_result = set_nonblocking(file.as_raw_fd(), false);
    result.and(restore_result)
}

fn drain_nonblocking(file: &mut File, terminal_state: &mut TerminalState) -> Result<()> {
    let mut buf = [0u8; IO_BUF_SIZE];
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                trace_data_from_env("guest", "pty-to-detached-state", &buf[..n]);
                terminal_state.record_output(&buf[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(err) => return Err(err).context("failed to drain detached PTY output"),
        }
    }
}

fn poll_fd(fd: RawFd, events: i16, timeout_ms: i32) -> Result<()> {
    loop {
        let mut pollfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("poll failed");
        }
        if rc == 0 {
            continue;
        }
        if pollfd.revents & libc::POLLNVAL != 0 {
            bail!("polled invalid fd");
        }
        if pollfd.revents & libc::POLLERR != 0 {
            bail!("polled fd reported error");
        }
        if pollfd.revents & libc::POLLHUP != 0 && pollfd.revents & events == 0 {
            bail!("polled fd hung up");
        }
        if pollfd.revents & events != 0 {
            return Ok(());
        }
    }
}

fn reap_child(child: libc::pid_t) -> Result<Option<i32>> {
    let mut status = 0;
    let rc = unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) };
    if rc == 0 {
        return Ok(None);
    }
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ECHILD) {
            return Ok(Some(0));
        }
        return Err(err).context("failed to wait for managed session child");
    }
    Ok(Some(exit_status::wait_status_code(status)))
}

struct Pty {
    master: File,
    slave_path: String,
}

impl Pty {
    fn open() -> Result<Self> {
        let fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("failed to open PTY master");
        }
        if unsafe { libc::grantpt(fd) } != 0 {
            return Err(std::io::Error::last_os_error()).context("failed to grant PTY slave");
        }
        if unsafe { libc::unlockpt(fd) } != 0 {
            return Err(std::io::Error::last_os_error()).context("failed to unlock PTY slave");
        }
        let mut buf = vec![0i8; 256];
        if unsafe { libc::ptsname_r(fd, buf.as_mut_ptr(), buf.len()) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to resolve PTY slave path");
        }
        let cstr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
        Ok(Self {
            master: unsafe { File::from_raw_fd(fd) },
            slave_path: cstr.to_string_lossy().into_owned(),
        })
    }
}

fn spawn_pty_child(
    pty: &Pty,
    command: &[String],
    identity: &DevIdentity,
    permissions: GuestPermissions,
    drop_to_identity: bool,
) -> Result<libc::pid_t> {
    // Resolved before the `fork`: the child applies a decision, it does not read
    // the environment or call `sysconf`.
    let bounds = process::WorkloadBounds::prepare();
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        bail!(
            "failed to fork managed session child: {}",
            std::io::Error::last_os_error()
        );
    }
    if pid == 0 {
        // The workload subtree inherits the supervisor's OOM score and its full CPU
        // set, so it has to become killable and take the reserved-cores mask: the
        // guest needs a victim, and the interactive path needs cores.
        if let Err(err) = bounds.apply() {
            eprintln!("cang-guest-init: managed session child bounds not applied: {err}");
        }
        let code = child_main(
            &pty.slave_path,
            command,
            identity,
            permissions,
            drop_to_identity,
        );
        std::process::exit(code);
    }
    Ok(pid)
}

fn child_main(
    slave_path: &str,
    command: &[String],
    identity: &DevIdentity,
    permissions: GuestPermissions,
    drop_to_identity: bool,
) -> i32 {
    if let Err(err) =
        child_main_result(slave_path, command, identity, permissions, drop_to_identity)
    {
        eprintln!("cang-guest-init managed session child: {err:#}");
        127
    } else {
        0
    }
}

fn child_main_result(
    slave_path: &str,
    command: &[String],
    identity: &DevIdentity,
    permissions: GuestPermissions,
    drop_to_identity: bool,
) -> Result<()> {
    if unsafe { libc::setsid() } < 0 {
        return Err(std::io::Error::last_os_error()).context("failed to create managed session");
    }
    let slave = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(slave_path)
        .with_context(|| format!("failed to open PTY slave {slave_path}"))?;
    if unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSCTTY, 0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("failed to set controlling PTY");
    }
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        if unsafe { libc::dup2(slave.as_raw_fd(), fd) } < 0 {
            return Err(std::io::Error::last_os_error()).context("failed to wire PTY stdio");
        }
    }
    if drop_to_identity {
        process::drop_to_identity_and_exec(identity, permissions, command)
    } else {
        process::exec_command(command)
    }
}

fn apply_initial_winsize(fd: RawFd, initial_size: Option<PtySize>) -> Result<PtySize> {
    let effective_size = initial_size.unwrap_or_default();
    set_winsize(fd, effective_size.rows, effective_size.cols)?;
    Ok(effective_size)
}

/// Configure the payload's PTY for a command launch from a script.
///
/// `OPOST` is what turns a payload's `\n` into `\r\n` on the caller's stdout,
/// and `ECHO` is what copies a piped stdin back into that stdout before the
/// payload reads it, so a launcher turns both off and leaves the terminal
/// session's defaults alone.
fn apply_launcher_terminfo(fd: RawFd, launcher_terminfo: LauncherTerminfo) -> Result<()> {
    if launcher_terminfo == LauncherTerminfo::Terminal {
        return Ok(());
    }
    let mut settings = unsafe { std::mem::zeroed::<libc::termios>() };
    if unsafe { libc::tcgetattr(fd, &mut settings) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to read managed PTY launcher termios");
    }
    settings.c_oflag &= !libc::OPOST;
    settings.c_lflag &= !libc::ECHO;
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &settings) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to configure managed PTY launcher termios");
    }
    Ok(())
}

fn set_winsize(fd: RawFd, rows: u16, cols: u16) -> Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) } != 0 {
        return Err(std::io::Error::last_os_error()).context("failed to resize managed PTY");
    }
    Ok(())
}

fn duplicate_file(file: &File) -> Result<File> {
    duplicate_fd(file.as_raw_fd())
}

fn duplicate_fd(fd: RawFd) -> Result<File> {
    let dup = unsafe { libc::dup(fd) };
    if dup < 0 {
        return Err(std::io::Error::last_os_error()).context("failed to duplicate fd");
    }
    Ok(unsafe { File::from_raw_fd(dup) })
}

fn set_nonblocking(fd: RawFd, enabled: bool) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error()).context("failed to read fd flags");
    }
    let next = if enabled {
        flags | libc::O_NONBLOCK
    } else {
        flags & !libc::O_NONBLOCK
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFL, next) } < 0 {
        return Err(std::io::Error::last_os_error()).context("failed to update fd flags");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guest_init::runtime::attach_profile;
    use std::ffi::{CStr, CString};
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};

    #[test]
    fn launcher_terminfo_defaults_to_a_terminal_session() {
        assert_eq!(
            LauncherTerminfo::from_env_value(None),
            LauncherTerminfo::Terminal
        );
        assert_eq!(
            LauncherTerminfo::from_env_value(Some("0")),
            LauncherTerminfo::Terminal
        );
    }

    #[test]
    fn launcher_terminfo_accepts_the_host_launcher_flag() {
        assert_eq!(
            LauncherTerminfo::from_env_value(Some("1")),
            LauncherTerminfo::DataPipe
        );
    }

    #[test]
    fn launcher_terminfo_leaves_a_terminal_session_line_discipline_alone() {
        let pty = Pty::open().unwrap();
        let before = read_termios(pty.master.as_raw_fd());

        apply_launcher_terminfo(pty.master.as_raw_fd(), LauncherTerminfo::Terminal).unwrap();

        let after = read_termios(pty.master.as_raw_fd());
        assert_eq!(after.c_oflag, before.c_oflag);
        assert_eq!(after.c_lflag, before.c_lflag);
    }

    #[test]
    fn launcher_terminfo_stops_newline_expansion_and_input_echo() {
        let pty = Pty::open().unwrap();
        assert_ne!(
            read_termios(pty.master.as_raw_fd()).c_oflag & libc::OPOST,
            0
        );
        assert_ne!(read_termios(pty.master.as_raw_fd()).c_lflag & libc::ECHO, 0);

        apply_launcher_terminfo(pty.master.as_raw_fd(), LauncherTerminfo::DataPipe).unwrap();

        let settings = read_termios(pty.master.as_raw_fd());
        assert_eq!(settings.c_oflag & libc::OPOST, 0);
        assert_eq!(settings.c_lflag & libc::ECHO, 0);
    }

    fn read_termios(fd: RawFd) -> libc::termios {
        let mut settings = unsafe { std::mem::zeroed::<libc::termios>() };
        assert_eq!(unsafe { libc::tcgetattr(fd, &mut settings) }, 0);
        settings
    }

    #[test]
    fn managed_session_rejects_protocol_mismatch() {
        assert_ne!(
            ManagedSessionConfig {
                port: 1,
                protocol_version: PROTOCOL_VERSION + 1,
                attach_profile: false,
            },
            ManagedSessionConfig {
                port: 1,
                protocol_version: PROTOCOL_VERSION,
                attach_profile: false,
            }
        );
    }

    #[test]
    fn pre_start_detach_is_readiness_only() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || handle_pre_start_client(server));

        assert_eq!(
            read_frame(&mut client).unwrap(),
            Some(Frame::Hello {
                version: PROTOCOL_VERSION
            })
        );
        write_frame(&mut client, &Frame::Detach).unwrap();

        match server.join().unwrap().unwrap() {
            PreStartClientResult::Wait => {}
            PreStartClientResult::Start { .. } => panic!("readiness detach started command"),
        }
    }

    #[test]
    fn pre_start_resize_does_not_start_command() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || handle_pre_start_client(server));

        assert_eq!(
            read_frame(&mut client).unwrap(),
            Some(Frame::Hello {
                version: PROTOCOL_VERSION
            })
        );
        write_frame(
            &mut client,
            &Frame::Resize {
                rows: 40,
                cols: 120,
            },
        )
        .unwrap();
        write_frame(&mut client, &Frame::Detach).unwrap();

        match server.join().unwrap().unwrap() {
            PreStartClientResult::Wait => {}
            PreStartClientResult::Start { .. } => panic!("pre-attach resize started command"),
        }
    }

    #[test]
    fn pre_start_attach_returns_start_with_latest_resize() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || handle_pre_start_client(server));

        assert_eq!(
            read_frame(&mut client).unwrap(),
            Some(Frame::Hello {
                version: PROTOCOL_VERSION
            })
        );
        write_frame(&mut client, &Frame::Resize { rows: 24, cols: 80 }).unwrap();
        write_frame(
            &mut client,
            &Frame::Resize {
                rows: 50,
                cols: 160,
            },
        )
        .unwrap();
        write_frame(&mut client, &Frame::Attach).unwrap();

        match server.join().unwrap().unwrap() {
            PreStartClientResult::Start { initial_size, .. } => {
                assert_eq!(
                    initial_size,
                    Some(PtySize {
                        rows: 50,
                        cols: 160
                    })
                );
            }
            PreStartClientResult::Wait => panic!("real attach did not start command"),
        }
    }

    #[test]
    fn pre_start_invalid_frame_errors_without_starting() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || handle_pre_start_client(server));

        assert_eq!(
            read_frame(&mut client).unwrap(),
            Some(Frame::Hello {
                version: PROTOCOL_VERSION
            })
        );
        write_frame(&mut client, &Frame::Data(b"lost input".to_vec())).unwrap();
        match read_frame(&mut client).unwrap() {
            Some(Frame::Error(message)) => assert!(message.contains("expected attach frame")),
            frame => panic!("expected error frame, got {frame:?}"),
        }

        match server.join().unwrap().unwrap() {
            PreStartClientResult::Wait => {}
            PreStartClientResult::Start { .. } => panic!("invalid pre-start data started command"),
        }
    }

    fn read_pty_winsize(fd: RawFd) -> Result<PtySize> {
        let mut size = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } != 0 {
            return Err(std::io::Error::last_os_error()).context("failed to read PTY winsize");
        }
        Ok(PtySize {
            rows: size.ws_row,
            cols: size.ws_col,
        })
    }

    #[test]
    fn initial_winsize_defaults_kernel_pty_when_missing() {
        let pty = Pty::open().unwrap();

        let effective_size = apply_initial_winsize(pty.master.as_raw_fd(), None).unwrap();

        assert_eq!(effective_size, PtySize::default());
        assert_eq!(
            read_pty_winsize(pty.master.as_raw_fd()).unwrap(),
            PtySize::default()
        );
    }

    #[test]
    fn initial_winsize_preserves_explicit_kernel_pty_size() {
        let pty = Pty::open().unwrap();
        let explicit_size = PtySize {
            rows: 50,
            cols: 160,
        };

        let effective_size =
            apply_initial_winsize(pty.master.as_raw_fd(), Some(explicit_size)).unwrap();

        assert_eq!(effective_size, explicit_size);
        assert_eq!(
            read_pty_winsize(pty.master.as_raw_fd()).unwrap(),
            explicit_size
        );
    }

    #[test]
    fn attached_client_receives_initial_pty_output() {
        let pty = Pty::open().unwrap();
        let slave = pty_slave_cstring(&pty);
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork failed");
        if child == 0 {
            close_inherited_fds();
            let code = write_then_wait_on_pty_slave(&slave, b"primary-da-visible\n");
            // SAFETY: a forked child of this multi-threaded harness must leave
            // through `_exit`; `std::process::exit` runs the stdio flush that can
            // deadlock on a lock another harness thread held at fork time.
            unsafe { libc::_exit(code) }
        }

        let temp = tempfile::tempdir().unwrap();
        let unix_listener = UnixListener::bind(temp.path().join("listener.sock")).unwrap();
        let listener = VsockListener {
            fd: unix_listener.into_raw_fd(),
        };
        let (mut client, server) = UnixStream::pair().unwrap();
        let server_file = unsafe { File::from_raw_fd(server.into_raw_fd()) };

        let server = thread::spawn(move || {
            let mut terminal_state = TerminalState::new(PtySize::default());
            serve_attached_client(
                &pty.master,
                child,
                server_file,
                &listener,
                &mut terminal_state,
                false,
                PtyForwardingMode::Normalized,
            )
        });

        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_data_frames_eq(&mut client, b"primary-da-visible\r\n");
        write_frame(&mut client, &Frame::Detach).unwrap();
        assert!(matches!(
            server.join().unwrap().unwrap(),
            ClientResult::Detached
        ));
        // The child waits for this signal, so the detach above always landed on
        // a live session; end it the way `run_sigwinch_redraw_pty_child` is ended.
        assert_eq!(unsafe { libc::kill(child, libc::SIGTERM) }, 0);
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGTERM);
    }

    /// Drive one attached session to its `Exit` frame and return every byte the
    /// client saw on the way there, the reported exit code, and the session result.
    ///
    /// The bytes are collected across frames and only then compared by the tests
    /// below, because a PTY read hands a line over in as many chunks as the line
    /// discipline produces. What the session guarantees is that nothing readable is
    /// left behind when it reports the child's exit, so the checks are on the bytes
    /// seen before `Exit`, not on how they were split.
    ///
    /// `on_data` runs on every `Data` frame with the bytes seen so far, so a test
    /// can act once a particular piece of output has arrived: the session forwards
    /// a batch before the final drain it runs straight afterwards, so an action
    /// taken there is ordered after the drain's own first read.
    fn collect_final_session_frames(
        child: libc::pid_t,
        pty: Pty,
        mut on_data: impl FnMut(&[u8]),
    ) -> (Vec<u8>, i32, ClientResult) {
        let temp = tempfile::tempdir().unwrap();
        let unix_listener = UnixListener::bind(temp.path().join("listener.sock")).unwrap();
        let listener = VsockListener {
            fd: unix_listener.into_raw_fd(),
        };
        let (mut client, server) = UnixStream::pair().unwrap();
        let server_file = unsafe { File::from_raw_fd(server.into_raw_fd()) };

        let server = thread::spawn(move || {
            let mut terminal_state = TerminalState::new(PtySize::default());
            serve_attached_client(
                &pty.master,
                child,
                server_file,
                &listener,
                &mut terminal_state,
                false,
                PtyForwardingMode::Normalized,
            )
        });

        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut forwarded = Vec::new();
        let exit_code = loop {
            match read_frame(&mut client) {
                Ok(Some(Frame::Data(chunk))) => {
                    forwarded.extend_from_slice(&chunk);
                    on_data(&forwarded);
                }
                Ok(Some(Frame::Exit { code })) => break code,
                Ok(Some(frame)) => panic!("expected PTY data or Exit, got {frame:?}"),
                Ok(None) => panic!("the session ended without an Exit frame"),
                Err(err) if is_would_block(&err) && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(err) => panic!("failed to read the session's final frames: {err:#}"),
            }
        };
        (forwarded, exit_code, server.join().unwrap().unwrap())
    }

    #[test]
    fn final_pty_output_is_forwarded_after_the_writers_close() {
        let pty = Pty::open().unwrap();
        let slave = pty_slave_cstring(&pty);
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork failed");
        if child == 0 {
            close_inherited_fds();
            let code = write_then_exit_on_pty_slave(&slave, b"final-visible\n");
            // SAFETY: a forked child of this multi-threaded harness must leave
            // through `_exit`; `std::process::exit` runs the stdio flush that can
            // deadlock on a lock another harness thread held at fork time.
            unsafe { libc::_exit(code) }
        }

        let (forwarded, exit_code, result) = collect_final_session_frames(child, pty, |_| {});
        assert_eq!(forwarded, b"final-visible\r\n");
        assert_eq!(exit_code, 0);
        assert!(matches!(result, ClientResult::ChildExited(0)));
    }

    /// A writer that closes *after* the session reaped the child must still have
    /// its bytes forwarded before `Exit`.
    ///
    /// This test holds the slave open, so the master never reports the hangup that
    /// ends the drain: the child writes the line's text and exits at once, the
    /// session forwards those bytes and reaps the child with its own first read of
    /// the master already empty, and only the drain's bounded wait covers the gap
    /// to the line ending written here once the text has reached the client.
    /// Ending the drain on that first `EAGAIN` drops the ending - the shape of a
    /// final line the line discipline hands over in a second read.
    ///
    /// The ending is released by the text arriving rather than by a fixed nap, so
    /// the test does not spend any of the drain's budget waiting: a nap short
    /// enough to be timely on an idle machine is the whole budget on a loaded one.
    #[test]
    fn final_pty_output_waits_for_a_late_writer_before_exit() {
        let pty = Pty::open().unwrap();
        let slave = pty_slave_cstring(&pty);
        // Opened before the `fork`, and before the session reads the master, so the
        // slave never stands closed: a hangup there would end the drain instead of
        // leaving it waiting for the ending written below.
        let late_fd = unsafe { libc::open(slave.as_ptr(), libc::O_RDWR) };
        assert!(late_fd >= 0, "failed to open the PTY slave");
        let mut late_writer = Some(unsafe { File::from_raw_fd(late_fd) });
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork failed");
        if child == 0 {
            close_inherited_fds();
            let code = write_then_exit_on_pty_slave(&slave, b"final-visible");
            // SAFETY: see `final_pty_output_is_forwarded_after_the_writers_close`.
            unsafe { libc::_exit(code) }
        }

        let (forwarded, exit_code, result) = collect_final_session_frames(child, pty, |data| {
            // Closing the slave with the ending is what ends the drain; it drops
            // the descriptor, as the writer that flushed late in the field did.
            if data.ends_with(b"final-visible")
                && let Some(mut writer) = late_writer.take()
            {
                writer.write_all(b"\n").unwrap();
            }
        });
        assert_eq!(forwarded, b"final-visible\r\n");
        assert_eq!(exit_code, 0);
        assert!(matches!(result, ClientResult::ChildExited(0)));
    }

    #[test]
    fn terminal_state_can_normalize_before_parser_record() {
        let mut terminal_state = TerminalState::new(PtySize::default());

        let normalized = terminal_state.normalize_output(b"\x1b(0qx\x1b(B\n");

        assert_eq!(normalized, "─│\n".as_bytes());
        assert!(!terminal_state.parser.screen().contents().contains("─│"));
        terminal_state.record_normalized_output(&normalized);
        assert!(terminal_state.parser.screen().contents().contains("─│"));
    }

    #[test]
    fn terminal_state_record_output_preserves_combined_behavior() {
        let mut terminal_state = TerminalState::new(PtySize::default());

        let live_data = terminal_state.record_output(b"\x1b(0qx\x1b(B\n");

        assert_eq!(live_data, "─│\n".as_bytes());
        assert!(terminal_state.parser.screen().contents().contains("─│"));
    }

    #[test]
    fn pty_raw_passthrough_mode_requires_truthy_value() {
        assert_eq!(
            PtyForwardingMode::from_env_value(None),
            PtyForwardingMode::Normalized
        );
        assert_eq!(
            PtyForwardingMode::from_env_value(Some("0")),
            PtyForwardingMode::Normalized
        );
        assert_eq!(
            PtyForwardingMode::from_env_value(Some("summary")),
            PtyForwardingMode::Normalized
        );
        assert_eq!(
            PtyForwardingMode::from_env_value(Some("true")),
            PtyForwardingMode::RawPassthrough
        );
    }

    #[test]
    fn attached_output_is_written_before_parser_record_on_success() {
        let mut terminal_state = TerminalState::new(PtySize::default());
        let mut profiler = GuestAttachProfiler::new(true);
        let mut writer = Vec::new();

        let forwarded = normalize_and_write_pty_output(
            b"\x1b(0qx\x1b(B\n",
            &mut writer,
            &mut terminal_state,
            &mut profiler,
            PtyForwardingMode::Normalized,
        );

        assert!(forwarded.write_succeeded);
        assert_eq!(forwarded.parser_bytes.len(), "─│\n".len());
        assert!(!terminal_state.parser.screen().contents().contains("─│"));
        let mut cursor = std::io::Cursor::new(writer);
        assert_eq!(
            read_frame(&mut cursor).unwrap(),
            Some(Frame::Data("─│\n".as_bytes().to_vec()))
        );

        record_forwarded_pty_output(&forwarded, &mut terminal_state, &mut profiler);
        assert!(terminal_state.parser.screen().contents().contains("─│"));
    }

    #[test]
    fn raw_passthrough_writes_original_bytes_while_recording_normalized_parser_state() {
        let mut terminal_state = TerminalState::new(PtySize::default());
        let mut profiler = GuestAttachProfiler::new(true);
        let mut writer = Vec::new();
        let pty_bytes = b"\x1b(0qx\x1b(B\n";

        let forwarded = normalize_and_write_pty_output(
            pty_bytes,
            &mut writer,
            &mut terminal_state,
            &mut profiler,
            PtyForwardingMode::RawPassthrough,
        );

        assert!(forwarded.write_succeeded);
        assert_eq!(forwarded.parser_bytes, "─│\n".as_bytes());
        assert!(!terminal_state.parser.screen().contents().contains("─│"));
        let mut cursor = std::io::Cursor::new(writer);
        assert_eq!(
            read_frame(&mut cursor).unwrap(),
            Some(Frame::Data(pty_bytes.to_vec()))
        );

        record_forwarded_pty_output(&forwarded, &mut terminal_state, &mut profiler);
        assert!(terminal_state.parser.screen().contents().contains("─│"));

        let mut profile_output = Vec::new();
        profiler.report_to(&mut profile_output).unwrap();
        let profile_output = String::from_utf8(profile_output).unwrap();
        assert!(profile_output.contains("frames=1"));
        assert!(profile_output.contains("frame_bytes=9"));
        assert!(profile_output.contains("frame_max_bytes=9"));
    }

    #[test]
    fn attached_output_records_parser_state_after_write_failure() {
        let mut terminal_state = TerminalState::new(PtySize::default());
        let mut profiler = GuestAttachProfiler::new(true);
        let mut writer = FailAfterSuccessfulWrites::new(1);

        let forwarded = normalize_and_write_pty_output(
            b"\x1b(0qx\x1b(B\n",
            &mut writer,
            &mut terminal_state,
            &mut profiler,
            PtyForwardingMode::Normalized,
        );

        assert!(!forwarded.write_succeeded);
        assert!(!terminal_state.parser.screen().contents().contains("─│"));
        assert_eq!(writer.successful_writes(), 1);

        record_forwarded_pty_output(&forwarded, &mut terminal_state, &mut profiler);
        assert!(terminal_state.parser.screen().contents().contains("─│"));
    }

    #[test]
    fn pty_input_write_retries_transient_would_block() {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read_fd = fds[0];
        let write_fd = fds[1];
        set_nonblocking(write_fd, true).unwrap();
        let mut write_file = unsafe { File::from_raw_fd(write_fd) };
        let mut read_file = unsafe { File::from_raw_fd(read_fd) };
        let fill = [0u8; 4096];
        loop {
            match write_file.write(&fill) {
                Ok(0) => panic!("pipe write returned zero while filling"),
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("failed to fill pipe: {err}"),
            }
        }

        let reader = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let mut drained = [0u8; 8192];
            let n = read_file.read(&mut drained).unwrap();
            thread::sleep(Duration::from_millis(100));
            n
        });

        write_all_retrying_would_block(&mut write_file, b"x").unwrap();

        assert!(reader.join().unwrap() > 0);
    }

    #[test]
    fn attached_pty_reader_thread_delivers_output_and_reports_eof() {
        use std::io::Write as _;

        let pty = Pty::open().unwrap();
        let stats = Arc::new(attach_profile::PtyReaderStats::new());
        let (sender, receiver) = mpsc::sync_channel(4);
        let reader = AttachedPtyReader::spawn(pty.master, sender, stats.clone()).unwrap();
        let mut slave = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pty.slave_path)
            .unwrap();
        slave.write_all(b"hello\n").unwrap();
        slave.flush().unwrap();

        let mut collected = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !collected.windows(5).any(|window| window == b"hello") && Instant::now() < deadline {
            match receiver.recv_timeout(Duration::from_millis(200)) {
                Ok(AttachedPtyChunk::Data(data)) => collected.extend_from_slice(&data),
                Ok(AttachedPtyChunk::Eof | AttachedPtyChunk::Failed) => break,
                Err(_) => {}
            }
        }
        assert!(
            collected.windows(5).any(|window| window == b"hello"),
            "reader thread should deliver the slave's output, saw {collected:?}"
        );
        assert!(stats.snapshot().reads > 0);

        // Closing the slave makes the master report EIO, which the reader turns
        // into the end of the stream, so a session never has to guess when the
        // child's output stopped.
        drop(slave);
        let mut saw_end = false;
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            match receiver.recv_timeout(Duration::from_millis(200)) {
                Ok(AttachedPtyChunk::Data(data)) => collected.extend_from_slice(&data),
                Ok(AttachedPtyChunk::Eof | AttachedPtyChunk::Failed) => {
                    saw_end = true;
                    break;
                }
                Err(_) => {}
            }
        }
        assert!(saw_end, "reader thread should report the end of the stream");
        // `shutdown` joins the thread, so a reader that never exits hangs this
        // test instead of passing silently. It also proves a reader parked in
        // `send` on a full queue wakes once the queue is dropped.
        reader.shutdown(receiver);
    }

    #[test]
    fn attached_pty_coalescing_stops_at_the_byte_bound() {
        let (sender, receiver) = mpsc::sync_channel(8);
        for _ in 0..3 {
            sender
                .send(AttachedPtyChunk::Data(b"abcd".to_vec()))
                .unwrap();
        }

        let batch = coalesce_attached_pty_output(&receiver, None, 10);

        assert_eq!(batch.bytes, b"abcdabcdabcd".to_vec());
        assert_eq!(batch.chunks, 3);
        assert_eq!(batch.stop, AttachedPtyCoalesceStop::ByteBound);
        assert_eq!(batch.stop.as_trace_value(), "byte_bound");

        let empty = coalesce_attached_pty_output(&receiver, None, 10);
        assert!(empty.bytes.is_empty());
        assert_eq!(empty.chunks, 0);
        assert_eq!(empty.stop, AttachedPtyCoalesceStop::Empty);
    }

    #[test]
    fn attached_pty_reader_stats_merge_into_the_profile() {
        let stats = attach_profile::PtyReaderStats::new();
        stats.record_read(8, Duration::from_micros(3), 16);
        stats.record_read(16, Duration::from_micros(5), 16);
        let mut profiler = GuestAttachProfiler::new(true);

        profiler.record_pty_drain(2, true, false);
        profiler.merge_pty_reader(&stats.snapshot());
        let mut output = Vec::new();
        profiler.report_to(&mut output).unwrap();
        let output = String::from_utf8(output).unwrap();

        assert!(output.contains("pty_reads=2"));
        assert!(output.contains("pty_bytes=24"));
        assert!(output.contains("pty_read_max_bytes=16"));
        assert!(output.contains("pty_read_avg_bytes=12"));
        assert!(output.contains("pty_read_saturated_count=1"));
        assert!(output.contains("pty_read_total_us=8"));
        assert!(output.contains("pty_read_max_us=5"));
        assert!(output.contains("pty_drain_events=1"));
    }

    #[test]
    fn terminal_state_returns_normalized_output_for_live_proxy() {
        let mut terminal_state = TerminalState::new(PtySize::default());

        let live_data = terminal_state.record_output(b"\x1b(0qx\x1b(B\n");

        assert_eq!(live_data, "─│\n".as_bytes());
        assert!(terminal_state.parser.screen().contents().contains("─│"));
    }

    #[test]
    fn terminal_state_keeps_recording_after_resize_to_one_row() {
        let mut terminal_state = TerminalState::new(PtySize::default());
        terminal_state.record_output(b"\x1b[2;10r\x1b[?1049hhello\r\nworld\x1b[?1049l");

        terminal_state.resize(PtySize { rows: 1, cols: 2 });
        terminal_state.record_output(b"output\r\n\x1b[999;999H");
    }

    #[test]
    fn terminal_restore_repaints_visible_screen_and_cursor_state() {
        let mut terminal_state = TerminalState::new(PtySize { rows: 10, cols: 40 });
        terminal_state.record_output(b"prompt> abc");
        terminal_state.record_output(b"\x1b[3DXYZ");

        let restored = restored_screen(&terminal_state);

        assert!(restored.screen().contents().contains("prompt> XYZ"));
        assert_eq!(
            restored.screen().cursor_position(),
            terminal_state.parser.screen().cursor_position()
        );
    }

    #[test]
    fn terminal_restore_clears_stale_cells() {
        let mut terminal_state = TerminalState::new(PtySize { rows: 5, cols: 40 });
        terminal_state.record_output(b"short");

        let mut restored = vt100::Parser::new(5, 40, 0);
        restored.process(b"this line used to be much longer\r\nstale lower row");
        restored.process(&terminal_state.render_restore());

        let first_row = restored.screen().rows(0, 40).next().unwrap();
        assert_eq!(first_row.trim_end(), "short");
        assert!(!first_row.contains("longer"));
        assert!(!restored.screen().contents().contains("stale lower row"));
    }

    #[test]
    fn terminal_restore_renders_acs_borders_as_unicode() {
        let mut terminal_state = TerminalState::new(PtySize { rows: 5, cols: 20 });
        terminal_state.record_output(b"\x1b(0lqqk\r\nmqqj\x1b(B");

        let restored = restored_screen(&terminal_state);
        let contents = restored.screen().contents();

        assert!(contents.contains("┌──┐"), "{contents:?}");
        assert!(contents.contains("└──┘"), "{contents:?}");
        assert!(!contents.contains("lqqk"), "{contents:?}");
        assert!(!contents.contains("mqqj"), "{contents:?}");
    }

    #[test]
    fn terminal_restore_preserves_visual_and_input_state() {
        let mut terminal_state = TerminalState::new(PtySize { rows: 10, cols: 40 });
        terminal_state.record_output(
            b"\x1b[?1049h\x1b[?25l\x1b[?1h\x1b[?2004h\x1b[?1002h\x1b[?1006hinside-tui",
        );

        let restore = terminal_state.render_restore();
        for input_mode in [
            b"\x1b[?1h".as_slice(),
            b"\x1b[?1002h",
            b"\x1b[?1006h",
            b"\x1b[?2004h",
        ] {
            assert!(
                restore
                    .windows(input_mode.len())
                    .any(|bytes| bytes == input_mode),
                "restore is missing cached input mode {input_mode:?}"
            );
        }

        let mut restored = vt100::Parser::new(10, 40, 0);
        restored.process(&restore);
        let screen = restored.screen();

        assert!(screen.alternate_screen());
        assert!(screen.hide_cursor());
        assert!(screen.application_cursor());
        assert!(screen.bracketed_paste());
        assert_eq!(
            screen.mouse_protocol_mode(),
            vt100::MouseProtocolMode::ButtonMotion
        );
        assert_eq!(
            screen.mouse_protocol_encoding(),
            vt100::MouseProtocolEncoding::Sgr
        );
        assert!(screen.contents().contains("inside-tui"));
    }

    #[test]
    fn post_start_attach_resize_updates_restore_dimensions() {
        let pty = Pty::open().unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        let mut server_file = unsafe { File::from_raw_fd(server.into_raw_fd()) };

        let server = thread::spawn(move || {
            let mut terminal_state = TerminalState::new(PtySize::default());
            let attached =
                read_post_start_attach_request(&pty.master, &mut server_file, &mut terminal_state)
                    .unwrap();
            (attached, terminal_state.size())
        });

        write_frame(
            &mut client,
            &Frame::Resize {
                rows: 42,
                cols: 132,
            },
        )
        .unwrap();
        write_frame(&mut client, &Frame::Attach).unwrap();

        let (attached, size) = server.join().unwrap();
        assert!(attached);
        assert_eq!(
            size,
            PtySize {
                rows: 42,
                cols: 132
            }
        );
    }

    #[test]
    fn post_start_attach_sends_detached_restore_before_live_proxy() {
        let pty = Pty::open().unwrap();
        set_winsize(pty.master.as_raw_fd(), 24, 80).unwrap();
        let slave = pty_slave_cstring(&pty);
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork failed");
        if child == 0 {
            close_inherited_fds();
            let code = run_sigwinch_redraw_pty_child(&slave);
            // SAFETY: see `attached_client_receives_initial_pty_output`.
            unsafe { libc::_exit(code) }
        }
        thread::sleep(Duration::from_millis(50));

        let mut terminal_state = TerminalState::new(PtySize::default());
        drain_detached_pty_output(pty.master.as_raw_fd(), &mut terminal_state).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let unix_listener = UnixListener::bind(temp.path().join("listener.sock")).unwrap();
        let listener = VsockListener {
            fd: unix_listener.into_raw_fd(),
        };
        let (mut client, server) = UnixStream::pair().unwrap();
        let server_file = unsafe { File::from_raw_fd(server.into_raw_fd()) };

        let server = thread::spawn(move || {
            serve_client(
                &pty.master,
                child,
                server_file,
                &listener,
                &mut terminal_state,
                false,
                PtyForwardingMode::Normalized,
            )
        });

        assert_eq!(
            read_frame(&mut client).unwrap(),
            Some(Frame::Hello {
                version: PROTOCOL_VERSION
            })
        );
        write_frame(&mut client, &Frame::Resize { rows: 24, cols: 80 }).unwrap();
        write_frame(&mut client, &Frame::Attach).unwrap();

        match read_frame(&mut client).unwrap() {
            Some(Frame::Data(data)) => {
                for mouse_mode in [b"\x1b[?1003h".as_slice(), b"\x1b[?1006h"] {
                    assert!(
                        data.windows(mouse_mode.len())
                            .any(|bytes| bytes == mouse_mode),
                        "restore is missing cached mouse mode {mouse_mode:?}"
                    );
                }
                let mut restored = vt100::Parser::new(24, 80, 0);
                restored.process(&data);
                assert!(restored.screen().contents().contains("detached-visible"));
                assert!(!restored.screen().contents().contains("redraw-visible"));
            }
            frame => panic!("expected restore frame, got {frame:?}"),
        }
        assert_data_frames_eq(&mut client, b"redraw-visible\r\n");
        thread::sleep(Duration::from_millis(550));
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) },
            0
        );

        write_frame(&mut client, &Frame::Detach).unwrap();
        assert!(matches!(
            server.join().unwrap().unwrap(),
            ClientResult::Detached
        ));
        assert_eq!(unsafe { libc::kill(child, libc::SIGTERM) }, 0);
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    }

    #[test]
    fn forced_takeover_request_reads_only_a_force_attach_frame() {
        let (mut peer, server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut server = unsafe { File::from_raw_fd(server.into_raw_fd()) };

        write_frame(&mut peer, &Frame::ForceAttach).unwrap();
        assert!(forced_takeover_requested(&mut server).unwrap());

        let (mut peer, silent) = UnixStream::pair().unwrap();
        let mut silent = unsafe { File::from_raw_fd(silent.into_raw_fd()) };
        write_frame(&mut peer, &Frame::Detach).unwrap();
        assert!(!forced_takeover_requested(&mut silent).unwrap());

        // A client that was only told the session is busy never answers, so the
        // wait has to end on its own rather than hold the session's loop.
        let (_peer, quiet) = UnixStream::pair().unwrap();
        let mut quiet = unsafe { File::from_raw_fd(quiet.into_raw_fd()) };
        let started = Instant::now();
        assert!(!forced_takeover_requested(&mut quiet).unwrap());
        assert!(started.elapsed() >= Duration::from_millis(FORCE_ATTACH_WAIT_MS as u64 / 2));
    }

    #[test]
    fn forced_takeover_moves_the_session_to_the_new_client() {
        let pty = Pty::open().unwrap();
        let slave = pty_slave_cstring(&pty);
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork failed");
        if child == 0 {
            close_inherited_fds();
            let code = write_then_wait_on_pty_slave(&slave, b"takeover-visible\n");
            // SAFETY: see `attached_client_receives_initial_pty_output`.
            unsafe { libc::_exit(code) }
        }

        let temp = tempfile::tempdir().unwrap();
        let socket_path = temp.path().join("listener.sock");
        let unix_listener = UnixListener::bind(&socket_path).unwrap();
        let listener = VsockListener {
            fd: unix_listener.into_raw_fd(),
        };
        let (mut first_client, first_server) = UnixStream::pair().unwrap();
        let first_server_file = unsafe { File::from_raw_fd(first_server.into_raw_fd()) };

        let server = thread::spawn(move || {
            let mut terminal_state = TerminalState::new(PtySize::default());
            serve_session_clients(
                &pty.master,
                child,
                first_server_file,
                &listener,
                &mut terminal_state,
                false,
                PtyForwardingMode::Normalized,
            )
        });

        first_client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(
            read_frame(&mut first_client).unwrap(),
            Some(Frame::Hello {
                version: PROTOCOL_VERSION
            })
        );
        write_frame(&mut first_client, &Frame::Attach).unwrap();

        let mut forced = UnixStream::connect(&socket_path).unwrap();
        forced
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(read_frame(&mut forced).unwrap(), Some(Frame::Busy));
        write_frame(&mut forced, &Frame::ForceAttach).unwrap();

        // The forced client is served through the post-start handshake it never
        // got as a busy-rejected one.
        assert_eq!(
            read_frame(&mut forced).unwrap(),
            Some(Frame::Hello {
                version: PROTOCOL_VERSION
            })
        );
        write_frame(&mut forced, &Frame::Attach).unwrap();
        // The evicted client is told the session moved on instead of being left
        // waiting on a PTY it no longer owns. Restore frames may still be queued
        // ahead of the detach, so skip whatever the session had already sent.
        loop {
            match read_frame(&mut first_client).unwrap() {
                Some(Frame::Detach) => break,
                Some(Frame::Data(_)) => continue,
                frame => panic!("expected the evicted client to be detached, got {frame:?}"),
            }
        }

        write_frame(&mut forced, &Frame::Detach).unwrap();
        assert!(matches!(
            server.join().unwrap().unwrap(),
            ClientResult::Detached
        ));
        assert_eq!(unsafe { libc::kill(child, libc::SIGTERM) }, 0);
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    }

    #[test]
    fn normalizer_maps_full_tmux_base_acs_table() {
        let mut normalizer = TerminalOutputNormalizer::default();
        let input = b"\x1b(0+,-.0`abcdefghijklmnopqrstuvwxyz{|}~";

        let normalized = normalizer.normalize(input);

        assert_eq!(
            String::from_utf8(normalized).unwrap(),
            "→←↑↓▮◆▒␉␌␍␊°±␤␋┘┐┌└┼⎺⎻─⎼⎽├┤┴┬│≤≥π≠£·"
        );
    }

    #[test]
    fn normalizer_preserves_pending_designation_across_reads() {
        let mut normalizer = TerminalOutputNormalizer::default();

        assert!(normalizer.normalize(b"\x1b(").is_empty());
        assert_eq!(normalizer.normalize(b"0q"), "─".as_bytes());
        assert!(normalizer.normalize(b"\x1b)").is_empty());
        assert!(normalizer.normalize(b"0").is_empty());
        assert_eq!(normalizer.normalize(b"\x0ex"), "│".as_bytes());
    }

    #[test]
    fn normalizer_tracks_g1_shift_in_and_shift_out() {
        let mut normalizer = TerminalOutputNormalizer::default();

        let normalized = normalizer.normalize(b"\x1b)0\x0ex\x0fx");

        assert_eq!(normalized, "│x".as_bytes());
    }

    #[test]
    fn normalizer_does_not_reset_charset_on_sgr() {
        let mut normalizer = TerminalOutputNormalizer::default();

        let normalized = normalizer.normalize(b"\x1b(0q\x1b[0mq\x1b(Bq");

        assert_eq!(normalized, "\u{2500}\x1b[0m\u{2500}q".as_bytes());
    }

    #[test]
    fn normalizer_passes_unrelated_escape_sequences_through() {
        let mut normalizer = TerminalOutputNormalizer::default();

        let normalized = normalizer.normalize(b"\x1b(0\x1b%Gq\x1b]0;x\x07q");

        assert_eq!(normalized, "\x1b%G─\x1b]0;x\x07─".as_bytes());
    }

    #[test]
    fn normalizer_passes_utf8_bytes_through() {
        let mut normalizer = TerminalOutputNormalizer::default();

        let normalized = normalizer.normalize("é\x1b(0qé".as_bytes());

        assert_eq!(normalized, "é─é".as_bytes());
    }

    struct FailAfterSuccessfulWrites {
        successful_writes_before_failure: usize,
        successful_writes: usize,
    }

    impl FailAfterSuccessfulWrites {
        fn new(successful_writes_before_failure: usize) -> Self {
            Self {
                successful_writes_before_failure,
                successful_writes: 0,
            }
        }

        fn successful_writes(&self) -> usize {
            self.successful_writes
        }
    }

    impl Write for FailAfterSuccessfulWrites {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.successful_writes >= self.successful_writes_before_failure {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "intentional test write failure",
                ));
            }
            self.successful_writes += 1;
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// True when an error chain bottoms out in a nonblocking read.
    fn is_would_block(err: &anyhow::Error) -> bool {
        err.chain()
            .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
            .any(|io| io.kind() == std::io::ErrorKind::WouldBlock)
    }

    fn assert_data_frames_eq<T>(client: &mut T, expected: &[u8])
    where
        T: Read,
    {
        let mut received = Vec::new();
        // The harness runs hundreds of tests in parallel, so a client read can
        // hit its timeout (`WouldBlock`) while the frame is still on its way.
        // Keep waiting until the deadline rather than reporting a slow machine
        // as a protocol failure.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while received.len() < expected.len() {
            match read_frame(client) {
                Ok(Some(Frame::Data(data))) => received.extend(data),
                Ok(frame) => panic!("expected PTY data frame, got {frame:?}"),
                Err(err) if is_would_block(&err) && std::time::Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(err) => panic!("failed to read PTY data frame: {err:#}"),
            }
        }
        assert_eq!(received, expected);
    }

    fn restored_screen(terminal_state: &TerminalState) -> vt100::Parser {
        let size = terminal_state.size();
        let mut restored = vt100::Parser::new(size.rows, size.cols, 0);
        restored.process(&terminal_state.render_restore());
        restored
    }

    /// Drop every inherited descriptor above stdio in a forked test child.
    ///
    /// A forked child keeps the harness's own descriptors alive: a copy of another
    /// test's pipe write end delays that test's EOF, and a copy of a file another
    /// test is about to `exec` makes that `exec` fail with `ETXTBSY`. Run this
    /// first thing in the child, before it opens anything of its own.
    fn close_inherited_fds() {
        // SAFETY: `close_range` is a plain syscall on fd numbers 3.., which keeps
        // stdio and cannot race with the parent's own descriptor table.
        unsafe {
            libc::syscall(libc::SYS_close_range, 3_u32, u32::MAX, 0_u32);
        }
    }

    /// The PTY slave path as a C string.
    ///
    /// Built before the `fork()`: the forked child only calls raw syscalls, so it
    /// must not allocate a `CString` of its own.
    fn pty_slave_cstring(pty: &Pty) -> CString {
        CString::new(pty.slave_path.as_str()).expect("PTY slave path has no NUL byte")
    }

    /// `write(2)` until every byte of `data` is out, for use inside a forked test
    /// child where `std::io::Write` helpers are not safe to call.
    fn write_all_fd(fd: libc::c_int, data: &[u8]) -> bool {
        let mut written = 0;
        while written < data.len() {
            // SAFETY: writing an initialized byte slice to an open fd.
            let n =
                unsafe { libc::write(fd, data[written..].as_ptr().cast(), data.len() - written) };
            if n <= 0 {
                return false;
            }
            written += n as usize;
        }
        true
    }

    /// Write `data` to the PTY slave and return the code the child exits with.
    ///
    /// Syscall-only, like `write_then_wait_on_pty_slave` below: this runs in a
    /// forked child of a multi-threaded harness and must not allocate or lock.
    fn write_then_exit_on_pty_slave(slave: &CStr, data: &[u8]) -> i32 {
        // SAFETY: opening the PTY slave path read-write for this child only.
        let fd = unsafe { libc::open(slave.as_ptr(), libc::O_RDWR) };
        if fd < 0 {
            return 1;
        }
        if !write_all_fd(fd, data) {
            return 1;
        }
        0
    }

    /// Write `data` to the PTY slave and then hold it open until the test signals
    /// this child.
    ///
    /// Holding it open until a signal - rather than for a fixed nap - keeps the
    /// client's detach landing while the session is still serving it on a loaded
    /// machine. Only a setup failure returns, exactly like
    /// `run_sigwinch_redraw_pty_child`; the parent reaps the child afterwards.
    ///
    /// This runs in a forked child of the multi-threaded test harness, so it stays
    /// syscall-only. `fork()` copies every lock the other harness threads held at
    /// that instant - including glibc's malloc arenas - so an allocation here can
    /// block forever and hang the parent's `waitpid`.
    fn write_then_wait_on_pty_slave(slave: &CStr, data: &[u8]) -> i32 {
        // SAFETY: opening the PTY slave path read-write for this child only.
        let fd = unsafe { libc::open(slave.as_ptr(), libc::O_RDWR) };
        if fd < 0 {
            return 1;
        }
        if !write_all_fd(fd, data) {
            return 1;
        }
        loop {
            unsafe { libc::pause() };
        }
    }

    extern "C" fn write_redraw_marker(_signal: libc::c_int) {
        let marker = b"redraw-visible\n";
        unsafe {
            libc::write(libc::STDOUT_FILENO, marker.as_ptr().cast(), marker.len());
        }
    }

    /// Make the PTY this child's controlling terminal, report every window resize
    /// on it, and then idle until the parent kills the child.
    ///
    /// Syscall-only for the same reason as `write_then_sleep_on_pty_slave`; success
    /// never returns, and a non-zero return is a setup failure.
    fn run_sigwinch_redraw_pty_child(slave: &CStr) -> i32 {
        if unsafe { libc::setsid() } < 0 {
            return 1;
        }
        // SAFETY: opening the PTY slave path read-write for this child only.
        let fd = unsafe { libc::open(slave.as_ptr(), libc::O_RDWR) };
        if fd < 0 {
            return 1;
        }
        if unsafe { libc::ioctl(fd, libc::TIOCSCTTY, 0) } != 0 {
            return 1;
        }
        let pgid = unsafe { libc::getpgrp() };
        if unsafe { libc::tcsetpgrp(fd, pgid) } != 0 {
            return 1;
        }
        if unsafe { libc::dup2(fd, libc::STDOUT_FILENO) } < 0 {
            return 1;
        }

        let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
        action.sa_sigaction = write_redraw_marker as *const () as usize;
        if unsafe { libc::sigemptyset(&mut action.sa_mask) } != 0
            || unsafe { libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut()) } != 0
        {
            return 1;
        }

        if !write_all_fd(
            fd,
            b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006hdetached-visible\n",
        ) {
            return 1;
        }
        loop {
            unsafe { libc::pause() };
        }
    }

    #[test]
    fn managed_session_config_carries_attach_profile_flag() {
        assert_ne!(
            ManagedSessionConfig {
                port: 1,
                protocol_version: PROTOCOL_VERSION,
                attach_profile: true,
            },
            ManagedSessionConfig {
                port: 1,
                protocol_version: PROTOCOL_VERSION,
                attach_profile: false,
            }
        );
    }

    #[test]
    fn attach_profile_env_cleanup_removes_child_leak_flag() {
        // SAFETY: this test mutates one process environment key and restores the
        // disabled state before returning.
        unsafe { std::env::set_var(attach_profile::ATTACH_PROFILE_ENV, "1") };
        assert_eq!(
            std::env::var(attach_profile::ATTACH_PROFILE_ENV).as_deref(),
            Ok("1")
        );

        attach_profile::clear_process_env();

        assert!(std::env::var(attach_profile::ATTACH_PROFILE_ENV).is_err());
    }

    #[test]
    fn a_stray_detach_does_not_park_a_second_greeting() {
        // The relay tells the pump a session ended even when the client vanished
        // silently, so a client that *did* detach is followed by a second one.
        // It lands in the idle handshake, and parking another greeting there
        // would put a stray `Hello` in the next client's stream.
        use std::os::fd::{AsRawFd, IntoRawFd};
        let (peer, host_side) = std::os::unix::net::UnixStream::pair().expect("pair");
        // SAFETY: the stream is consumed, so its descriptor has one owner.
        let port_file = unsafe { std::fs::File::from_raw_fd(host_side.into_raw_fd()) };
        let mut port = crate::guest_init::runtime::pty_port::PortTransport::from_file(port_file)
            .expect("transport");
        let pty = Pty::open().expect("pty");
        let mut terminal_state = TerminalState::new(PtySize { rows: 24, cols: 80 });

        let mut peer = peer;
        peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("read timeout");
        queue_greeting(&mut port).expect("greeting");
        let mut encoded = Vec::new();
        cang_attach_protocol::write_frame(&mut encoded, &Frame::Detach).expect("detach");
        std::io::Write::write_all(&mut peer, &encoded).expect("write detach");

        // A stray detach ends the handshake without serving a session.
        let idle = port_post_start_handshake(&pty.master, &mut port, &mut terminal_state, true)
            .expect("handshake");
        assert!(!idle, "a stray detach is not an attach");

        // Exactly one greeting is waiting, not two.
        assert!(matches!(
            cang_attach_protocol::read_frame(&mut peer).expect("first frame"),
            Some(Frame::Hello { .. })
        ));
        peer.set_read_timeout(Some(std::time::Duration::from_millis(200)))
            .expect("short timeout");
        assert!(
            cang_attach_protocol::read_frame(&mut peer).is_err(),
            "no second greeting may follow a stray detach"
        );
        let _ = pty.master.as_raw_fd();
    }

    #[test]
    fn the_pump_hands_pty_input_to_its_own_thread() {
        // Writing host input into the pty can block (a payload that stops reading
        // fills the buffer), and the pump is the only thing forwarding output,
        // reaping the payload and reporting its exit - so the write must not be
        // the pump's own. Measured before this: a 60 KB burst left 45 KB parked
        // with the pty never reporting writable again while the payload read
        // nothing.
        let pty = Pty::open().expect("pty");
        let mut input = PtyInputThread::spawn(&pty.master).expect("input thread");

        // Nothing reads the slave, so this can never be written; handing it over
        // still returns immediately, and shutting down cannot wait for the thread.
        let started = Instant::now();
        for _ in 0..64 {
            input.data(vec![b'x'; 4096]);
        }
        input.shutdown();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "neither the hand-off nor the shutdown may wait on the PTY"
        );
    }

    #[test]
    fn an_idle_pump_keeps_a_greeting_parked_for_the_next_client() {
        // After a detach the pump is idle and the next client says nothing yet
        // (the worker relay strips its preamble), so the greeting has to be
        // already in the port - otherwise `cang attach` waits for a `Hello` the
        // pump has no reason to send, which is what a second attach used to see.
        use std::os::fd::{AsRawFd, IntoRawFd};
        let (peer, host_side) = std::os::unix::net::UnixStream::pair().expect("pair");
        // SAFETY: the stream is consumed, so its descriptor has one owner.
        let port_file = unsafe { std::fs::File::from_raw_fd(host_side.into_raw_fd()) };
        let mut port = crate::guest_init::runtime::pty_port::PortTransport::from_file(port_file)
            .expect("transport");
        let pty = Pty::open().expect("pty");
        let mut terminal_state = TerminalState::new(PtySize { rows: 24, cols: 80 });

        let mut peer = peer;
        peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("read timeout");
        queue_greeting(&mut port).expect("greeting");
        // The greeting travels guest-to-host, so the client side receives it -
        // exactly one frame, read with a deadline so a regression fails instead
        // of parking the test on a live socket.
        let hello = cang_attach_protocol::read_frame(&mut peer).expect("read greeting");
        assert!(
            matches!(
                hello,
                Some(Frame::Hello { version }) if version == PROTOCOL_VERSION
            ),
            "the idle pump must park a greeting, got {hello:?}"
        );

        // With the greeting pending, a handshake must not greet again: it reads
        // the client's `Attach` and starts serving straight away.
        let mut encoded = Vec::new();
        cang_attach_protocol::write_frame(&mut encoded, &Frame::Attach).expect("attach");
        std::io::Write::write_all(&mut peer, &encoded).expect("write attach");
        let attached = port_post_start_handshake(&pty.master, &mut port, &mut terminal_state, true)
            .expect("handshake");
        assert!(attached, "a pending greeting must not block the handshake");
        let _ = pty.master.as_raw_fd();
    }

    #[test]
    fn a_resize_before_attach_reaches_the_pty_and_the_session_starts_attached() {
        // Ticket 04: the CLI writes its terminal's size immediately before
        // `Attach`, so the pump must apply that `Resize` - not just remember it -
        // and only then treat `Attach` as the start of the session.
        use std::os::fd::{AsRawFd, IntoRawFd};
        let (peer, host_side) = std::os::unix::net::UnixStream::pair().expect("pair");
        // SAFETY: the stream is consumed, so its descriptor has one owner.
        let port_file = unsafe { std::fs::File::from_raw_fd(host_side.into_raw_fd()) };
        let mut port = crate::guest_init::runtime::pty_port::PortTransport::from_file(port_file)
            .expect("transport");
        let pty = Pty::open().expect("pty");
        let mut terminal_state = TerminalState::new(PtySize { rows: 24, cols: 80 });

        let mut peer = peer;
        let mut encoded = Vec::new();
        cang_attach_protocol::write_frame(
            &mut encoded,
            &Frame::Resize {
                rows: 40,
                cols: 120,
            },
        )
        .expect("resize");
        cang_attach_protocol::write_frame(&mut encoded, &Frame::Attach).expect("attach");
        std::io::Write::write_all(&mut peer, &encoded).expect("write frames");

        let attached =
            port_post_start_handshake(&pty.master, &mut port, &mut terminal_state, false)
                .expect("handshake");
        assert!(attached, "Attach starts the session");
        assert_eq!(
            terminal_state.size().cols,
            120,
            "the resize reached the terminal state"
        );
        let _ = pty.master.as_raw_fd();
    }
}
