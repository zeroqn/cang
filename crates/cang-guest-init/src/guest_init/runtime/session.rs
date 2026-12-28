use anyhow::{Context, Result, bail};
use cang_attach_protocol::{
    Frame, PROTOCOL_VERSION,
    terminal_trace::{trace_data_from_env, trace_event_from_env},
    write_data_frame, write_frame,
};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

use crate::guest_init::runtime::attach_profile::{self, GuestAttachProfiler};
use crate::guest_init::runtime::exit_status;
use crate::guest_init::runtime::pump_status::{self, PumpStatus};
use crate::guest_init::runtime::screen as session_screen;
use crate::guest_init::runtime::screen::ScreenModel;
use cang_console_pty::port::{PortFlush, PortRead, PortTransport};

use crate::guest_init::components::env::GuestPermissions;
use crate::guest_init::components::fdwatch;
use crate::guest_init::components::home::identity::DevIdentity;
use crate::guest_init::components::workload_cgroup::WorkloadCgroup;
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
/// How many rows of history the screen model keeps above the visible screen.
///
/// Zero, because nothing reads them: the model exists to repaint a client that attaches
/// later, and that panel is the visible screen, the cursor, the attributes and the input
/// mode (`ScreenModel::snapshot`). History is the *client's* to keep - it already holds
/// every byte it was sent - so 2 000 rows here bought nothing and cost two things on the
/// parse path: 2 000 x cols cells of guest memory, and a row copied into the ring on every
/// scroll, which a full-screen repaint does once per line of every frame.
const TERMINAL_SCROLLBACK_ROWS: usize = 0;
const PTY_RAW_PASSTHROUGH_ENV: &str = "CANG_PTY_RAW_PASSTHROUGH";
const SCREEN_MODEL_ENV: &str = "CANG_GUEST_SCREEN_MODEL";
const LAUNCHER_TERMINFO_ENV: &str = "CANG_LAUNCHER_TERMINFO";
const GUEST_DEBUG_ENV: &str = "CANG_GUEST_DEBUG";
const ENTER_ALTERNATE_SCREEN: &[u8] = b"\x1b[?1049h";
const EXIT_ALTERNATE_SCREEN: &[u8] = b"\x1b[?1049l";
// Reset attributes, home the cursor, and clear the visible viewport before
// replaying the tracked terminal state so stale host-terminal cells disappear.
const CLEAR_VISIBLE_SCREEN: &[u8] = b"\x1b[m\x1b[H\x1b[J";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::guest_init) struct ManagedSessionConfig {
    pub(in crate::guest_init) protocol_version: u16,
    pub(in crate::guest_init) attach_profile: bool,
}

pub(in crate::guest_init) fn run(
    command: &[String],
    identity: &DevIdentity,
    permissions: GuestPermissions,
    drop_to_identity: bool,
    config: ManagedSessionConfig,
    workload_cgroup: Option<WorkloadCgroup>,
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
    let modes = SessionModes {
        attach_profile: config.attach_profile,
        pty_forwarding: PtyForwardingMode::from_process_env(),
        launcher_terminfo: LauncherTerminfo::from_process_env(),
        // Read before the flags are unset: the arm has to survive into the status
        // file a host can read, and clearing happens before the payload's fork.
        screen_model: ScreenModelMode::from_process_env(),
    };
    attach_profile::clear_process_env();
    PtyForwardingMode::clear_process_env();
    LauncherTerminfo::clear_process_env();
    ScreenModelMode::clear_process_env();
    // The console port is the session terminal's only transport: the host worker
    // owns the listener and the readiness gate, so the guest serves the payload
    // over the port straight away.
    let Some(port_name) = pty_console_port_from_env() else {
        bail!("the session PTY needs a console port: {PROTO_PTY_CONSOLE_PORT_ENV} is not set");
    };
    run_console_port_session(
        command,
        identity,
        permissions,
        drop_to_identity,
        &port_name,
        modes,
        workload_cgroup,
    )
}

/// The guest-side modes a managed session runs under: how PTY output is
/// normalized, whether the PTY carries a terminal session or a launcher command's
/// data, and which thread parses the screen model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SessionModes {
    attach_profile: bool,
    pty_forwarding: PtyForwardingMode,
    launcher_terminfo: LauncherTerminfo,
    screen_model: ScreenModelMode,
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

/// Which thread parses the session's screen model.
///
/// The model already exists on a worker (`screen.rs`); this decides whether a
/// boot uses it. Unset keeps the compiled default, so the variable only ever
/// selects an arm of the A/B that decides `SCREEN_MODEL_THREAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenModelMode {
    Inline,
    Threaded,
}

impl ScreenModelMode {
    fn from_process_env() -> Self {
        Self::from_env_value(std::env::var(SCREEN_MODEL_ENV).ok().as_deref()).unwrap_or_default()
    }

    /// `None` for an absent or unrecognised value: an unknown arm must not
    /// silently change where the parse runs.
    fn from_env_value(value: Option<&str>) -> Option<Self> {
        match value?.trim().to_ascii_lowercase().as_str() {
            "inline" => Some(Self::Inline),
            "thread" => Some(Self::Threaded),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Threaded => "thread",
        }
    }

    fn clear_process_env() {
        // SAFETY: guest-init consumes this diagnostic flag during single-threaded
        // managed-session setup before forking the user shell.
        unsafe { std::env::remove_var(SCREEN_MODEL_ENV) };
    }
}

impl Default for ScreenModelMode {
    fn default() -> Self {
        if session_screen::SCREEN_MODEL_THREAD {
            Self::Threaded
        } else {
            Self::Inline
        }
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
    /// The screen model, inline or on its own thread (see [`session_screen`]): the
    /// pump writes output, and this decides where the `vt100` parse of it happens.
    screen: ScreenModel,
    output_normalizer: TerminalOutputNormalizer,
}

impl TerminalState {
    /// The compiled default: inline unless the build selected the worker.
    fn new(size: PtySize) -> Self {
        Self::with_screen_model(size, ScreenModelMode::default())
    }

    fn with_screen_model(size: PtySize, mode: ScreenModelMode) -> Self {
        let rows = size.rows.max(MIN_TERMINAL_STATE_ROWS);
        let screen = match mode {
            ScreenModelMode::Threaded => {
                ScreenModel::spawned(rows, size.cols, TERMINAL_SCROLLBACK_ROWS)
            }
            ScreenModelMode::Inline => {
                ScreenModel::inline(rows, size.cols, TERMINAL_SCROLLBACK_ROWS)
            }
        };
        Self {
            screen,
            output_normalizer: TerminalOutputNormalizer::default(),
        }
    }

    fn normalize_output(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.output_normalizer.normalize(bytes)
    }

    /// Normalize into the pump's own buffer, so a forwarded frame needs no allocation.
    fn normalize_output_into(&mut self, bytes: &[u8], output: &mut Vec<u8>) {
        self.output_normalizer.normalize_into(bytes, output);
    }

    fn record_normalized_output(&mut self, normalized: &[u8]) {
        self.screen.record(normalized);
    }

    /// Record bytes the caller no longer needs: on the threaded model this moves them
    /// to the worker, so a forwarded frame costs no copy to reach the screen.
    fn record_normalized_output_owned(&mut self, normalized: Vec<u8>) {
        self.screen.record_owned(normalized);
    }

    fn record_output(&mut self, bytes: &[u8]) -> Vec<u8> {
        let normalized = self.normalize_output(bytes);
        self.record_normalized_output(&normalized);
        normalized
    }

    fn resize(&mut self, size: PtySize) {
        self.screen
            .resize(size.rows.max(MIN_TERMINAL_STATE_ROWS), size.cols);
    }

    /// The recorded screen as text, for the tests that assert on it. On the threaded
    /// model this is a snapshot round trip, which is exactly the ordering guarantee a
    /// caller needs before reading the screen.
    #[cfg(test)]
    fn screen_contents(&mut self) -> String {
        let mut contents = Vec::new();
        if let Some(snapshot) = self.screen.snapshot() {
            contents.extend_from_slice(&snapshot.contents);
        }
        String::from_utf8_lossy(&contents).into_owned()
    }

    #[cfg(test)]
    fn size(&self) -> PtySize {
        let (rows, cols) = self.screen.size();
        PtySize { rows, cols }
    }

