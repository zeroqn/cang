//! `relay-pump`: own a FUSE mount and relay its frames to the guest's workspace
//! relay over a virtio-console port this process is the device for.
//!
//! ```text
//! relay-pump --socket /tmp/cang-1000/wr-<task>.sock \
//!            --mountpoint /home/dev/work \
//!            --state-file <task dir>/relay-pump.state \
//!            [--options fsname=cang-workspace] [--stats <task dir>/relay.stats.tsv]
//! ```
//!
//! Order matters and is enforced. `--socket` is a path this process **binds**:
//! it is the vhost-user socket libkrun's console frontend dials, so the socket
//! must exist before the VM attaches the device, and the guest's `open(2)` of the
//! console port must have happened **before** `mount(2)`. A mount taken earlier
//! would push the kernel's INIT request into a port the guest is not reading
//! yet, and the driver drops what arrives then.
//!
//! See the crate documentation for why this runs outside cang's
//! Landlock/seccomp. The host launcher passes `CANG_WORKSPACE_RELAY_RECOVER`
//! explicitly (`1` by default, `0` to opt out): with `1` the pump serves a
//! sequence of socket epochs, answers `-EIO` between them and remounts a fresh
//! FUSE connection on the next guest relay epoch; with `0` a dead mount keeps
//! the `-EIO` contract and is never unmounted early.

use anyhow::{Context, Result, bail};
use clap::Parser;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cang_relay_pump::fusermount;
use cang_relay_pump::mount;
use cang_relay_pump::pump::{self, Stats};
use cang_relay_pump::vhu_console;

#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// The switch for the pump's own progress lines.
///
/// They are diagnostics - the mount, the negotiated INIT shape, the connection's
/// death - and the pump's stderr *is* cang's launch output whenever cang starts
/// it, so a plain launch prints none of them: the same line in the middle of a
/// launch's output reads as a fault even when the mount is working. cang sets
/// this from its own `--log-level` (`debug` and `trace`), and exporting it in the
/// environment reaches the pump by inheritance, which is how one launch asks for
/// the relay's side alone without turning on everything cang logs.
const DEBUG_ENV: &str = "CANG_RELAY_PUMP_DEBUG";
const RECOVER_ENV: &str = "CANG_WORKSPACE_RELAY_RECOVER";

/// How long the guest gets to open the console port. The guest's relay opens it
/// during guest-init, a second or so after the VM starts; the deadline only has
/// to be longer than a slow boot.
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 120;
const RETRY_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Parser)]
#[command(
    name = "relay-pump",
    version,
    about = "Relay a FUSE mount's frames to the guest serving the workspace tree"
)]
struct Args {
    /// The vhost-user socket this pump binds for libkrun's console frontend.
    #[arg(long)]
    socket: PathBuf,
    /// The console port's name, which the guest finds in
    /// `/sys/class/virtio-ports/*/name`. cang always passes it, so the two halves
    /// agree by that argument; the default is the same word for a hand-run pump.
    #[arg(long, default_value = vhu_console::PORT_NAME)]
    port_name: String,
    /// The host directory to mount the guest's tree at.
    #[arg(long)]
    mountpoint: PathBuf,
    /// The `fusermount3 -o` options for this mount.
    #[arg(long, default_value = "fsname=cang-workspace")]
    options: String,
    /// How long to wait for the guest to accept the connection.
    #[arg(long, default_value_t = DEFAULT_CONNECT_TIMEOUT_SECS)]
    connect_timeout_secs: u64,
    /// Where to report progress (`starting`, `ready`, `error`, `unmounted`).
    #[arg(long)]
    state_file: Option<PathBuf>,
    /// Per-frame TSV, off unless requested.
    #[arg(long)]
    stats: Option<PathBuf>,
}

/// A recover-mode session is finished for good (stop signal or `/dev/fuse`
/// removed externally). A transport-only failure is recoverable and the outer
/// loop remounts on the next guest relay epoch instead.
fn session_finished_cleanly(outcome: &anyhow::Result<pump::RelayOutcome>, stop: bool) -> bool {
    stop || matches!(outcome, Ok(o) if o.stopped || o.fuse_closed)
}

const RECOVER_EPOCH_TIMEOUT: Duration = Duration::from_secs(120);
const RETIRE_SETTLE_TIMEOUT: Duration = Duration::from_secs(8);