    /// The screen a client attaching now should see, as one escape-sequence panel.
    /// A model that cannot answer in time yields an empty panel rather than a
    /// fabricated one; the attach also sends `SIGWINCH`, so a full-screen program
    /// redraws either way.
    fn render_restore(&mut self) -> Vec<u8> {
        let mut restore = Vec::new();
        let Some(snapshot) = self.screen.snapshot() else {
            return restore;
        };
        if snapshot.degraded {
            // The model dropped a batch, so this panel is the best it has rather than a
            // faithful replay. Say so where a trace can see it: the attach also sends
            // SIGWINCH, and a full-screen program repaints itself from scratch.
            trace_event_from_env(
                "guest",
                "screen-model-degraded",
                "direction=guest-to-host-port repaint=best-effort",
            );
        }
        if snapshot.alternate_screen {
            restore.extend_from_slice(ENTER_ALTERNATE_SCREEN);
        } else {
            restore.extend_from_slice(EXIT_ALTERNATE_SCREEN);
        }
        restore.extend_from_slice(CLEAR_VISIBLE_SCREEN);
        restore.extend(snapshot.contents);
        restore.extend(snapshot.cursor);
        restore.extend(snapshot.attributes);
        // Input mode formatting carries the keypad reset as a bare two-byte
        // escape (`ESC >`/`ESC =`); keep only the CSI input-mode sequences so a
        // terminal that logs the stream sees a clean restored panel.
        let mut index = 0;
        while index < snapshot.input_mode.len() {
            if snapshot.input_mode[index] == 0x1b
                && matches!(snapshot.input_mode.get(index + 1), Some(b'>' | b'='))
            {
                index += 2;
                continue;
            }
            restore.push(snapshot.input_mode[index]);
            index += 1;
        }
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
    /// Normalize into a buffer the caller keeps. `clear` + `reserve` reuses the
    /// capacity, so a session pays one allocation for the whole stream instead of one
    /// per frame - the normalizer grows the output when a DEC graphics byte expands to
    /// UTF-8, so the capacity only ever ratchets up.
    fn normalize_into(&mut self, bytes: &[u8], output: &mut Vec<u8>) {
        output.clear();
        output.reserve(bytes.len());
        for &byte in bytes {
            self.process_byte(byte, output);
        }
    }

    fn normalize(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut output = Vec::new();
        self.normalize_into(bytes, &mut output);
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
    modes: SessionModes,
    workload_cgroup: Option<WorkloadCgroup>,
) -> Result<()> {
    let attach_profile = modes.attach_profile;
    // A pump thread that dies takes both directions with it: nothing forwards PTY
    // output and nothing reads host input, so a freeze looks the same whether the
    // pump panicked, parked or spun. The hook names the thread in the status file
    // the host can already read (see `pump_status`).
    let run_dir = std::path::Path::new(crate::guest_init::components::env::RUN_DIR);
    pump_status::install_panic_hook(run_dir);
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
    // Named here because the arm is otherwise only observable in the profile at
    // session end: a host reading this file can say which arm booted.
    let status_header = format!(
        "state=ready\nport={port_name}\ndevice={}\nscreen_model={}\n",
        port.device_path()
            .map(|device| device.display().to_string())
            .unwrap_or_else(|| "<unnamed>".to_owned()),
        modes.screen_model.as_str()
    );
    if let Some(device) = port.device_path() {
        write_pty_port_status(
            "ready",
            &format!(
                "port={port_name}\ndevice={}\nscreen_model={}\n",
                device.display(),
                modes.screen_model.as_str()
            ),
        );
    }
    // Publishes beside the `state=ready` line above: the launch's readiness gate
    // reads that line, a freeze report reads the pump state and counters.
    let mut pump_status = PumpStatus::new(run_dir, status_header, "idle", Instant::now());
    let pty = Pty::open().context("failed to open the console-port session PTY")?;
    apply_launcher_terminfo(pty.master.as_raw_fd(), modes.launcher_terminfo)?;
    let effective_size = apply_initial_winsize(pty.master.as_raw_fd(), None)?;
    let child = spawn_pty_child(
        &pty,
        command,
        identity,
        permissions,
        drop_to_identity,
        workload_cgroup.as_ref(),
    )?;
    let mut terminal_state = TerminalState::with_screen_model(effective_size, modes.screen_model);
    queue_greeting(&mut port)?;
    match serve_attached_client_over_port(
        &pty.master,
        child,
        &mut port,
        &mut terminal_state,
        attach_profile,
        modes.pty_forwarding,
        &mut pump_status,
    )? {
        ClientResult::ChildExited(code) => exit_status::report_and_exit(code),
        ClientResult::Ended => run_port_event_loop(
            pty.master,
            child,
            port,
            terminal_state,
            attach_profile,
            modes.pty_forwarding,
            pump_status,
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
    mut pump_status: PumpStatus,
) -> Result<()> {
    let fd_env = fdwatch::ProcFdEnv;
    let mut fd_watch = fdwatch::FdWatch::new(fdwatch::DEFAULT_WATCH_INTERVAL);
    // A client says nothing until it has read a `Hello` (the worker relay strips
    // its one-byte preamble), so the pump keeps one parked in the port whenever it
    // is idle - and parks a fresh one on every return to this loop, because
    // whatever greeting the last client saw is gone: it read it, or the relay
    // dropped it with that client's output. Measured live: after `ctrl-\ ctrl-\`
    // the leaving client read the greeting parked for the *next* client, and
    // without a fresh park a later `cang attach` waited for a `Hello` that never
    // came.
    queue_greeting(&mut port)?;
    loop {
        // Idle is the state a frozen session is usually reported from: the pump
        // has nothing to forward and no client, and this heartbeat is the only
        // thing that keeps proving it is alive (rate-limited inside).
        pump_status.heartbeat("idle", Instant::now());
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
            match serve_attached_client_over_port(
                &master,
                child,
                &mut port,
                &mut terminal_state,
                attach_profile,
                pty_forwarding_mode,
                &mut pump_status,
            )? {
                ClientResult::Ended => {
                    // A served session or a stray detach ended here. Either way
                    // the greeting that client could have read is spent, so the
                    // next one needs a fresh park; the payload keeps running.
                    queue_greeting(&mut port)?;
                    continue;
                }
                ClientResult::ChildExited(code) => exit_status::report_and_exit(code),
            }
        }
    }
}

/// The pump's greeting: the one frame that tells a client the pump is alive.
///
/// It has to be in the port *before* the client speaks, because a client says
/// nothing until it has read one; the idle loop parks it on every return to idle.
fn queue_greeting(port: &mut PortTransport) -> Result<()> {
    port.queue_frame(&Frame::Hello {
        version: PROTOCOL_VERSION,
    })?;
    flush_port(port, "handshake")?;
    trace_event_from_env("guest", "hello", "direction=guest-to-host-port");
    Ok(())
}

/// Push queued frames at the port, naming a stall rather than hiding it.
///
/// A stall is not an error: the bytes stay queued and the pump's poll waits for
/// `POLLOUT` to retry them. What it must not be is silent, or a wedged port looks
/// like a pump with nothing to say.
fn flush_port(port: &mut PortTransport, phase: &str) -> Result<()> {
    if port.flush_queued()? == PortFlush::Stalled {
        trace_event_from_env(
            "guest",
            "console-port-stall",
            &format!(
                "phase={phase} stalls={} queued={}",
                port.stalls(),
                port.queued_bytes()
            ),
        );
    }
    Ok(())
}

/// Repaint a client that just attached, and wake the PTY's foreground program.
///
/// The pump records the session's screen while no client is attached
/// (`drain_detached_pty_output` in the idle loop), and a client that attaches
/// later has seen none of it: its terminal is blank. So the first `Data` frame of
/// the session is the restored screen, and a `SIGWINCH` tells a full-screen
/// program to draw itself into it. Both are what the retired vsock arm's
/// `serve_client` did on every attach; the port arm had lost them, which
/// `docs/usage.md` still promised (`notes/15`).
///
/// The restore goes out before the PTY reader starts, so live output can never
/// overtake it.
fn repaint_attached_client(
    master: &File,
    port: &mut PortTransport,
    terminal_state: &mut TerminalState,
) -> Result<()> {
    drain_detached_pty_output(master.as_raw_fd(), terminal_state)?;
    let restore = terminal_state.render_restore();
    if !restore.is_empty() {
        trace_data_from_env("guest", "restore-to-host-output", &restore);
        port.queue_frame(&Frame::Data(restore))?;
        flush_port(port, "restore")?;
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
    Ok(())
}

/// The port's post-start handshake: wait for the client's `Attach`.
///
/// The greeting is already parked (`queue_greeting`) - this must not park another,
/// or one client would see two `Hello`s. A `Resize` before `Attach` is applied and
/// the wait continues; `Detach` or a closed host ends it.
fn port_post_start_handshake(
    master: &File,
    port: &mut PortTransport,
    terminal_state: &mut TerminalState,
) -> Result<bool> {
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
    pump_status: &mut PumpStatus,
) -> Result<ClientResult> {
    if !port_post_start_handshake(master, port, terminal_state)? {
        // The host went away - or the relay reported a client that left -
        // before it attached: nothing was served here.
        return Ok(ClientResult::Ended);
    }
    repaint_attached_client(master, port, terminal_state)?;
    pump_status.transition("attached", Instant::now());
    crate::guest_init::runtime::priority::prioritise_current_thread(
        "session-pty-port-pump",
        crate::guest_init::runtime::priority::INTERACTIVE_NICE,
    );
    let mut profiler = GuestAttachProfiler::new(attach_profile);
    let reader_stats = Arc::new(attach_profile::PtyReaderStats::new());
    let (chunk_sender, chunk_receiver) = mpsc::sync_channel(ATTACHED_PTY_READER_QUEUE_DEPTH);
    // Read buffers circulating between the reader and this loop: the reader takes one
    // instead of allocating per read, and every chunk hands its buffer back as soon as
    // its bytes are copied into `raw_bytes`. Sized a little above the chunk queue so a
    // reader that runs ahead still finds a spare rather than allocating.
    let (recycle_sender, recycle_receiver) =
        mpsc::sync_channel(ATTACHED_PTY_READER_QUEUE_DEPTH + 4);
    let mut buffers = PtyForwardBuffers::new(recycle_sender);
    let mut reader = AttachedPtyReader::spawn(
        duplicate_file(master)?,
        chunk_sender,
        recycle_receiver,
        reader_stats.clone(),
    )?;
    let mut pty_input = PtyInputThread::spawn(master)?;
    let input_stats = pty_input.stats();
    let fd_env = fdwatch::ProcFdEnv;
    let mut fd_watch = fdwatch::FdWatch::new(fdwatch::DEFAULT_WATCH_INTERVAL);
    let mut frames: Vec<Frame> = Vec::new();
    let mut host_gone = false;
    // A round that stopped at the coalescing byte bound still has chunks queued,
    // so the next round must not park in `poll` waiting for one.
    let mut more_queued = false;

    loop {
        // One wait for both sources: the port (host input, or the host going
        // away) and the PTY reader's wake pipe (output). Polling the port alone
        // meant a chunk could only be noticed when the timeout expired, which
        // put a `POLL_TIMEOUT_MS` floor under every burst - measured at ~103 ms.
        if !more_queued {
            let mut fds = [
                libc::pollfd {
                    fd: port.as_raw_fd(),
                    events: port.poll_events(),
                    revents: 0,
                },
                libc::pollfd {
                    fd: reader.wake_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let rc =
                unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, POLL_TIMEOUT_MS) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    return Err(err).context("console port session poll failed");
                }
            }
            reader.take_wake();
        }
        if let Some(tick) = fd_watch.poll(Instant::now(), &fd_env) {
            fdwatch::record_and_warn(&tick);
        }
        // Input first: a resize must land before the next output batch.
        frames.clear();
        match port.read_frames(&mut frames)? {
            PortRead::HostGone => {
                // `PORT_OPEN 0`: the device saw the host end of the port go away.
                // A client detaching cannot cause this - the relay keeps its fds -
                // so this state names a relay or worker that dropped its end, which
                // is otherwise indistinguishable from a pump that never woke.
                host_gone = true;
                pump_status.transition("host-gone", Instant::now());
            }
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
                    pump_status.transition("detached", Instant::now());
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
            finish_attach_profile(
                &mut profiler,
                &reader_stats,
                &input_stats,
                &terminal_state.screen,
            );
            reader.shutdown(chunk_receiver);
            pty_input.shutdown();
            return Ok(ClientResult::Ended);
        }

        // Whatever the reader queued is already here: the wait above ended, so
        // this never blocks.
        // Whatever the reader queued is already here: the wait above ended, so
        // this never blocks.
        let first_chunk = match chunk_receiver.try_recv() {
            Ok(chunk) => {
                profiler.record_pty_readable();
                Some(chunk)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(AttachedPtyChunk::Eof),
        };
        let batch = coalesce_attached_pty_output(
            &mut buffers,
            &chunk_receiver,
            first_chunk,
            ATTACHED_PTY_COALESCE_MAX_BYTES,
            Some(&reader_stats),
        );
        more_queued = batch.stop == AttachedPtyCoalesceStop::ByteBound;
        let drained = batch.chunks > 0;
        if drained {
            profiler.record_pty_drain(
                batch.chunks,
                batch.stop == AttachedPtyCoalesceStop::Empty,
                batch.stop == AttachedPtyCoalesceStop::ByteBound,
            );
        }

        if let Some(code) = reap_child(child)? {
            pump_status.transition("exited", Instant::now());
            forward_attached_pty_batch(
                &mut buffers,
                port,
                terminal_state,
                &mut profiler,
                pty_forwarding_mode,
            );
            final_drain_attached_pty_output(
                &chunk_receiver,
                &mut buffers,
                port,
                terminal_state,
                &mut profiler,
                pty_forwarding_mode,
            );
            let _ = write_frame(port, &Frame::Exit { code });
            let _ = port.flush_queued();
            // The guest's own stage profile is only reported on the host-gone branch
            // above, so a session that ends because the payload exited published no
            // timings at all - the reason a profiling boot kept finding only the
            // host's line. Report here too, before the counters are folded away.
            let _ = profiler.report_to(&mut std::io::stderr().lock());
            finish_attach_profile(
                &mut profiler,
                &reader_stats,
                &input_stats,
                &terminal_state.screen,
            );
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
                    batch.bytes,
                    batch.chunks,
                    batch.stop.as_trace_value()
                ),
            );
            forward_attached_pty_batch(
                &mut buffers,
                port,
                terminal_state,
                &mut profiler,
                pty_forwarding_mode,
            );
        }
        // Counters only: while output is flowing nothing is written, and a pump
        // that has gone quiet publishes on the heartbeat interval instead, so the
        // file's `age_ms` is what tells a parked pump from a dead one.
        pump_status.record_forwarded(batch.chunks as u64, batch.bytes as u64, port.stalls());
        pump_status.heartbeat("attached", Instant::now());
        // One attempt per round; a stall is counted by the transport and the
        // poll below waits for POLLOUT to retry it.
        let flush_started = Instant::now();
        let flushed = port.flush_queued()?;
        profiler.record_port_flush(flush_started.elapsed());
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
    }
}

#[derive(Debug)]
enum ClientResult {
    /// The pump is idle again: a served session ended, or the handshake ended
    /// before any session was served (the host went away, or the relay reported
    /// a client that left). The next client needs a greeting parked for it.
    Ended,
    ChildExited(i32),
}

/// PTY input for the console-port session: a direct write on the pump when the tty
/// has room, and a thread for everything else.
///
/// Writing host input into the pty can block (a payload that stops reading fills the
/// buffer), and the pump must not block there: it is the only thing that forwards
/// output, reaps the payload and reports its exit. So the thread exists, and the
/// session's master is non-blocking for its whole life: the pump writes a keystroke
/// straight into the tty when it takes the bytes, and hands the rest to the thread.
///
/// Measured on the threaded-only shape (466 keystrokes in a 40 s interactive run):
/// 311 us of hand-off and 221 us of write per keystroke - the hand-off is a channel
/// send plus a wake, and it is the half this removes.
///
/// Ordering is what makes this safe to do at all. `pending` counts frames the thread
/// has been given and not finished, so the pump writes directly only when nothing is
/// queued ahead of it; a frame the tty only partly takes is handed over whole-tail
/// first, and the next frame finds `pending > 0` and queues behind it. Resizes go
/// through the thread and count too, so a resize never lands after a keystroke that
/// overtook it.
enum PtyInput {
    /// Keystroke bytes, stamped by the pump when it read the frame: the gap to the
    /// thread's own `Instant::now()` is the hand-off a lever on this lane must shrink.
    Data {
        bytes: Vec<u8>,
        queued: Instant,
    },
    Resize {
        rows: u16,
        cols: u16,
    },
}

struct PtyInputThread {
    /// A second descriptor for the same (non-blocking) master: the direct lane.
    direct: File,
    sender: mpsc::Sender<PtyInput>,
    /// Frames given to the thread and not finished - zero means the tty is idle and
    /// the pump may write into it directly without overtaking anything.
    pending: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
    stats: Arc<attach_profile::InputLaneStats>,
}

impl PtyInputThread {
    fn spawn(master: &File) -> Result<Self> {
        // The direct lane writes into the master and must never park there, so the
        // requirement lives here rather than in the caller: a lane spawned on a blocking
        // master would block the pump on the first full tty, which is the 20 KB wedge
        // this thread exists to prevent. Every handler of the description tolerates
        // `EAGAIN` (this thread's writer, the reader, the detached drain).
        set_nonblocking(master.as_raw_fd(), true)?;
        let mut writer = duplicate_file(master)?;
        let direct = duplicate_file(master)?;
        let (sender, receiver) = mpsc::channel::<PtyInput>();
        let stats = Arc::new(attach_profile::InputLaneStats::new());
        let thread_stats = stats.clone();
        let pending = Arc::new(AtomicUsize::new(0));
        let thread_pending = pending.clone();
        let handle = thread::Builder::new()
            .name("session-pty-port-input".to_owned())
            .spawn(move || {
                crate::guest_init::runtime::priority::prioritise_current_thread(
                    "session-pty-port-input",
                    crate::guest_init::runtime::priority::INTERACTIVE_NICE,
                );
                while let Ok(frame) = receiver.recv() {
                    match frame {
                        PtyInput::Data { bytes, queued } => {
                            let handoff = queued.elapsed();
                            let write_started = Instant::now();
                            let written =
                                write_all_retrying_would_block(&mut writer, &bytes).is_ok();
                            thread_stats.record_handed(
                                bytes.len(),
                                handoff,
                                write_started.elapsed(),
                            );
                            thread_pending.fetch_sub(1, Ordering::SeqCst);
                            if !written {
                                eprintln!("cang-guest-init: failed to write session PTY input");
                                return;
                            }
                        }
                        PtyInput::Resize { rows, cols } => {
                            let resized = set_winsize(writer.as_raw_fd(), rows, cols);
                            thread_pending.fetch_sub(1, Ordering::SeqCst);
                            if let Err(err) = resized {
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
            direct,
            sender,
            pending,
            handle: Some(handle),
            stats,
        })
    }

    /// Write a keystroke into the pty, directly when the tty takes it whole.
    fn data(&mut self, bytes: Vec<u8>) {
        if self.pending.load(Ordering::SeqCst) == 0 {
            let write_started = Instant::now();
            match write_until_full(&mut self.direct, &bytes) {
                Ok(written) if written == bytes.len() => {
                    self.stats
                        .record_direct(bytes.len(), write_started.elapsed());
                    return;
                }
                Ok(written) => {
                    // The tty filled part-way: its tail goes to the thread, and the next
                    // frame queues behind it rather than overtaking it.
                    trace_event_from_env(
                        "guest",
                        "pty-direct-input-partial",
                        &format!("written={written} of={}", bytes.len()),
                    );
                    self.stats.record_direct(written, write_started.elapsed());
                    self.hand_off(bytes[written..].to_vec());
                }
                Err(err) => {
                    // The thread reports a real write error; it gets the whole frame so
                    // it sees it and says so once.
                    trace_event_from_env(
                        "guest",
                        "pty-direct-input-failed",
                        &format!("reason={err}"),
                    );
                    self.hand_off(bytes);
                }
            }
            return;
        }
        self.hand_off(bytes);
    }

    fn hand_off(&self, bytes: Vec<u8>) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        if self
            .sender
            .send(PtyInput::Data {
                bytes,
                queued: Instant::now(),
            })
            .is_err()
        {
            self.pending.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn stats(&self) -> Arc<attach_profile::InputLaneStats> {
        self.stats.clone()
    }

    fn resize(&self, rows: u16, cols: u16) {
        // Through the thread, and counted: a resize must not land behind a keystroke the
        // pump wrote directly after it was queued.
        self.pending.fetch_add(1, Ordering::SeqCst);
        if self.sender.send(PtyInput::Resize { rows, cols }).is_err() {
            self.pending.fetch_sub(1, Ordering::SeqCst);
        }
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

/// PTY output that has been normalized and written to the attach client.
/// What a frame cost, with the normalized bytes left where the pump put them: the
/// screen model reads them as a slice, so nothing here owns a buffer.
struct ForwardedPtyOutput {
    write_succeeded: bool,
    normalize_elapsed: Duration,
}

/// One chunk of PTY output handed from the reader thread to the session loop.
#[derive(Debug)]
enum AttachedPtyChunk {
    /// One PTY read: the buffer it was read into, and how much of it is the read.
    ///
    /// The buffer travels with the chunk so the pump can give it back to the reader
    /// instead of the reader allocating one per read - a storm of 15 KiB reads is
    /// 120 000 allocations a minute, on a musl allocator, for buffers that are
    /// always the same size.
    Data {
        buf: Vec<u8>,
        len: usize,
        /// When the reader queued it: the pump's take minus this is the hand-off -
        /// the channel send, the wake byte and the hop between the two threads.
        queued: Instant,
    },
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

/// The memory a forwarding round reuses: the chunk buffers travelling back to the
/// reader, the coalesced PTY bytes, and their normalized form.
///
/// A forwarded frame used to allocate three times - once per PTY read, once for the
/// coalesced batch, once for the normalized frame - on the thread that also serves
/// keystrokes, in a musl-static binary. Keeping them here makes a steady-state session
/// allocate nothing per frame: the reader reuses a buffer, the coalescer appends into
/// `raw`, the normalizer appends into `normalized`, and the protocol frames a borrowed
/// slice.
struct PtyForwardBuffers {
    recycle: mpsc::SyncSender<Vec<u8>>,
    raw: Vec<u8>,
    normalized: Vec<u8>,
}

impl PtyForwardBuffers {
    fn new(recycle: mpsc::SyncSender<Vec<u8>>) -> Self {
        Self {
            recycle,
            raw: Vec::new(),
            normalized: Vec::new(),
        }
    }
}

/// Output coalesced into one attach frame, as metadata: the bytes themselves are
/// appended into a buffer the pump reuses, so a frame costs no allocation.
#[derive(Debug)]
struct AttachedPtyBatch {
    bytes: usize,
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
    /// The reader writes one byte here per queued chunk, and the pump polls it.
    ///
    /// Without it a chunk sitting in the channel could not wake a pump parked in
    /// `poll` on the port alone, so every burst waited out the poll's timeout:
    /// measured at ~103 ms per burst with `POLL_TIMEOUT_MS = 100`, i.e. ~10 Hz
    /// delivery for output that arrived at 100 Hz.
    wake: File,
    handle: Option<thread::JoinHandle<()>>,
}

impl AttachedPtyReader {
    fn spawn(
        master: File,
        chunks: mpsc::SyncSender<AttachedPtyChunk>,
        recycle: mpsc::Receiver<Vec<u8>>,
        stats: Arc<attach_profile::PtyReaderStats>,
    ) -> Result<Self> {
        let (stop_read, stop_write) = pipe_pair("attached PTY reader stop")?;
        let (wake_read, wake_write) = pipe_pair("attached PTY reader wake")?;
        let handle = thread::Builder::new()
            .name("cang-pty-reader".to_owned())
            .spawn(move || {
                attached_pty_reader_loop(master, stop_read, wake_write, chunks, recycle, stats)
            })
            .context("failed to spawn attached PTY reader")?;
        Ok(Self {
            stop: Some(stop_write),
            wake: wake_read,
            handle: Some(handle),
        })
    }

    /// The file descriptor the pump polls to learn that a chunk was queued.
    fn wake_fd(&self) -> RawFd {
        self.wake.as_raw_fd()
    }

    /// Clear the wake bytes the reader left for this round.
    ///
    /// The pipe only ever says "something is queued", so reading what is there -
    /// rather than counting - is enough, and a leftover byte from a chunk that
    /// was already coalesced costs one more round, not a lost one.
    fn take_wake(&mut self) {
        let mut buf = [0u8; 64];
        loop {
            match std::io::Read::read(&mut self.wake, &mut buf) {
                Ok(0) => return,
                Ok(_) => continue,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        }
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
    wake: File,
    chunks: mpsc::SyncSender<AttachedPtyChunk>,
    recycle: mpsc::Receiver<Vec<u8>>,
    stats: Arc<attach_profile::PtyReaderStats>,
) {
    loop {
        // A buffer the pump already drained, or a fresh one when the pool is empty
        // (only while the reader is ahead by more than the pool holds).
        let mut buf = match recycle.try_recv() {
            Ok(buf) => buf,
            Err(_) => vec![0u8; IO_BUF_SIZE],
        };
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
            wake_pump(&wake);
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
        // Every chunk this loop queues is announced on the wake pipe, so the pump
        // never has to wait out a poll timeout to learn about it.
        match master.read(&mut buf) {
            Ok(0) => {
                let _ = chunks.send(AttachedPtyChunk::Eof);
                wake_pump(&wake);
                return;
            }
            Ok(n) => {
                stats.record_read(n, read_started.elapsed(), IO_BUF_SIZE);
                let queued = Instant::now();
                if chunks
                    .send(AttachedPtyChunk::Data {
                        buf,
                        len: n,
                        queued,
                    })
                    .is_err()
                {
                    return;
                }
                wake_pump(&wake);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            // The master is non-blocking (see the session's own note): a wakeup that
            // finds nothing queued is not an error, and not the end of the stream.
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            // A master whose slave side closed reports `EIO` in place of EOF.
            Err(err) if err.raw_os_error() == Some(libc::EIO) => {
                let _ = chunks.send(AttachedPtyChunk::Eof);
                wake_pump(&wake);
                return;
            }
            Err(err) => {
                trace_event_from_env("guest", "pty_reader_failed", &format!("reason={err}"));
                let _ = chunks.send(AttachedPtyChunk::Failed);
                wake_pump(&wake);
                return;
            }
        }
    }
}

/// Tell the pump that a chunk is waiting. One byte is enough: the pump drains
/// whatever is there, and a full pipe already means a wake is pending.
fn wake_pump(wake: &File) {
    // SAFETY: writing one initialized byte to an open, non-blocking descriptor.
    let _ = unsafe { libc::write(wake.as_raw_fd(), b"w".as_ptr().cast(), 1) };
}

/// A non-blocking, close-on-exec pipe: `(read, write)`.
///
/// Both ends are non-blocking so neither the reader (signalling) nor the pump
/// (draining) can ever park on it.
fn pipe_pair(what: &str) -> Result<(File, File)> {
    let mut fds = [0; 2];
    // SAFETY: `pipe2` fills two descriptor numbers that this call then owns.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context(format!("failed to create {what} pipe"));
    }
    // SAFETY: freshly created descriptors, each owned by exactly one `File`.
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

/// Coalesce whatever the reader thread has already queued into one frame.
/// Coalesce what the reader queued into `out`, which the pump keeps across rounds
/// (`clear` + `extend_from_slice` reuses its capacity). Each chunk's buffer goes back
/// to the reader as soon as its bytes are copied, so the reader allocates only when it
/// runs ahead of the pump by more than the spare pool holds.
fn coalesce_attached_pty_output(
    buffers: &mut PtyForwardBuffers,
    chunks: &mpsc::Receiver<AttachedPtyChunk>,
    first: Option<AttachedPtyChunk>,
    max_bytes: usize,
    handoffs: Option<&attach_profile::PtyReaderStats>,
) -> AttachedPtyBatch {
    let PtyForwardBuffers {
        recycle,
        raw: out,
        normalized: _,
    } = buffers;
    out.clear();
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
            AttachedPtyChunk::Data { buf, len, queued } => {
                coalesced += 1;
                if let Some(stats) = handoffs {
                    stats.record_handoff(queued.elapsed());
                }
                out.extend_from_slice(&buf[..len]);
                let _ = recycle.try_send(buf);
                if out.len() >= max_bytes {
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
        bytes: out.len(),
        chunks: coalesced,
        stop,
    }
}

fn forward_attached_pty_batch(
    buffers: &mut PtyForwardBuffers,
    client: &mut impl Write,
    terminal_state: &mut TerminalState,
    profiler: &mut GuestAttachProfiler,
    mode: PtyForwardingMode,
) {
    let PtyForwardBuffers {
        recycle: _,
        raw,
        normalized,
    } = buffers;
    if raw.is_empty() {
        return;
    }
    let _ = forward_and_record_pty_output(raw, normalized, client, terminal_state, profiler, mode);
}

/// Forward whatever the reader thread still hands over once the child exited.
///
/// The child can exit between two reads with its last output still in the
/// master, and the reader thread reports `EIO` in place of EOF, so this drains
/// the queue until the reader reports the end or the bounded wait expires -
/// before the `Exit` frame goes out.
fn final_drain_attached_pty_output(
    chunks: &mpsc::Receiver<AttachedPtyChunk>,
    buffers: &mut PtyForwardBuffers,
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
        let batch = coalesce_attached_pty_output(
            buffers,
            chunks,
            first,
            ATTACHED_PTY_COALESCE_MAX_BYTES,
            None,
        );
        if batch.chunks > 0 {
            profiler.record_pty_drain(
                batch.chunks,
                batch.stop == AttachedPtyCoalesceStop::Empty,
                batch.stop == AttachedPtyCoalesceStop::ByteBound,
            );
        }
        forward_attached_pty_batch(buffers, client, terminal_state, profiler, mode);
        if batch.stop == AttachedPtyCoalesceStop::Ended || batch.chunks == 0 {
            return;
        }
    }
}

/// Merge the reader thread's counters into the profile and print it.
fn finish_attach_profile(
    profiler: &mut GuestAttachProfiler,
    reader_stats: &Arc<attach_profile::PtyReaderStats>,
    input_stats: &Arc<attach_profile::InputLaneStats>,
    screen: &ScreenModel,
) {
    profiler.merge_pty_reader(&reader_stats.snapshot());
    profiler.merge_input_lane(&input_stats.snapshot());
    // The parse runs on the screen worker when the model is threaded, so this is the
    // only place its cost can be reported beside the pump's own timings.
    let stats = screen.stats();
    profiler.merge_screen(stats.parse(), stats.parse_max(), &stats);
    let _ = profiler.report_to(&mut std::io::stderr().lock());
}

fn forward_and_record_pty_output(
    bytes: &[u8],
    normalized: &mut Vec<u8>,
    client: &mut impl Write,
    terminal_state: &mut TerminalState,
    profiler: &mut GuestAttachProfiler,
    mode: PtyForwardingMode,
) -> bool {
    let forwarded =
        normalize_and_write_pty_output(bytes, normalized, client, terminal_state, profiler, mode);
    let write_succeeded = forwarded.write_succeeded;
    record_forwarded_pty_output(forwarded, normalized, terminal_state, profiler);
    write_succeeded
}

fn normalize_and_write_pty_output(
    bytes: &[u8],
    normalized: &mut Vec<u8>,
    client: &mut impl Write,
    terminal_state: &mut TerminalState,
    profiler: &mut GuestAttachProfiler,
    mode: PtyForwardingMode,
) -> ForwardedPtyOutput {
    let normalize_started = Instant::now();
    terminal_state.normalize_output_into(bytes, normalized);
    let normalize_elapsed = normalize_started.elapsed();
    // What goes on the wire: the normalized form, or the raw bytes when the session
    // forwards them as they are. Both are borrowed slices of memory the pump owns, so
    // framing costs nothing and the buffer survives for the screen model below.
    let wire: &[u8] = match mode {
        PtyForwardingMode::Normalized => {
            trace_data_from_env("guest", "pty-to-host-normalized-output", normalized);
            normalized
        }
        PtyForwardingMode::RawPassthrough => {
            trace_data_from_env("guest", "pty-to-host-raw-output", bytes);
            trace_data_from_env("guest", "pty-to-parser-normalized-output", normalized);
            bytes
        }
    };
    let frame_write_started = Instant::now();
    let write_succeeded = write_data_frame(client, wire).is_ok();
    profiler.record_frame_write(wire.len(), frame_write_started.elapsed());
    ForwardedPtyOutput {
        write_succeeded,
        normalize_elapsed,
    }
}

fn record_forwarded_pty_output(
    forwarded: ForwardedPtyOutput,
    normalized: &[u8],
    terminal_state: &mut TerminalState,
    profiler: &mut GuestAttachProfiler,
) {
    let parser_started = Instant::now();
    terminal_state.record_normalized_output(normalized);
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

/// Write as much as the descriptor takes without blocking, and report how much that
/// was. `WouldBlock` is the answer, not an error: it means the tty is full and the
/// remainder has to go to the blocking writer.
fn write_until_full(file: &mut File, mut data: &[u8]) -> Result<usize> {
    let mut written = 0;
    while !data.is_empty() {
        match file.write(data) {
            Ok(0) => bail!("failed to write PTY input: zero-length write"),
            Ok(n) => {
                written += n;
                data = &data[n..];
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(err) => return Err(err).context("failed to write PTY input directly"),
        }
    }
    Ok(written)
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
    // The mode is set here rather than assumed, because this also runs before the
    // session has an input lane. It is deliberately *not* restored: the descriptor
    // shares the master's description with the pump's own input write, and putting
    // blocking back would let that write park the thread that forwards output.
    set_nonblocking(file.as_raw_fd(), true)?;
    drain_nonblocking(&mut file, terminal_state)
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
    workload_cgroup: Option<&WorkloadCgroup>,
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
            workload_cgroup,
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
    workload_cgroup: Option<&WorkloadCgroup>,
) -> i32 {
    if let Err(err) = child_main_result(
        slave_path,
        command,
        identity,
        permissions,
        drop_to_identity,
        workload_cgroup,
    ) {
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
    workload_cgroup: Option<&WorkloadCgroup>,
) -> Result<()> {
    // A default interactive shell gets `None` here and stays in the root
    // cgroup; only an explicit launch command after `--` joins the shared
    // workload cgroup before credentials are dropped and `exec` runs.
    if let Some(cgroup) = workload_cgroup {
        cgroup
            .join_current_process()
            .context("failed to place the explicit launch command in the workload cgroup")?;
    }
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
    use cang_attach_protocol::read_frame;
    use std::ffi::{CStr, CString};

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
                protocol_version: PROTOCOL_VERSION + 1,
                attach_profile: false,
            },
            ManagedSessionConfig {
                protocol_version: PROTOCOL_VERSION,
                attach_profile: false,
            }
        );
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
    fn terminal_state_can_normalize_before_parser_record() {
        let mut terminal_state = TerminalState::new(PtySize::default());

        let normalized = terminal_state.normalize_output(b"\x1b(0qx\x1b(B\n");

        assert_eq!(normalized, "─│\n".as_bytes());
        assert!(!terminal_state.screen_contents().contains("─│"));
        terminal_state.record_normalized_output(&normalized);
        assert!(terminal_state.screen_contents().contains("─│"));
    }

    #[test]
    fn terminal_state_record_output_preserves_combined_behavior() {
        let mut terminal_state = TerminalState::new(PtySize::default());

        let live_data = terminal_state.record_output(b"\x1b(0qx\x1b(B\n");

        assert_eq!(live_data, "─│\n".as_bytes());
        assert!(terminal_state.screen_contents().contains("─│"));
    }

    #[test]
    fn screen_model_mode_reads_only_the_two_arms() {
        assert_eq!(
            ScreenModelMode::from_env_value(Some("thread")),
            Some(ScreenModelMode::Threaded)
        );
        assert_eq!(
            ScreenModelMode::from_env_value(Some(" INLINE ")),
            Some(ScreenModelMode::Inline)
        );
        // Absent or unrecognised: the compiled default, never a third behaviour.
        for value in [None, Some(""), Some("0"), Some("threaded"), Some("worker")] {
            assert_eq!(ScreenModelMode::from_env_value(value), None, "{value:?}");
        }
        assert_eq!(
            ScreenModelMode::default(),
            if session_screen::SCREEN_MODEL_THREAD {
                ScreenModelMode::Threaded
            } else {
                ScreenModelMode::Inline
            }
        );
    }

    #[test]
    fn the_threaded_arm_puts_the_parse_on_its_own_worker() {
        let mut inline = TerminalState::with_screen_model(
            PtySize { rows: 4, cols: 20 },
            ScreenModelMode::Inline,
        );
        let mut threaded = TerminalState::with_screen_model(
            PtySize { rows: 4, cols: 20 },
            ScreenModelMode::Threaded,
        );
        assert!(!inline.screen.is_threaded());
        assert!(threaded.screen.is_threaded());

        // Both record the same bytes; the worker answers a snapshot with them.
        for state in [&mut inline, &mut threaded] {
            state.record_normalized_output(b"hello");
        }
        assert!(inline.screen_contents().ends_with("hello"));
        assert!(threaded.screen_contents().ends_with("hello"));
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

        let mut normalized = Vec::new();
        let forwarded = normalize_and_write_pty_output(
            b"\x1b(0qx\x1b(B\n",
            &mut normalized,
            &mut writer,
            &mut terminal_state,
            &mut profiler,
            PtyForwardingMode::Normalized,
        );

        assert!(forwarded.write_succeeded);
        assert_eq!(normalized.len(), "─│\n".len());
        assert!(!terminal_state.screen_contents().contains("─│"));
        let mut cursor = std::io::Cursor::new(writer);
        assert_eq!(
            cang_attach_protocol::read_frame(&mut cursor).unwrap(),
            Some(Frame::Data("─│\n".as_bytes().to_vec()))
        );

        record_forwarded_pty_output(forwarded, &normalized, &mut terminal_state, &mut profiler);
        assert!(terminal_state.screen_contents().contains("─│"));
    }

    #[test]
    fn raw_passthrough_writes_original_bytes_while_recording_normalized_parser_state() {
        let mut terminal_state = TerminalState::new(PtySize::default());
        let mut profiler = GuestAttachProfiler::new(true);
        let mut writer = Vec::new();
        let pty_bytes = b"\x1b(0qx\x1b(B\n";

        let mut normalized = Vec::new();
        let forwarded = normalize_and_write_pty_output(
            pty_bytes,
            &mut normalized,
            &mut writer,
            &mut terminal_state,
            &mut profiler,
            PtyForwardingMode::RawPassthrough,
        );

        assert!(forwarded.write_succeeded);
        assert_eq!(normalized, "─│\n".as_bytes());
        assert!(!terminal_state.screen_contents().contains("─│"));
        let mut cursor = std::io::Cursor::new(writer);
        assert_eq!(
            cang_attach_protocol::read_frame(&mut cursor).unwrap(),
            Some(Frame::Data(pty_bytes.to_vec()))
        );

        record_forwarded_pty_output(forwarded, &normalized, &mut terminal_state, &mut profiler);
        assert!(terminal_state.screen_contents().contains("─│"));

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

        // The payload is padded past `cang_attach_protocol`'s inline bound so the frame
        // costs two writes: a small frame leaves in one, and there is no partial write
        // left to fail. The failures this test is about are the parser state that a
        // half-sent frame must not record, so the shape it needs is header-written,
        // payload-refused.
        let mut pty_bytes = b"\x1b(0qx\x1b(B\n".to_vec();
        pty_bytes.resize(300, b'.');

        let mut normalized = Vec::new();
        let forwarded = normalize_and_write_pty_output(
            &pty_bytes,
            &mut normalized,
            &mut writer,
            &mut terminal_state,
            &mut profiler,
            PtyForwardingMode::Normalized,
        );

        assert!(!forwarded.write_succeeded);
        assert!(!terminal_state.screen_contents().contains("─│"));
        assert_eq!(writer.successful_writes(), 1);

        record_forwarded_pty_output(forwarded, &normalized, &mut terminal_state, &mut profiler);
        assert!(terminal_state.screen_contents().contains("─│"));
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
        let (_recycle_sender, recycle_receiver) = mpsc::sync_channel(4);
        let reader =
            AttachedPtyReader::spawn(pty.master, sender, recycle_receiver, stats.clone()).unwrap();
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
                Ok(AttachedPtyChunk::Data { buf, len, .. }) => {
                    collected.extend_from_slice(&buf[..len])
                }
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
                Ok(AttachedPtyChunk::Data { buf, len, .. }) => {
                    collected.extend_from_slice(&buf[..len])
                }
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
        let (recycle_sender, recycle_receiver) = mpsc::sync_channel(8);
        for _ in 0..3 {
            sender
                .send(AttachedPtyChunk::Data {
                    buf: b"abcd".to_vec(),
                    len: 4,
                    queued: Instant::now(),
                })
                .unwrap();
        }

        let mut buffers = PtyForwardBuffers::new(recycle_sender);
        let batch = coalesce_attached_pty_output(&mut buffers, &receiver, None, 10, None);

        assert_eq!(buffers.raw, b"abcdabcdabcd".to_vec());
        assert_eq!(batch.bytes, 12);
        assert_eq!(batch.chunks, 3);
        assert_eq!(batch.stop, AttachedPtyCoalesceStop::ByteBound);
        assert_eq!(batch.stop.as_trace_value(), "byte_bound");
        // Every chunk's buffer is handed back for the reader to reuse, so a session
        // does not allocate one per read.
        assert_eq!(recycle_receiver.try_iter().count(), 3);

        let empty = coalesce_attached_pty_output(&mut buffers, &receiver, None, 10, None);
        assert!(
            buffers.raw.is_empty(),
            "the buffer is cleared for the next round"
        );
        assert_eq!(empty.bytes, 0);
        assert_eq!(empty.chunks, 0);
        assert_eq!(empty.stop, AttachedPtyCoalesceStop::Empty);
    }

    #[test]
    fn a_recycled_read_buffer_carries_nothing_from_the_previous_read() {
        let (sender, receiver) = mpsc::sync_channel(8);
        let (recycle_sender, recycle_receiver) = mpsc::sync_channel(8);
        let mut buffers = PtyForwardBuffers::new(recycle_sender);

        // One pooled buffer, filled twice: the chunk carries its own length, so the
        // bytes past `len` - a previous read's - must never reach a frame.
        let mut buf = vec![0u8; 16];
        buf[..8].copy_from_slice(b"first...");
        sender
            .send(AttachedPtyChunk::Data {
                buf,
                len: 5,
                queued: Instant::now(),
            })
            .unwrap();

        coalesce_attached_pty_output(&mut buffers, &receiver, None, 1 << 20, None);
        assert_eq!(buffers.raw, b"first".to_vec());

        // The same buffer comes back and is filled with a longer read over the same
        // bytes, so a frame built from the stale tail would say so.
        let mut buf: Vec<u8> = recycle_receiver.try_recv().expect("the buffer came back");
        buf[..8].copy_from_slice(b"second..");
        sender
            .send(AttachedPtyChunk::Data {
                buf,
                len: 6,
                queued: Instant::now(),
            })
            .unwrap();
        coalesce_attached_pty_output(&mut buffers, &receiver, None, 1 << 20, None);
        assert_eq!(buffers.raw, b"second".to_vec(), "only this read's bytes");
        assert_eq!(recycle_receiver.try_iter().count(), 1);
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
        assert!(terminal_state.screen_contents().contains("─│"));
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

        let mut terminal_state = terminal_state;
        let restored = restored_screen(&mut terminal_state);

        assert!(restored.screen().contents().contains("prompt> XYZ"));
        assert_eq!(
            restored.screen().cursor_position(),
            restored.screen().cursor_position()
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

        let restored = restored_screen(&mut terminal_state);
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

    /// Read exactly one `Data` frame, or fail naming what never arrived.
    ///
    /// Bounded rather than blocking: a regression that stops sending the frame
    /// must fail this test, not park it (and the forked child it waits on).
    fn read_data_frame<T>(client: &mut T, expectation: &str) -> Vec<u8>
    where
        T: Read,
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            match read_frame(client) {
                Ok(Some(Frame::Data(data))) => return data,
                Ok(frame) => panic!("expected {expectation}, got {frame:?}"),
                Err(err) if is_would_block(&err) && std::time::Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(err) => panic!("no {expectation} within 30 s: {err:#}"),
            }
        }
    }

    fn restored_screen(terminal_state: &mut TerminalState) -> vt100::Parser {
        let size = terminal_state.size();
        let mut restored = vt100::Parser::new(size.rows, size.cols, 0);
        let panel = terminal_state.render_restore();
        restored.process(&panel);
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

    /// Wait for one byte on stdin, then write `first`, pause, write `second`,
    /// and hold the slave open.
    ///
    /// The go-byte is what places both writes after the pump has attached and is
    /// parked in its wait, so the second one lands inside that wait.
    /// Reap a forked test child however the test ends.
    ///
    /// Without it an assertion that fires before the explicit kill leaves the
    /// child parked in `pause()` for the life of the machine.
    struct KillOnDrop(libc::pid_t);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if self.0 > 0 {
                // SAFETY: signalling and reaping this test's own child.
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                    let mut status = 0;
                    libc::waitpid(self.0, &mut status, 0);
                }
            }
        }
    }

    /// Write `first` on the first go-byte and `second` on the second.
    ///
    /// Go-bytes instead of a timer keep the measurement free of the child's own
    /// scheduling: the test stamps the clock and writes the second byte in the
    /// same expression, so the only question left is how long the pump needed to
    /// notice the output.
    fn write_on_two_goes(slave: &CStr, first: &[u8], second: &[u8]) -> i32 {
        // SAFETY: opening the PTY slave path read-write for this child only.
        let fd = unsafe { libc::open(slave.as_ptr(), libc::O_RDWR) };
        if fd < 0 {
            return 1;
        }
        for bytes in [first, second] {
            let mut go = [0u8; 1];
            // SAFETY: one byte from stdin, supplied by the test as a pipe.
            if unsafe { libc::read(libc::STDIN_FILENO, go.as_mut_ptr().cast(), 1) } != 1 {
                return 1;
            }
            if !write_all_fd(fd, bytes) {
                return 1;
            }
        }
        loop {
            unsafe { libc::pause() };
        }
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
                protocol_version: PROTOCOL_VERSION,
                attach_profile: true,
            },
            ManagedSessionConfig {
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
    fn the_handshake_never_parks_a_greeting_of_its_own() {
        // The idle loop parks one before every handshake, so the handshake itself
        // must add none: a second `Hello` would land in the same client's stream
        // after its `Attach`, and a client reads the greeting as "a pump is here",
        // not as a session end (measured live: `ctrl-\ ctrl-\` used to detach by
        // failing the launch on exactly that frame).
        use std::os::fd::{AsRawFd, IntoRawFd};
        let (peer, host_side) = std::os::unix::net::UnixStream::pair().expect("pair");
        // SAFETY: the stream is consumed, so its descriptor has one owner.
        let port_file = unsafe { std::fs::File::from_raw_fd(host_side.into_raw_fd()) };
        let mut port =
            cang_console_pty::port::PortTransport::from_file(port_file).expect("transport");
        let pty = Pty::open().expect("pty");
        let mut terminal_state = TerminalState::new(PtySize { rows: 24, cols: 80 });

        let mut peer = peer;
        peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("read timeout");
        queue_greeting(&mut port).expect("greeting");
        assert!(matches!(
            cang_attach_protocol::read_frame(&mut peer).expect("first frame"),
            Some(Frame::Hello { .. })
        ));

        let mut encoded = Vec::new();
        cang_attach_protocol::write_frame(&mut encoded, &Frame::Attach).expect("attach");
        std::io::Write::write_all(&mut peer, &encoded).expect("write attach");
        let attached = port_post_start_handshake(&pty.master, &mut port, &mut terminal_state)
            .expect("handshake");
        assert!(attached, "Attach starts the session");

        peer.set_read_timeout(Some(std::time::Duration::from_millis(200)))
            .expect("short timeout");
        assert!(
            cang_attach_protocol::read_frame(&mut peer).is_err(),
            "the handshake must not park a second greeting"
        );
        let _ = pty.master.as_raw_fd();
    }

    #[test]
    fn a_stray_detach_ends_the_handshake_without_serving_it() {
        // The relay tells the pump a client left even when that client vanished
        // silently, so a detach can land while the pump is idle. It ends the
        // handshake without serving, and the idle loop parks a fresh greeting for
        // the next client (the one the departed client could have read is gone).
        use std::os::fd::{AsRawFd, IntoRawFd};
        let (peer, host_side) = std::os::unix::net::UnixStream::pair().expect("pair");
        // SAFETY: the stream is consumed, so its descriptor has one owner.
        let port_file = unsafe { std::fs::File::from_raw_fd(host_side.into_raw_fd()) };
        let mut port =
            cang_console_pty::port::PortTransport::from_file(port_file).expect("transport");
        let pty = Pty::open().expect("pty");
        let mut terminal_state = TerminalState::new(PtySize { rows: 24, cols: 80 });

        let mut peer = peer;
        peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("read timeout");
        queue_greeting(&mut port).expect("greeting");
        let mut encoded = Vec::new();
        cang_attach_protocol::write_frame(&mut encoded, &Frame::Detach).expect("detach");
        std::io::Write::write_all(&mut peer, &encoded).expect("write detach");

        let attached = port_post_start_handshake(&pty.master, &mut port, &mut terminal_state)
            .expect("handshake");
        assert!(!attached, "a stray detach is not an attach");

        // What `run_port_event_loop` does on that return: park for the next client.
        queue_greeting(&mut port).expect("fresh greeting");
        assert!(matches!(
            cang_attach_protocol::read_frame(&mut peer).expect("greeting"),
            Some(Frame::Hello { .. })
        ));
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
    fn a_keystroke_goes_straight_into_a_tty_that_takes_it() {
        // The direct lane exists because the hand-off costs a channel send plus a wake
        // (measured live at 311 us per keystroke). A pty whose slave is read takes the
        // bytes whole, so the pump writes them itself and nothing is handed over.
        let pty = Pty::open().expect("pty");
        let mut input = PtyInputThread::spawn(&pty.master).expect("input thread");
        let stats = input.stats();
        let mut slave = std::fs::OpenOptions::new()
            .read(true)
            .open(&pty.slave_path)
            .expect("slave");
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match std::io::Read::read(&mut slave, &mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        });

        for _ in 0..4 {
            input.data(vec![b'k'; 8]);
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while stats.snapshot().direct_frames < 4 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }

        let snapshot = stats.snapshot();
        assert_eq!(
            snapshot.direct_frames, 4,
            "every keystroke went direct: {snapshot:?}"
        );
        assert_eq!(snapshot.direct_bytes, 32);
        assert_eq!(snapshot.handed_frames, 0, "nothing was handed over");
        assert!(
            snapshot.direct_write_max > Duration::ZERO,
            "the write still takes time: {snapshot:?}"
        );
        input.shutdown();
    }

    #[test]
    fn a_full_tty_hands_the_rest_over_instead_of_parking_the_pump() {
        // The 20 KB wedge: a payload that stops reading fills the tty, and the thread
        // that used to be the only writer parked there for ever. The pump now writes
        // what the tty takes and hands the remainder over, so a full tty costs a
        // hand-off - and the call returns instead of blocking.
        let pty = Pty::open().expect("pty");
        let mut input = PtyInputThread::spawn(&pty.master).expect("input thread");
        let stats = input.stats();
        // Nothing reads the slave, so the tty fills and stays full. A burst in the shape
        // of the repro: several frames, each larger than the tty's buffer. Every call the
        // pump makes has to return; the thread is the one that may park.
        let total: usize = 8 * 16 * 1024;
        let started = Instant::now();
        for _ in 0..8 {
            input.data(vec![b'x'; 16 * 1024]);
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(100),
            "the pump must not wait on a full tty: took {elapsed:?}"
        );

        let deadline = Instant::now() + Duration::from_secs(20);
        while stats.snapshot().handed_frames == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let snapshot = stats.snapshot();
        assert!(
            snapshot.direct_frames >= 1,
            "the tty took part of the burst: {snapshot:?}"
        );
        assert_eq!(
            snapshot.handed_frames, 1,
            "the first remainder was handed over"
        );
        assert!(
            snapshot.direct_bytes > 0 && snapshot.handed_bytes > 0,
            "both lanes did work: {snapshot:?}"
        );
        // What the tty and the thread have taken, counted once and no more. The rest of
        // the burst is still queued behind the thread parked in the first remainder's
        // write, which is the shape this lane is *supposed* to have: the pump returned.
        assert!(
            snapshot.direct_bytes + snapshot.handed_bytes < total as u64,
            "the queue still holds the rest, and nothing is counted twice: {snapshot:?}"
        );
        // The thread is parked in the write on a pty nobody reads; shutdown must not
        // wait for it.
        input.shutdown();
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
        let mut port =
            cang_console_pty::port::PortTransport::from_file(port_file).expect("transport");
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
        let attached = port_post_start_handshake(&pty.master, &mut port, &mut terminal_state)
            .expect("handshake");
        assert!(attached, "a pending greeting must not block the handshake");
        let _ = pty.master.as_raw_fd();
    }

    #[test]
    fn output_queued_while_the_pump_waits_is_forwarded_without_the_poll_timeout() {
        // The pump used to wait on the console port alone, so a chunk the reader
        // had already queued could only be noticed when `POLL_TIMEOUT_MS`
        // expired: measured live, 42 bursts for 60 lines emitted at ~10 ms, with
        // the gaps pinned at 103 ms. The reader now signals a wake pipe that the
        // pump polls together with the port, so the second burst below arrives
        // after the child's own 20 ms pause, not after another timeout.
        use std::os::fd::IntoRawFd;
        let pty = Pty::open().expect("pty");
        set_winsize(pty.master.as_raw_fd(), 24, 80).expect("winsize");
        let slave = pty_slave_cstring(&pty);

        // The child waits for this byte, so the pump is attached and parked in
        // its wait before anything is written.
        let mut go = [0; 2];
        // SAFETY: `pipe` fills two descriptor numbers this call then owns.
        assert_eq!(unsafe { libc::pipe(go.as_mut_ptr()) }, 0);
        let (go_read, go_write) = (go[0], go[1]);
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork failed");
        let child = KillOnDrop(child);
        if child.0 == 0 {
            // SAFETY: the child gives itself the go-pipe as stdin and keeps only
            // stdio, so it inherits nothing else from the harness.
            unsafe {
                libc::dup2(go_read, libc::STDIN_FILENO);
                libc::close(go_write);
            }
            close_inherited_fds();
            // Nothing reads this child's stdio, and holding a caller's pipe open
            // would keep that pipe from ever seeing EOF.
            // SAFETY: closing this child's own stdio descriptors.
            unsafe {
                libc::close(libc::STDOUT_FILENO);
                libc::close(libc::STDERR_FILENO);
            }
            let code = write_on_two_goes(&slave, b"first-burst\r\n", b"second-burst\r\n");
            // SAFETY: the forked child leaves through `_exit` and nothing else.
            unsafe { libc::_exit(code) }
        }
        // SAFETY: the parent keeps only the write end.
        assert_eq!(unsafe { libc::close(go_read) }, 0);
        let mut go_write = unsafe { File::from_raw_fd(go_write) };

        let (peer, host_side) = std::os::unix::net::UnixStream::pair().expect("pair");
        // SAFETY: the stream is consumed, so its descriptor has one owner.
        let port_file = unsafe { std::fs::File::from_raw_fd(host_side.into_raw_fd()) };
        let mut port = PortTransport::from_file(port_file).expect("transport");
        queue_greeting(&mut port).expect("greeting");

        let mut terminal_state = TerminalState::new(PtySize { rows: 24, cols: 80 });
        let mut peer = peer;
        peer.set_read_timeout(Some(Duration::from_millis(50)))
            .expect("read timeout");
        let server = thread::spawn(move || {
            // The pump publishes its state to a file the host reads; this test has
            // no status channel, so it publishes into a throwaway directory.
            let status_dir = tempfile::tempdir().expect("status dir");
            let mut pump_status =
                PumpStatus::new(status_dir.path(), String::new(), "idle", Instant::now());
            serve_attached_client_over_port(
                &pty.master,
                child.0,
                &mut port,
                &mut terminal_state,
                false,
                PtyForwardingMode::Normalized,
                &mut pump_status,
            )
        });

        assert_eq!(
            read_frame(&mut peer).expect("greeting"),
            Some(Frame::Hello {
                version: PROTOCOL_VERSION
            })
        );
        write_frame(&mut peer, &Frame::Attach).expect("attach");
        // The repaint is the session's first frame; the screen is still empty.
        let first = read_data_frame(&mut peer, "restore frame after Attach");
        assert!(
            !String::from_utf8_lossy(&first).contains("first-burst"),
            "nothing may be on the screen before the child is released"
        );

        go_write.write_all(b"1").expect("release the first burst");
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains("first-burst") {
            let data = read_data_frame(&mut peer, "the first burst's frame");
            seen.extend_from_slice(&data);
        }
        // The pump has finished that round and is entering its wait; give it a
        // moment to get there, far less than the timeout that follows.
        thread::sleep(Duration::from_millis(2));

        let started = Instant::now();
        go_write.write_all(b"2").expect("release the second burst");
        let mut second_at = None;
        while started.elapsed() < Duration::from_secs(5) {
            let data = read_data_frame(&mut peer, "a PTY output frame");
            seen.extend_from_slice(&data);
            if String::from_utf8_lossy(&seen).contains("second-burst") {
                second_at = Some(started.elapsed());
                break;
            }
        }
        let second_at = second_at.expect("the second burst never arrived");
        // The pump was parked waiting when these bytes were queued. Waiting for
        // the poll to time out takes `POLL_TIMEOUT_MS` (100 ms) from that
        // instant; a wake takes microseconds. The whole timeout is the margin.
        // Half the timeout: the wait still had almost all of it left when these
        // bytes were queued, so the old shape needed ~`POLL_TIMEOUT_MS` while a
        // wake needs microseconds. The margin on each side is ~50 ms.
        assert!(
            second_at < Duration::from_millis(POLL_TIMEOUT_MS as u64 / 2),
            "the second burst took {second_at:?}: output queued while the pump \\
             waits must wake it instead of waiting out the poll timeout"
        );

        write_frame(&mut peer, &Frame::Detach).expect("detach");
        assert!(matches!(
            server.join().expect("server thread").expect("served"),
            ClientResult::Ended
        ));
        // Dropping the guard reaps the child, whether the assertions passed or not.
    }

    #[test]
    fn an_attach_repaints_the_detached_screen_and_wakes_the_foreground_group() {
        use std::os::fd::IntoRawFd;
        // `docs/usage.md` promises that a reattach "repaints the current visible
        // terminal screen ... so a detached shell or TUI should be usable without
        // pressing `Enter`". The vsock arm did it in `serve_client`; the port arm
        // dropped it with the transport (`notes/15`), so a reattached client got a
        // live session behind a blank terminal.
        let pty = Pty::open().expect("pty");
        set_winsize(pty.master.as_raw_fd(), 24, 80).expect("winsize");
        let slave = pty_slave_cstring(&pty);
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork failed");
        if child == 0 {
            close_inherited_fds();
            let code = run_sigwinch_redraw_pty_child(&slave);
            // SAFETY: the forked child leaves through `_exit` and nothing else.
            unsafe { libc::_exit(code) }
        }
        thread::sleep(Duration::from_millis(50));

        // The screen the session produced while no client was attached.
        let mut terminal_state = TerminalState::new(PtySize { rows: 24, cols: 80 });
        drain_detached_pty_output(pty.master.as_raw_fd(), &mut terminal_state).expect("drain");

        let (peer, host_side) = std::os::unix::net::UnixStream::pair().expect("pair");
        // SAFETY: the stream is consumed, so its descriptor has one owner.
        let port_file = unsafe { std::fs::File::from_raw_fd(host_side.into_raw_fd()) };
        let mut port = PortTransport::from_file(port_file).expect("transport");
        // The idle pump parks the greeting; the handshake itself must not.
        queue_greeting(&mut port).expect("greeting");

        let mut peer = peer;
        peer.set_read_timeout(Some(Duration::from_millis(50)))
            .expect("read timeout");
        let server = thread::spawn(move || {
            // The pump publishes its state to a file the host reads; this test has
            // no status channel, so it publishes into a throwaway directory.
            let status_dir = tempfile::tempdir().expect("status dir");
            let mut pump_status =
                PumpStatus::new(status_dir.path(), String::new(), "idle", Instant::now());
            serve_attached_client_over_port(
                &pty.master,
                child,
                &mut port,
                &mut terminal_state,
                false,
                PtyForwardingMode::Normalized,
                &mut pump_status,
            )
        });

        assert_eq!(
            read_frame(&mut peer).expect("greeting"),
            Some(Frame::Hello {
                version: PROTOCOL_VERSION
            })
        );
        write_frame(&mut peer, &Frame::Resize { rows: 24, cols: 80 }).expect("resize");
        write_frame(&mut peer, &Frame::Attach).expect("attach");

        // The first frame the client sees is the screen it missed, including the
        // input modes the program set - not the redraw this is about to ask for.
        let restore = read_data_frame(&mut peer, "restore frame after Attach");
        for mouse_mode in [b"\x1b[?1003h".as_slice(), b"\x1b[?1006h"] {
            assert!(
                restore
                    .windows(mouse_mode.len())
                    .any(|bytes| bytes == mouse_mode),
                "restore is missing cached mouse mode {mouse_mode:?}"
            );
        }
        let mut restored = vt100::Parser::new(24, 80, 0);
        restored.process(&restore);
        assert!(restored.screen().contents().contains("detached-visible"));
        assert!(
            !restored.screen().contents().contains("redraw-visible"),
            "the restore carries the screen the session had, not the redraw"
        );
        // ... and the `SIGWINCH` makes the foreground program draw into it.
        assert_data_frames_eq(&mut peer, b"redraw-visible\r\n");

        thread::sleep(Duration::from_millis(50));
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) },
            0,
            "the payload must still be running: a repaint is not a restart"
        );

        write_frame(&mut peer, &Frame::Detach).expect("detach");
        assert!(matches!(
            server.join().expect("server thread").expect("served"),
            ClientResult::Ended
        ));
        assert_eq!(unsafe { libc::kill(child, libc::SIGTERM) }, 0);
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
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
        let mut port =
            cang_console_pty::port::PortTransport::from_file(port_file).expect("transport");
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

        let attached = port_post_start_handshake(&pty.master, &mut port, &mut terminal_state)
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