fn next_epoch_transport(
    rx: &std::sync::mpsc::Receiver<vhu_console::RelayTransport>,
    timeout: Duration,
) -> Result<vhu_console::RelayTransport> {
    let started = Instant::now();
    loop {
        if pump::stop_requested() {
            bail!("stop requested while waiting for guest relay transport");
        }
        let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
            bail!(
                "no guest relay transport epoch became ready within {}s",
                timeout.as_secs()
            );
        };
        match rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
            Ok(transport) => return Ok(transport),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                bail!("console device epoch server stopped")
            }
        }
    }
}

/// Unmount any FUSE mount already on `mountpoint` (a retired session's mount or
/// an aborted mount left by a SIGKILLed pump). Verify from mountinfo and real
/// directory metadata, never `statfs` on an aborted FUSE connection.
fn retire_stale_mount(mountpoint: &Path, fusermount_program: &std::ffi::OsString) -> Result<()> {
    let start = Instant::now();
    while start.elapsed() < RETIRE_SETTLE_TIMEOUT {
        if !mount::is_mounted(mountpoint) && mountpoint.is_dir() {
            return Ok(());
        }
        if mount::is_mounted(mountpoint)
            && fusermount::unmount(fusermount_program, mountpoint).is_err()
        {
            let _ = fusermount::detach(fusermount_program, mountpoint);
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    bail!(
        "failed to retire previous FUSE mount at '{}' before remount",
        mountpoint.display()
    )
}

fn run_recover_mode(
    args: &Args,
    fusermount_program: &std::ffi::OsString,
    diagnostics: bool,
) -> Result<()> {
    let epoch_rx = match vhu_console::start_epoch_server(&args.socket, &args.port_name, diagnostics)
    {
        Ok(rx) => rx,
        Err(err) => {
            report(&args.state_file, &format!("error device {err:#}"));
            bail!("failed to start the workspace relay's console epoch server: {err:#}");
        }
    };
    let pump_progress = std::sync::Arc::new(pump::PumpProgress::default());
    let mut stats = match &args.stats {
        Some(path) => Stats::enabled(path)?,
        None => Stats::disabled(),
    };
    let mut accumulated_requests = 0u64;
    let mut first_timeout = Duration::from_secs(args.connect_timeout_secs);
    let mut stall_monitor: Option<pump::StallMonitor> = None;

    loop {
        let mut transport = match next_epoch_transport(&epoch_rx, first_timeout) {
            Ok(t) => t,
            Err(err) => {
                let _ = fusermount::unmount(fusermount_program, &args.mountpoint);
                let _ = fusermount::detach(fusermount_program, &args.mountpoint);
                if pump::stop_requested() {
                    report(&args.state_file, "unmounted");
                    return Ok(());
                }
                report(&args.state_file, &format!("error connect {err:#}"));
                return Err(err);
            }
        };
        first_timeout = RECOVER_EPOCH_TIMEOUT;
        if stall_monitor.is_none() {
            stall_monitor = Some(pump::spawn_stall_monitor(
                std::sync::Arc::clone(&pump_progress),
                transport.health(),
            ));
        }

        if let Err(err) = retire_stale_mount(&args.mountpoint, fusermount_program) {
            let _ = fusermount::detach(fusermount_program, &args.mountpoint);
            report(&args.state_file, &format!("error remount {err:#}"));
            return Err(err);
        }
        let mut mounted = None;
        let mut last_mount_err: Option<anyhow::Error> = None;
        for attempt in 0..3 {
            match mount::mount(fusermount_program, &args.mountpoint, &args.options) {
                Ok(m) => {
                    mounted = Some(m);
                    break;
                }
                Err(err) => {
                    eprintln!(
                        "relay-pump: mount attempt {} failed on '{}': {err:#}",
                        attempt + 1,
                        args.mountpoint.display()
                    );
                    last_mount_err = Some(err);
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
        let Some(mount) = mounted else {
            let err = last_mount_err.unwrap_or_else(|| anyhow::anyhow!("unknown mount error"));
            report(&args.state_file, &format!("error mount {err:#}"));
            return Err(err).context("failed to mount the workspace relay");
        };
        report(
            &args.state_file,
            &format!("ready {}", args.mountpoint.display()),
        );
        eprintln!(
            "relay-pump: workspace relay mounted on epoch at '{}' (fuse_fd={})",
            args.mountpoint.display(),
            mount.fd()
        );
        let fuse_fd = mount.into_fd();
        let log: std::sync::Arc<dyn Fn(&str) + Send + Sync> =
            std::sync::Arc::new(move |line: &str| {
                if diagnostics {
                    eprintln!("{line}");
                }
            });
        let outcome = pump::relay_session_with_progress(
            fuse_fd,
            &mut transport,
            &mut stats,
            log,
            &pump_progress,
        )
        .context("workspace relay session stopped");
        stats.flush();
        if let Ok(ref o) = outcome {
            accumulated_requests += o.requests;
        }

        if session_finished_cleanly(&outcome, pump::stop_requested()) {
            let result = finish_teardown(
                args,
                fusermount_program,
                diagnostics,
                &mut transport,
                outcome,
                fuse_fd,
                accumulated_requests,
            );
            drop(stall_monitor);
            return result;
        }
        let _ = unsafe { libc::close(fuse_fd) };
        eprintln!(
            "relay-pump: transport epoch ended; mount answers EIO until the next guest relay epoch remounts it"
        );
        drop(transport);
    }
}

fn finish_teardown(
    args: &Args,
    fusermount_program: &std::ffi::OsString,
    diagnostics: bool,
    transport: &mut vhu_console::RelayTransport,
    outcome: Result<pump::RelayOutcome>,
    fuse_fd: std::os::fd::RawFd,
    requests: u64,
) -> Result<()> {
    let _ = transport.flush();
    if matches!(&outcome, Ok(outcome) if outcome.fuse_closed && !outcome.stopped) {
        report(&args.state_file, "closed");
        eprintln!(
            "relay-pump: /dev/fuse closed after {requests} requests (the mount was removed elsewhere)"
        );
        if fuse_fd >= 0 {
            let _ = unsafe { libc::close(fuse_fd) };
        }
        return Ok(());
    }
    match fusermount::unmount(fusermount_program, &args.mountpoint) {
        Ok(()) => {
            report(&args.state_file, "unmounted");
            if diagnostics {
                eprintln!(
                    "relay-pump: unmounted '{}' after {requests} requests",
                    args.mountpoint.display()
                );
            }
        }
        Err(err) => {
            report(&args.state_file, &format!("error unmount {err:#}"));
            eprintln!(
                "relay-pump: could not unmount '{}' (a host process still holds it): {err:#}",
                args.mountpoint.display()
            );
            let _ = unsafe { libc::close(fuse_fd) };
            if outcome.is_ok() {
                std::process::exit(1);
            }
        }
    }
    if fuse_fd >= 0 {
        let _ = unsafe { libc::close(fuse_fd) };
    }
    outcome.map(|_| ())
}

fn main() -> Result<()> {
    let args = Args::parse();
    pump::install_stop_handler()?;
    let diagnostics = diagnostics_enabled(std::env::var(DEBUG_ENV).ok().as_deref());
    report(&args.state_file, "starting");

    let fusermount_program = fusermount::program();
    let recover = diagnostics_enabled(std::env::var(RECOVER_ENV).ok().as_deref());
    if recover {
        eprintln!("relay-pump: workspace relay recovery enabled ({RECOVER_ENV})");
        return run_recover_mode(&args, &fusermount_program, diagnostics);
    }
    let mut transport = match vhu_console::start(&args.socket, &args.port_name, diagnostics, false)
    {
        Ok(transport) => transport,
        Err(err) => {
            report(&args.state_file, &format!("error device {err:#}"));
            eprintln!(
                "relay-pump: failed to start the console device on '{}': {err:#}",
                args.socket.display()
            );
            bail!("failed to start the workspace relay's console device");
        }
    };
    let pump_progress = std::sync::Arc::new(pump::PumpProgress::default());
    // Lives until `main` returns. Runs on its own thread and touches only
    // atomics and a short queue lock, so it keeps reporting while pump's main
    // thread or the guest kernel is stuck.
    let _stall_monitor =
        pump::spawn_stall_monitor(std::sync::Arc::clone(&pump_progress), transport.health());
    let guest_open = transport.guest_open();
    if let Err(err) = wait_for_guest_open(
        &guest_open,
        Duration::from_secs(args.connect_timeout_secs),
        || transport.is_dead(),
    ) {
        report(&args.state_file, &format!("error connect {err:#}"));
        eprintln!(
            "relay-pump: the guest did not open the workspace relay port on '{}' within {}s: {err:#}",
            args.socket.display(),
            args.connect_timeout_secs
        );
        bail!("the guest never opened the workspace relay's console port");
    }
    if diagnostics {
        eprintln!(
            "relay-pump: the guest opened the console port (device socket '{}')",
            args.socket.display()
        );
    }

    let mut stats = match &args.stats {
        Some(path) => Stats::enabled(path)?,
        None => Stats::disabled(),
    };
    let mut accumulated_requests = 0u64;
    let (outcome, fuse_fd) = {
        transport.reset_for_new_session();
        let mount = match mount::mount(&fusermount_program, &args.mountpoint, &args.options) {
            Ok(mount) => mount,
            Err(err) => {
                report(&args.state_file, &format!("error mount {err:#}"));
                eprintln!(
                    "relay-pump: failed to mount '{}' through {:?}: {err:#}",
                    args.mountpoint.display(),
                    fusermount_program
                );
                bail!("failed to mount the workspace relay");
            }
        };
        report(
            &args.state_file,
            &format!("ready {}", args.mountpoint.display()),
        );
        if diagnostics {
            eprintln!(
                "relay-pump: mounted '{}' (fuse_fd={}) through {:?}; relaying to '{}'",
                args.mountpoint.display(),
                mount.fd(),
                fusermount_program,
                args.socket.display()
            );
        }
        let fuse_fd = mount.into_fd();
        let outcome = {
            // The relay's own lines (INIT, notifications, the death of the
            // transport, protocol faults) are per-frame diagnostics: they reach
            // the terminal only when they were asked for.
            let log: std::sync::Arc<dyn Fn(&str) + Send + Sync> =
                std::sync::Arc::new(move |line: &str| {
                    if diagnostics {
                        eprintln!("{line}");
                    }
                });
            // `CANG_RELAY_PUMP_SERIAL=1` drops the transport from the poll set
            // while the transport is healthy; in recovery mode the transport is
            // still polled while in EIO so a guest reopen wakes the session.
            let relayed = if std::env::var_os("CANG_RELAY_PUMP_SERIAL").is_some_and(|v| v != "0") {
                pump::relay_serial_control(fuse_fd, &mut transport, &mut stats, log)
            } else {
                pump::relay_with_progress(fuse_fd, &mut transport, &mut stats, log, &pump_progress)
            };
            // Kept, not `?`ed: the unmount below belongs to every way out of the
            // relay, and an early return here used to skip it.
            relayed.context("workspace relay stopped")
        };
        stats.flush();
        accumulated_requests += outcome
            .as_ref()
            .map(|outcome| outcome.requests)
            .unwrap_or(0);

        (outcome, fuse_fd)
    };
    let requests = accumulated_requests;
    let _ = transport.flush();
    drop(transport);
    // `/dev/fuse` going away means the mount is already gone (it was removed
    // elsewhere): there is nothing to unmount, and saying so is the whole report.
    if matches!(&outcome, Ok(outcome) if outcome.fuse_closed && !outcome.stopped) {
        report(&args.state_file, "closed");
        eprintln!(
            "relay-pump: /dev/fuse closed after {requests} requests (the mount was removed elsewhere)"
        );
        if fuse_fd >= 0 {
            let _ = unsafe { libc::close(fuse_fd) };
        }
        return Ok(());
    }
    // The unmount is not conditional on how the relay ended. A pump that returns
    // - with an error, or on cang's `SIGTERM` - while its mount is still in the
    // namespace leaves a mount whose FUSE connection is closed, and every host
    // access to that directory then fails `Transport endpoint is not connected`
    // for the rest of the launch: the host believes it is looking at a deleted
    // workspace. The mount belongs to this process, so leaving is taking it away.
    match fusermount::unmount(&fusermount_program, &args.mountpoint) {
        Ok(()) => {
            report(&args.state_file, "unmounted");
            if diagnostics {
                eprintln!(
                    "relay-pump: unmounted '{}' after {requests} requests",
                    args.mountpoint.display()
                );
            }
        }
        Err(err) => {
            report(&args.state_file, &format!("error unmount {err:#}"));
            eprintln!(
                "relay-pump: could not unmount '{}' (a host process still holds it): {err:#}",
                args.mountpoint.display()
            );
            let _ = unsafe { libc::close(fuse_fd) };
            // A mount nobody could remove is the exit cang's own teardown
            // repeats as a lazy detach; on the relay's own error the reason it
            // stopped is still the thing to report.
            if outcome.is_ok() {
                std::process::exit(1);
            }
        }
    }
    if fuse_fd >= 0 {
        let _ = unsafe { libc::close(fuse_fd) };
    }
    outcome.map(|_| ())
}

/// Whether the pump's progress lines were asked for: `CANG_RELAY_PUMP_DEBUG`
/// holds a truthy value (`1`, `true`, `yes` or `on`).
fn diagnostics_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn report(path: &Option<PathBuf>, line: &str) {
    let Some(path) = path else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, format!("{line}\n"));
}

/// Wait until the guest opens the console port.
///
/// The port's node belongs to the guest, so this is the only signal that the
/// guest's relay is up and reading: the driver drops host->guest data that
/// arrives before its `PORT_OPEN`, and a mount taken earlier would hand the
/// kernel's INIT request to that hole.
fn wait_for_guest_open(
    open: &AtomicBool,
    deadline: Duration,
    dead: impl Fn() -> bool,
) -> Result<()> {
    let started = Instant::now();
    loop {
        if open.load(Ordering::SeqCst) {
            return Ok(());
        }
        if dead() {
            bail!("the console device went away before the guest opened the port");
        }
        if started.elapsed() >= deadline {
            bail!(
                "gave up after {:.1}s; the guest never opened the port",
                started.elapsed().as_secs_f64()
            );
        }
        std::thread::sleep(RETRY_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pump must not mount before the guest is reading: the flag is the
    /// gate, and a flag that never sets is a bounded failure, not a hang.
    #[test]
    fn an_unopened_port_times_out_and_an_opened_one_passes() {
        let open = AtomicBool::new(false);
        let err = wait_for_guest_open(&open, Duration::from_millis(150), || false)
            .expect_err("an unopened port must not pass");
        assert!(format!("{err:#}").contains("gave up"), "{err:#}");

        let open = AtomicBool::new(true);
        wait_for_guest_open(&open, Duration::from_millis(150), || false)
            .expect("an opened port must pass at once");
    }

    /// A device that dies while the pump waits is reported as such, not as a
    /// timeout: the launch is failing for another reason.
    #[test]
    fn a_dead_device_fails_fast() {
        let open = AtomicBool::new(false);
        let err = wait_for_guest_open(&open, Duration::from_secs(30), || true)
            .expect_err("a dead device must not pass");
        assert!(format!("{err:#}").contains("went away"), "{err:#}");
    }

    /// The pump's argument surface has to keep accepting exactly what cang
    /// passes it: the two halves are separate crates (this one is a helper
    /// binary), so a flag added on cang's side and not here fails at launch time as
    /// `unexpected argument` - which is how this test came to exist. `pump_command` in `crates/cang/src/runtime/session/workspace_relay.rs`
    /// is the other half of the pair; its own test pins the same list.
    #[test]
    fn the_command_line_cang_builds_parses() {
        let args = Args::try_parse_from([
            "relay-pump",
            "--socket",
            "/tmp/cang-1000/wr-task.sock",
            "--port-name",
            "cang-workspace-relay",
            "--mountpoint",
            "/home/dev/work",
            "--options",
            "fsname=cang-workspace",
            "--state-file",
            "/tmp/tasks/task/relay-pump.state",
            "--stats",
            "/tmp/tasks/task/relay.stats.tsv",
        ])
        .expect("the argv cang builds must parse");
        assert_eq!(args.port_name, "cang-workspace-relay");
        assert_eq!(args.socket.to_string_lossy(), "/tmp/cang-1000/wr-task.sock");
    }

    /// The port name is one definition in this crate, so the default must be it:
    /// a hand-run pump and a cang-run pump then announce the same port.
    #[test]
    fn the_port_name_default_is_the_device_constant() {
        let args = Args::try_parse_from([
            "relay-pump",
            "--socket",
            "/tmp/s.sock",
            "--mountpoint",
            "/tmp/m",
        ])
        .expect("minimal argv parses");
        assert_eq!(args.port_name, vhu_console::PORT_NAME);
    }

    /// The progress lines are opt-in, so a launch that sets nothing prints
    /// nothing: this is the gate the two mount lines and the relay's own lines
    /// go through.
    #[test]
    fn the_diagnostic_switch_is_opt_in() {
        assert!(!diagnostics_enabled(None));
        assert!(!diagnostics_enabled(Some("")));
        assert!(!diagnostics_enabled(Some("0")));
        assert!(!diagnostics_enabled(Some("false")));
        assert!(diagnostics_enabled(Some("1")));
        assert!(diagnostics_enabled(Some(" ON ")));
    }
    #[test]
    fn transport_loss_remounts_but_stop_or_fuse_close_exits_cleanly() {
        let dead_session = pump::RelayOutcome {
            requests: 3,
            dead: true,
            stopped: false,
            fuse_closed: false,
        };
        assert!(!session_finished_cleanly(&Ok(dead_session), false));
        assert!(session_finished_cleanly(&Ok(dead_session), true));
        assert!(!session_finished_cleanly(
            &Err(anyhow::anyhow!("transport broken")),
            false
        ));
        let fuse_closed = pump::RelayOutcome {
            fuse_closed: true,
            ..dead_session
        };
        assert!(session_finished_cleanly(&Ok(fuse_closed), false));
        let stopped = pump::RelayOutcome {
            stopped: true,
            ..dead_session
        };
        assert!(session_finished_cleanly(&Ok(stopped), false));
    }
}
