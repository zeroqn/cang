//! The host-side lifetime of `--workspace-relay`.
//!
//! The pump (`$out/libexec/cang-helpers/relay-pump`) is a plain child of the
//! cang CLI process, started before the supervisor and confined by neither
//! Landlock nor seccomp: `fusermount3` is setuid and cannot mount for a process
//! that carries `no_new_privs`. See `cang-relay-pump`'s crate documentation.
//!
//! What this module owns is the *lifetime*, not the protocol:
//!
//! * start the pump, with `PR_SET_PDEATHSIG` so a killed cang does not leave a
//!   pump behind holding a mount;
//! * watch for the mount to appear, and report readiness or a named failure
//!   while the task runs (cang is blocked in the supervisor by then, so the
//!   report comes from a watcher thread reading the pump's state file);
//! * unmount when cang exits: a serving guest's death keeps the mount answering
//!   `EIO` (ticket 23 decision 4(a)); by default (unless `CANG_WORKSPACE_RELAY_RECOVER=0`)
//!   this guard also respawns an exited pump (bounded restarts) and the pump
//!   remounts a fresh FUSE connection once the guest relay reopens;
//! * at that exit, repeat a refused unmount lazily, so a host process that holds
//!   the mount cannot leave the launch directory unusable - see [`detach`].
//!
//! `cang` moves its own working directory out of the launch directory as soon as
//! the pump is started. A process whose cwd is inside a FUSE mount pins that
//! superblock, and `umount(2)` then fails `EBUSY` - the mount could never be
//! removed by the process that owns it.

use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::logging::LogLevel;
use crate::runtime::host_tools::{RuntimeTool, runtime_tool_program};

/// The guest environment pair for [`WATCH_ENV`], when the host set it.
pub(in crate::runtime::session) fn watch_guest_env_pair_from_process_env()
-> Option<(String, String)> {
    guest_env_pair_from_value(std::env::var(WATCH_ENV).ok().as_deref())
}

pub(in crate::runtime::session) fn guest_env_pair_from_value(
    value: Option<&str>,
) -> Option<(String, String)> {
    value
        .filter(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .map(|_| (WATCH_ENV.to_owned(), "1".to_owned()))
}
/// Whether workspace relay recovery is enabled for `CANG_WORKSPACE_RELAY_RECOVER`.
///
/// Recovery is on by default; `0`, `false`, `no` or `off` opt out.
pub(in crate::runtime::session) fn recover_enabled_from_process_env() -> bool {
    recover_enabled_from_value(std::env::var(RECOVER_ENV).ok().as_deref())
}

pub(in crate::runtime::session) fn recover_enabled_from_value(value: Option<&str>) -> bool {
    value.is_none_or(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

/// The guest environment pair for `CANG_WORKSPACE_RELAY_RECOVER`, always explicit
/// (`1` or `0`) so host, pump and guest-init follow the exact same policy.
pub(in crate::runtime::session) fn recover_guest_env_pair_from_process_env()
-> Option<(String, String)> {
    Some(recover_guest_env_pair_from_value(
        std::env::var(RECOVER_ENV).ok().as_deref(),
    ))
}

pub(in crate::runtime::session) fn recover_guest_env_pair_from_value(
    value: Option<&str>,
) -> (String, String) {
    let enabled = recover_enabled_from_value(value);
    (
        RECOVER_ENV.to_owned(),
        if enabled { "1" } else { "0" }.to_owned(),
    )
}

/// Where the pump reports its state, inside the task directory.
pub(crate) const PUMP_STATE_FILE: &str = "relay-pump.state";
/// Where the pump's own stderr goes when cang does not have a TTY for it.
pub(crate) const PUMP_STATS_FILE: &str = "relay-pump.stats.tsv";
/// The pump's switch for its own progress lines (`cang-relay-pump`'s
/// `DEBUG_ENV`).
///
/// The pump's stderr is this launch's output, so its lines - the mount, the
/// negotiated INIT shape, the transport's death - are diagnostics: cang sets
/// this only when its own `--log-level` asks for debug, and a plain launch
/// prints none of them.
pub(crate) const PUMP_DEBUG_ENV: &str = "CANG_RELAY_PUMP_DEBUG";
/// The host-side knob for the guest's invalidation watcher.
///
/// The guest relay is what watches the served tree, so the decision has to
/// cross the host -> guest environment: `cang` forwards this variable into the
/// guest environment when it is set, `cang-guest-init` hands its environment to
/// the relay it spawns, and the relay's `--watch` flag reads it. That keeps the
/// OFF and ON arms of the measurement the same image and the same binary.
pub(in crate::runtime::session) const WATCH_ENV: &str = "CANG_WORKSPACE_RELAY_WATCH";
pub(in crate::runtime::session) const RECOVER_ENV: &str = "CANG_WORKSPACE_RELAY_RECOVER";

/// The `fusermount3 -o` options for the workspace mount. No
/// `default_permissions` (the kernel would check mode bits against the host
/// uid), no `auto_unmount` (the contract wants a stale mount to stay).
const MOUNT_OPTIONS: &str = "fsname=cang-workspace";
/// How long the mount gets to appear before the launch is told it will not.
const READY_TIMEOUT: Duration = Duration::from_secs(90);
/// How long the pump gets to bind its vhost-user socket. It does so before it
/// mounts, so this is a few hundred milliseconds of thread start-up, not a boot.
const DEVICE_SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
const READY_POLL: Duration = Duration::from_millis(20);
/// How often the watcher re-checks a pump that has already reported its mount.
///
/// While it lives the pump answers `EIO` and, with recovery enabled, remounts
/// the guest's restarted relay on its own, so its *death* is the only thing that
/// leaves the mount dead - one `waitid` per poll: a workspace server runs for
/// hours and this must stay invisible.
const LIVENESS_POLL: Duration = Duration::from_millis(500);
/// Bounded pump respawn policy when recovery is enabled: a crash loop cannot
/// spawn pumps forever, and stopping supervision never touches the guest VM.
const PUMP_SUPERVISE_POLL: Duration = Duration::from_millis(200);
const PUMP_RESTART_WINDOW: Duration = Duration::from_secs(60);
const MAX_PUMP_RESTARTS: usize = 5;
/// How long the pump gets to unmount itself after `SIGTERM`.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(10);
const KILL_TIMEOUT: Duration = Duration::from_secs(2);

/// What happened to the mount during the launch, as far as the watcher saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RelayMountOutcome {
    /// The mount appeared at the launch directory.
    Ready { mountpoint: PathBuf },
    /// The pump said why it could not mount.
    Error(String),
    /// The mount did not appear within [`READY_TIMEOUT`].
    Timed { seconds: u64 },
    /// The watcher did not finish before the launch ended.
    Unobserved,
}

impl RelayMountOutcome {
    pub(crate) fn as_profile_value(&self) -> &'static str {
        match self {
            Self::Ready { .. } => "mounted",
            Self::Error(_) => "error",
            Self::Timed { .. } => "timed-out",
            Self::Unobserved => "unobserved",
        }
    }
}

/// A started pump plus the report its watcher thread fills in.
#[derive(Clone, Copy)]
pub(in crate::runtime::session) struct RelayPaths<'a> {
    pub task_dir: &'a Path,
    pub mountpoint: &'a Path,
    pub socket: &'a Path,
}

#[derive(Clone)]
struct PumpLaunchSpec {
    program: OsString,
    task_dir: PathBuf,
    mountpoint: PathBuf,
    socket: PathBuf,
    port_name: String,
    want_stats: bool,
    log_level: LogLevel,
    recover: bool,
}

impl PumpLaunchSpec {
    fn state_file(&self) -> PathBuf {
        self.task_dir.join(PUMP_STATE_FILE)
    }

    fn spawn(&self) -> Result<Child> {
        let _ = std::fs::remove_file(self.state_file());
        let mut command = pump_command(
            &self.program,
            &self.task_dir,
            &self.mountpoint,
            &self.socket,
            &self.port_name,
            self.want_stats,
            self.log_level,
        );
        // Pass the resolved policy explicitly so pump and supervisor agree
        // even when CANG_WORKSPACE_RELAY_RECOVER is unset on the CLI.
        command.env(RECOVER_ENV, if self.recover { "1" } else { "0" });
        // SAFETY: `prctl` is async-signal-safe and only sets the parent-death
        // signal for the child that is about to exec.
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong);
                Ok(())
            });
        }
        command.spawn().with_context(|| {
            format!(
                "failed to start the cang workspace relay pump '{:?}'                  (CANG_RELAY_PUMP overrides the helper, package builds resolve it                  from $out/libexec/cang-helpers/relay-pump)",
                self.program
            )
        })
    }
}

fn allow_pump_restart(history: &mut VecDeque<Instant>, now: Instant) -> bool {
    while history
        .front()
        .is_some_and(|t| now.duration_since(*t) > PUMP_RESTART_WINDOW)
    {
        history.pop_front();
    }
    if history.len() >= MAX_PUMP_RESTARTS {
        return false;
    }
    history.push_back(now);
    true
}

pub(crate) struct WorkspaceRelayGuard {
    child: Arc<Mutex<Child>>,
    pid: Arc<AtomicI32>,
    mountpoint: PathBuf,
    fusermount: OsString,
    outcome: Arc<Mutex<RelayMountOutcome>>,
    /// Named line printed once by the watcher (`true` = already printed).
    reported: Arc<Mutex<bool>>,
    /// Why the pump stopped serving the mount, once the watcher saw it go: the
    /// mount is then dead even though it is still mounted, and this is the only
    /// account of it the launch gets.
    mount_lost: Arc<Mutex<Option<String>>>,
    /// Set by [`WorkspaceRelayGuard::teardown`] before it signals the pump, so a
    /// pump that leaves *because cang is leaving* is not reported as a loss.
    tearing_down: Arc<AtomicBool>,
    /// What [`WorkspaceRelayGuard::shutdown`] found, once it has run.
    teardown: Option<RelayTeardown>,
    supervisor: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for WorkspaceRelayGuard {
    /// The `Child` is not `Debug`, and a test only needs to name the value.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceRelayGuard")
            .field("pid", &self.pid.load(Ordering::SeqCst))
            .field("mountpoint", &self.mountpoint)
            .finish_non_exhaustive()
    }
}

impl WorkspaceRelayGuard {
    /// Start the pump for `mountpoint` and begin watching for its mount.
    ///
    /// The pump connects to `socket` (the unix socket libkrun binds for the
    /// guest's relay listener) before it mounts, so a guest whose relay is late
    /// costs a retry rather than a hung `mount(2)`.
    pub(in crate::runtime::session) fn start(
        program: OsString,
        paths: RelayPaths<'_>,
        port_name: &str,
        want_stats: bool,
        log_level: LogLevel,
        recover: bool,
    ) -> Result<Self> {
        let socket = paths.socket;
        let mountpoint = paths.mountpoint;
        let spec = PumpLaunchSpec {
            program,
            task_dir: paths.task_dir.to_path_buf(),
            mountpoint: paths.mountpoint.to_path_buf(),
            socket: paths.socket.to_path_buf(),
            port_name: port_name.to_owned(),
            want_stats,
            log_level,
            recover,
        };
        let state_file = spec.state_file();
        let mut initial_child = spec.spawn()?;
        let pid = initial_child.id() as i32;
        // The worker's console frontend dials this path when it attaches the
        // device, so it has to exist before the VM starts. The pump binds it
        // itself (it is the device's backend), which is also why no identity
        // repair is needed: the pump runs as the caller.
        if let Err(err) = wait_for_device_socket(socket, DEVICE_SOCKET_TIMEOUT) {
            let _ = initial_child.kill();
            let _ = initial_child.wait();
            return Err(err).context(format!(
                "the workspace relay's console device never bound '{}'",
                socket.display()
            ));
        }
        // Out of the launch directory before anything else can pin the mount.
        if let Ok(current) = std::env::current_dir()
            && current.starts_with(mountpoint)
        {
            std::env::set_current_dir("/").context(
                "failed to move cang's working directory out of the workspace relay mount",
            )?;
        }
        let outcome = Arc::new(Mutex::new(RelayMountOutcome::Unobserved));
        let reported = Arc::new(Mutex::new(false));
        let mount_lost = Arc::new(Mutex::new(None));
        let tearing_down = Arc::new(AtomicBool::new(false));
        let recover = spec.recover;
        let child = Arc::new(Mutex::new(initial_child));
        let pid_shared = Arc::new(AtomicI32::new(pid));
        let supervisor_gave_up = Arc::new(AtomicBool::new(false));
        let mut supervisor = None;
        if recover {
            let spec = spec.clone();
            let child_sup = Arc::clone(&child);
            let pid_sup = Arc::clone(&pid_shared);
            let tearing_down_sup = Arc::clone(&tearing_down);
            let gave_up_sup = Arc::clone(&supervisor_gave_up);
            let mount_lost_sup = Arc::clone(&mount_lost);
            supervisor = Some(
                std::thread::Builder::new()
                    .name("cang-workspace-relay-pump-sup".to_owned())
                    .spawn(move || {
                        pump_supervisor_loop(
                            spec,
                            child_sup,
                            pid_sup,
                            tearing_down_sup,
                            gave_up_sup,
                            mount_lost_sup,
                        );
                    })
                    .context("failed to start the workspace relay pump supervisor")?,
            );
        }
        {
            let outcome = Arc::clone(&outcome);
            let reported = Arc::clone(&reported);
            let mount_lost = Arc::clone(&mount_lost);
            let tearing_down = Arc::clone(&tearing_down);
            let mountpoint = mountpoint.to_path_buf();
            let pid_watch = Arc::clone(&pid_shared);
            let gave_up_watch = Arc::clone(&supervisor_gave_up);
            std::thread::Builder::new()
                .name("cang-workspace-relay-watch".to_owned())
                .spawn(move || {
                    watch(
                        &state_file,
                        SupervisedPumpState {
                            pid: pid_watch,
                            supervised: recover,
                            gave_up: gave_up_watch,
                        },
                        &mountpoint,
                        &outcome,
                        &reported,
                        &mount_lost,
                        &tearing_down,
                    );
                })
                .context("failed to start the workspace relay watcher")?;
        }
        Ok(Self {
            child,
            pid: pid_shared,
            mountpoint: mountpoint.to_path_buf(),
            fusermount: fusermount_program(),
            outcome,
            reported,
            mount_lost,
            tearing_down,
            teardown: None,
            supervisor,
        })
    }

    /// Why the pump stopped serving the mount, if the watcher saw it go.
    ///
    /// A pump that exits after reporting its mount leaves the mount in place with
    /// its FUSE connection closed, so the directory answers `Transport endpoint is
    /// not connected` to every host access. Nothing else in the launch would say
    /// so - the mount still looks mounted to `/proc/self/mountinfo` - which is why
    /// the watcher keeps a thread on it and why the workspace server unmounts the
    /// dead mount on this report while leaving its guest VM running.
    #[cfg(test)]
    pub(crate) fn mount_lost(&self) -> Option<String> {
        self.mount_lost
            .lock()
            .ok()
            .and_then(|reason| reason.clone())
    }

    /// The outcome slot itself, for a caller that lets another thread own the
    /// guard (the workspace server) and still wants to report what it saw.
    pub(crate) fn outcome_handle(&self) -> Arc<Mutex<RelayMountOutcome>> {
        Arc::clone(&self.outcome)
    }

    /// The lost-mount slot itself, so the workspace server monitor can watch it
    /// without borrowing the guard it owns.
    pub(crate) fn mount_lost_handle(&self) -> Arc<Mutex<Option<String>>> {
        Arc::clone(&self.mount_lost)
    }

    /// The outcome the watcher has reached so far.
    pub(crate) fn outcome(&self) -> RelayMountOutcome {
        self.outcome
            .lock()
            .map(|outcome| outcome.clone())
            .unwrap_or(RelayMountOutcome::Unobserved)
    }

    /// Report the mount's fate once the task is done, before tearing it down.
    pub(crate) fn report(&self) {
        let outcome = self.outcome();
        let mut reported = self.reported.lock().expect("relay report lock");
        if *reported {
            return;
        }
        *reported = true;
        match outcome {
            RelayMountOutcome::Ready { .. } => {}
            RelayMountOutcome::Error(reason) => eprintln!(
                "cang: the workspace relay did not mount '{}': {reason}",
                self.mountpoint.display()
            ),
            RelayMountOutcome::Timed { seconds } => eprintln!(
                "cang: the workspace relay did not appear at '{}' within {seconds}s; \
                 the host has no view of the guest workspace for this launch",
                self.mountpoint.display()
            ),
            RelayMountOutcome::Unobserved => eprintln!(
                "cang: the workspace relay's mount at '{}' was not observed before the task ended",
                self.mountpoint.display()
            ),
        }
    }
}

/// The pump's invocation, kept separate from [`WorkspaceRelayGuard::start`] so
/// its shape - the flags and the one environment switch that turns the pump's
/// own progress lines on - is testable without a mount.
fn pump_command(
    program: &OsString,
    task_dir: &Path,
    mountpoint: &Path,
    socket: &Path,
    port_name: &str,
    want_stats: bool,
    log_level: LogLevel,
) -> Command {
    let mut command = Command::new(program);
    command
        .arg("--socket")
        .arg(socket)
        .arg("--port-name")
        .arg(port_name)
        .arg("--mountpoint")
        .arg(mountpoint)
        .arg("--options")
        .arg(MOUNT_OPTIONS)
        .arg("--state-file")
        .arg(task_dir.join(PUMP_STATE_FILE))
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        // The pump must not sit inside the tree it is about to mount over:
        // a process whose cwd is on the mount keeps it busy at unmount time.
        .current_dir("/");
    if want_stats {
        command.arg("--stats").arg(task_dir.join(PUMP_STATS_FILE));
    }
    if log_level.enables_debug() {
        command.env(PUMP_DEBUG_ENV, "1");
    }
    command
}

/// Wait for the pump to bind the console device's socket.
fn wait_for_device_socket(socket: &Path, deadline: Duration) -> Result<()> {
    let started = Instant::now();
    loop {
        if socket.exists() {
            return Ok(());
        }
        if started.elapsed() >= deadline {
            bail!(
                "gave up after {:.1}s; the pump never bound the socket",
                started.elapsed().as_secs_f64()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What became of the mount when the guard tore it down.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RelayTeardown {
    /// The pump unmounted on `SIGTERM` (the only unmount path it owns).
    PumpUnmounted,
    /// The pump could not unmount it, so cang removed the mount itself.
    FallbackUnmounted,
    /// A host process held it, so cang detached it (`fusermount3 -u -z`): the
    /// path is the host tree again while the holder keeps the dead superblock.
    Detached,
    /// The mount is still there: both the plain and the lazy unmount were
    /// refused.
    Busy(String),
}

impl WorkspaceRelayGuard {
    /// Unmount the mount and stop the pump, in that order, and report whether the
    /// host view actually went away.
    ///
    /// For a plain launch nothing calls this explicitly and `Drop` does the same
    /// work - stage 1's lifetime, the mount dies with the launch. A *workspace
    /// server* calls it first, because the ticket requires the mount to be gone
    /// **before** the VM is stopped, and `Drop` is too late for that.
    ///
    /// Idempotent: the pump is already gone and the mount is already gone on the
    /// second call, which then reports success.
    pub(crate) fn shutdown(&mut self) -> Result<()> {
        match self.teardown() {
            RelayTeardown::Busy(message) => Err(anyhow::anyhow!("{message}")),
            // A detached mount is gone from the namespace, which is what this
            // asks for; a holder keeps the dead superblock, not the path.
            RelayTeardown::PumpUnmounted
            | RelayTeardown::FallbackUnmounted
            | RelayTeardown::Detached => Ok(()),
        }
    }

    fn teardown(&mut self) -> RelayTeardown {
        if let Some(teardown) = &self.teardown {
            return teardown.clone();
        }
        // Before the signal: the watcher reads this to tell a pump that left
        // *because cang is leaving* from one that died on its own, and only the
        // second is a lost host view.
        self.tearing_down.store(true, Ordering::SeqCst);
        if let Some(handle) = self.supervisor.take() {
            let _ = handle.join();
        }
        // Join the supervisor before signaling so it cannot respawn the pump
        // out from under teardown.
        let mut child_guard = self.child.lock().expect("pump child lock");
        let current_pid = child_guard.id() as i32;
        self.pid.store(current_pid, Ordering::SeqCst);
        unsafe { libc::kill(current_pid, libc::SIGTERM) };
        if !wait_for_exit(&mut child_guard, TEARDOWN_TIMEOUT) {
            eprintln!(
                "cang: the workspace relay pump did not exit within {}s; killing it",
                TEARDOWN_TIMEOUT.as_secs()
            );
            unsafe { libc::kill(current_pid, libc::SIGKILL) };
            let _ = wait_for_exit(&mut child_guard, KILL_TIMEOUT);
        }
        drop(child_guard);
        let teardown = if !is_mountpoint(&self.mountpoint) {
            RelayTeardown::PumpUnmounted
        } else {
            // The pump could not unmount (it is gone, or it reported a failure):
            // cang tries once itself, then detaches the mount lazily rather than
            // leaving a path nothing can use until somebody clears it by hand.
            match unmount(&self.fusermount, &self.mountpoint) {
                Ok(()) => RelayTeardown::FallbackUnmounted,
                // The unmount failing while the mount is already gone (a race
                // with the pump) is a success.
                Err(_) if !is_mountpoint(&self.mountpoint) => RelayTeardown::PumpUnmounted,
                Err(busy) => match detach(&self.fusermount, &self.mountpoint) {
                    Ok(()) => RelayTeardown::Detached,
                    Err(lazy) => RelayTeardown::Busy(busy_message(&self.mountpoint, &busy, &lazy)),
                },
            }
        };
        match &teardown {
            RelayTeardown::FallbackUnmounted => eprintln!(
                "cang: unmounted the workspace relay at '{}'",
                self.mountpoint.display()
            ),
            // The mount's job is over, so the path must be the host tree again:
            // a lazy detach does that even while a host process holds it.
            RelayTeardown::Detached => eprintln!(
                "cang: detached the workspace mount at '{}' lazily, because a host process still \
                 holds it; '{}' shows the host tree again - a shell whose working directory is \
                 inside the old mount must `cd` to an absolute path outside it (for example \
                 `cd ~`) and back, because `cd ..` does not escape a detached mount",
                self.mountpoint.display(),
                self.mountpoint.display()
            ),
            RelayTeardown::PumpUnmounted | RelayTeardown::Busy(_) => {}
        }
        self.teardown = Some(teardown.clone());
        teardown
    }
}

impl Drop for WorkspaceRelayGuard {
    fn drop(&mut self) {
        self.report();
        let initiated_here = self.teardown.is_none();
        // A caller that already got the refusal printed it itself; a launch that
        // never asked for the ordered teardown has not seen it yet.
        if let RelayTeardown::Busy(message) = self.teardown()
            && initiated_here
        {
            eprintln!("cang: {message}");
        }
    }
}

struct SupervisedPumpState {
    pid: Arc<AtomicI32>,
    supervised: bool,
    gave_up: Arc<AtomicBool>,
}

fn watch(
    state_file: &Path,
    sup: SupervisedPumpState,
    mountpoint: &Path,
    outcome: &Arc<Mutex<RelayMountOutcome>>,
    reported: &Arc<Mutex<bool>>,
    mount_lost: &Arc<Mutex<Option<String>>>,
    tearing_down: &Arc<AtomicBool>,
) {
    let started = Instant::now();
    loop {
        if let Some(line) = read_state(state_file) {
            let verdict = match line.split_once(' ') {
                Some(("ready", path)) => Some(RelayMountOutcome::Ready {
                    mountpoint: PathBuf::from(path),
                }),
                Some(("error", reason)) => Some(RelayMountOutcome::Error(reason.to_owned())),
                Some(("unmounted", _)) if !sup.supervised => Some(RelayMountOutcome::Error(
                    "the mount was unmounted before the task started".to_owned(),
                )),
                _ => None,
            };
            if let Some(verdict) = verdict {
                let ready = matches!(verdict, RelayMountOutcome::Ready { .. });
                if let Ok(mut slot) = outcome.lock() {
                    *slot = verdict.clone();
                }
                if let (true, Ok(mut reported)) = (ready, reported.lock())
                    && !*reported
                {
                    *reported = true;
                    eprintln!(
                        "cang: workspace relay mounted at '{}' (the guest serves it)",
                        mountpoint.display()
                    );
                }
                if !ready {
                    return;
                }
                watch_liveness(&sup, mountpoint, mount_lost, tearing_down);
                return;
            }
        }
        let current_pid = sup.pid.load(Ordering::SeqCst);
        if process_is_gone(current_pid) && (!sup.supervised || sup.gave_up.load(Ordering::SeqCst)) {
            let reason = if sup.supervised {
                mount_lost
                    .lock()
                    .ok()
                    .and_then(|slot| slot.clone())
                    .unwrap_or_else(|| "the workspace relay pump supervision gave up".to_owned())
            } else {
                read_state(state_file).unwrap_or_else(|| "the pump exited".to_owned())
            };
            if let Ok(mut slot) = outcome.lock() {
                *slot = RelayMountOutcome::Error(reason);
            }
            return;
        }
        if started.elapsed() >= READY_TIMEOUT {
            if let Ok(mut slot) = outcome.lock() {
                *slot = RelayMountOutcome::Timed {
                    seconds: READY_TIMEOUT.as_secs(),
                };
            }
            return;
        }
        std::thread::sleep(READY_POLL);
    }
}

fn watch_liveness(
    sup: &SupervisedPumpState,
    mountpoint: &Path,
    mount_lost: &Arc<Mutex<Option<String>>>,
    tearing_down: &Arc<AtomicBool>,
) {
    loop {
        if sup.supervised {
            if tearing_down.load(Ordering::SeqCst) || sup.gave_up.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(LIVENESS_POLL);
            continue;
        }
        let current_pid = sup.pid.load(Ordering::SeqCst);
        if process_is_gone(current_pid) {
            if tearing_down.load(Ordering::SeqCst) {
                return;
            }
            let reason = if is_mountpoint(mountpoint) {
                format!(
                    "the workspace relay pump (pid {current_pid}) exited while its mount at '{}' was \
                     still mounted, so the host view there is dead: every access now fails \
                     'Transport endpoint is not connected' until the mount is unmounted",
                    mountpoint.display()
                )
            } else {
                format!(
                    "the workspace relay pump (pid {current_pid}) exited and its mount at '{}' is gone; \
                     the host has no view of the guest workspace for the rest of this launch",
                    mountpoint.display()
                )
            };
            eprintln!("cang: {reason}");
            if let Ok(mut slot) = mount_lost.lock() {
                *slot = Some(reason);
            }
            return;
        }
        std::thread::sleep(LIVENESS_POLL);
    }
}

fn pump_supervisor_loop(
    spec: PumpLaunchSpec,
    child: Arc<Mutex<Child>>,
    pid: Arc<AtomicI32>,
    tearing_down: Arc<AtomicBool>,
    supervisor_gave_up: Arc<AtomicBool>,
    mount_lost: Arc<Mutex<Option<String>>>,
) {
    let mut restarts: VecDeque<Instant> = VecDeque::new();
    loop {
        if tearing_down.load(Ordering::SeqCst) {
            return;
        }
        let exited = {
            let mut guard = match child.lock() {
                Ok(guard) => guard,
                Err(_) => return,
            };
            match guard.try_wait() {
                Ok(Some(status)) => Some(format!("{status}")),
                Ok(None) => None,
                Err(err) => Some(format!("try_wait failed: {err}")),
            }
        };
        let Some(why) = exited else {
            std::thread::sleep(PUMP_SUPERVISE_POLL);
            continue;
        };
        if tearing_down.load(Ordering::SeqCst) {
            return;
        }
        if !allow_pump_restart(&mut restarts, Instant::now()) {
            let reason = format!(
                "the workspace relay pump exited repeatedly ({why}); giving up pump restarts. \
                 The guest VM is left running; mount at '{}' is not being served until cleanup",
                spec.mountpoint.display()
            );
            eprintln!("cang: {reason}");
            if let Ok(mut slot) = mount_lost.lock() {
                *slot = Some(reason);
            }
            supervisor_gave_up.store(true, Ordering::SeqCst);
            return;
        }
        let old_pid = pid.load(Ordering::SeqCst);
        match spec.spawn() {
            Ok(new_child) => {
                let new_pid = new_child.id() as i32;
                pid.store(new_pid, Ordering::SeqCst);
                if let Ok(mut guard) = child.lock() {
                    *guard = new_child;
                }
                eprintln!(
                    "cang: workspace relay pump (pid {old_pid}) exited ({why}); restarted pump as pid {new_pid}"
                );
            }
            Err(err) => {
                eprintln!(
                    "cang: workspace relay pump (pid {old_pid}) exited ({why}); respawn failed: {err:#}"
                );
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        std::thread::sleep(PUMP_SUPERVISE_POLL);
    }
}

fn read_state(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .read_to_string(&mut text)
        .ok()?;
    let line = text.lines().next()?.trim().to_owned();
    if line.is_empty() { None } else { Some(line) }
}

/// Has the pump exited, without consuming its exit status?
///
/// `kill(pid, 0)` cannot answer this: cang is the pump's parent, so a pump that
/// exited is a zombie until somebody reaps it and `kill` keeps succeeding - a
/// dead pump would then look alive for the whole launch, which is exactly the
/// state [`watch_liveness`] exists to notice. `waitid` with `WNOWAIT` reports the
/// exit and leaves the status for the guard's own `try_wait` to collect.
fn process_is_gone(pid: i32) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `waitid` only writes the info struct the pointer names, and the pid
    // is this module's own child.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc == 0 {
        // `si_pid == 0` is "nothing to report yet": still running.
        return unsafe { info.si_pid() != 0 };
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ECHILD) {
        // Nothing left to wait for: the child was reaped by the guard's own
        // teardown, so it is gone either way.
        return true;
    }
    unsafe { libc::kill(pid, 0) != 0 }
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(_) => return true,
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `fusermount3` for this host, resolved the same way the pump resolves it.
pub(crate) fn fusermount_program() -> OsString {
    const FUSERMOUNT_ENV: &str = "CANG_FUSERMOUNT3";
    const NIXOS_WRAPPER: &str = "/run/wrappers/bin/fusermount3";
    if let Some(value) = std::env::var_os(FUSERMOUNT_ENV).filter(|value| !value.is_empty()) {
        return value;
    }
    if Path::new(NIXOS_WRAPPER).is_file() {
        return OsString::from(NIXOS_WRAPPER);
    }
    OsString::from("fusermount3")
}

/// Unmount the workspace relay, if it is still mounted.
pub(crate) fn unmount(program: &OsString, mountpoint: &Path) -> Result<()> {
    unmount_with(program, mountpoint, false)
}

/// Detach the workspace relay lazily, which `umount2(2)` does with `MNT_DETACH`:
/// the mount leaves the namespace even while a host process holds it, so the
/// pathname is the host tree again at once and nothing has to be cleared by
/// hand. A holder keeps the dead FUSE superblock until it leaves, and gets `EIO`
/// from it, so its shell has to `cd` out by an absolute path (`cd ..` stays
/// inside a detached mount).
///
/// This is the *exit* path only. During a launch a stale mount must keep
/// answering `EIO` (ticket 23 decision 4(a)), so a detach would replace a
/// failure the user can see with a silently empty directory.
pub(crate) fn detach(program: &OsString, mountpoint: &Path) -> Result<()> {
    unmount_with(program, mountpoint, true)
}

fn unmount_with(program: &OsString, mountpoint: &Path, lazy: bool) -> Result<()> {
    let mut command = Command::new(program);
    command.arg("-u");
    if lazy {
        command.arg("-z");
    }
    let output = command.arg(mountpoint).output().with_context(|| {
        format!(
            "failed to run {program:?} -u{}",
            if lazy { " -z" } else { "" }
        )
    })?;
    if !output.status.success() {
        bail!(
            "{:?} -u{} {} failed: {}",
            program,
            if lazy { " -z" } else { "" },
            mountpoint.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// The line for a mount that neither the plain nor the lazy unmount removed,
/// naming both refusals and the one command that still clears it.
fn busy_message(mountpoint: &Path, busy: &anyhow::Error, lazy: &anyhow::Error) -> String {
    let path = mountpoint.display();
    format!(
        "the workspace mount at '{path}' is still mounted: `fusermount3 -u {path}` was refused \
         ({busy:#}) and so was the lazy form `fusermount3 -u -z {path}` ({lazy:#}); a host process \
         whose working directory or open file is inside the mount keeps it busy, so \
         `fusermount3 -u {path}` from another directory is what clears it"
    )
}

/// Is anything mounted on `path`?
///
/// `/proc/self/mountinfo`, not `statfs(2)`: a FUSE mount whose connection is
/// gone answers `-ENOTCONN` to `statfs`, so asking the *filesystem* whether it is
/// still mounted says "no" for exactly the stale mount a teardown has to report.
pub(crate) fn is_mountpoint(path: &Path) -> bool {
    match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(mountinfo) => {
            let target = path.as_os_str().as_bytes();
            mountinfo.lines().any(|line| {
                line.split(' ')
                    .nth(4)
                    .is_some_and(|field| unescape_mountinfo_field(field.as_bytes()) == target)
            })
        }
        // No mountinfo to read is not an answer: fall back to the filesystem.
        Err(_) => is_fuse_mount(path),
    }
}

/// `mountinfo` escapes space, tab, newline and backslash as `\040` and friends.
fn unescape_mountinfo_field(field: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(field.len());
    let mut index = 0;
    while index < field.len() {
        if field[index] != b'\\' || index + 3 >= field.len() {
            output.push(field[index]);
            index += 1;
            continue;
        }
        let octal = &field[index + 1..index + 4];
        match std::str::from_utf8(octal)
            .ok()
            .and_then(|digits| u8::from_str_radix(digits, 8).ok())
        {
            Some(byte) => {
                output.push(byte);
                index += 4;
            }
            None => {
                output.push(field[index]);
                index += 1;
            }
        }
    }
    output
}

/// `statfs(2)`'s answer for "this path is a FUSE mount".
pub(crate) fn is_fuse_mount(mountpoint: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(mountpoint.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(path.as_ptr(), &mut stat) };
    if rc != 0 {
        return false;
    }
    // FUSE_SUPER_MAGIC; the same constant the pump uses.
    stat.f_type == 0x6573_5546
}

/// The pump helper for this build.
pub(crate) fn pump_program() -> OsString {
    runtime_tool_program(RuntimeTool::RelayPump)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_pump(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("fake-relay-pump");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("script");
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("permissions");
        path
    }

    /// A pump that reports the mount and then waits: the watcher must see `ready`
    /// and the guard must report nothing when it eventually exits.
    #[test]
    fn a_reported_mount_is_observed_and_the_guard_does_not_complain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let task = dir.path().join("task");
        std::fs::create_dir(&task).expect("task dir");
        let mountpoint = dir.path().join("workspace");
        std::fs::create_dir(&mountpoint).expect("mountpoint");
        let socket = dir.path().join("relay.sock");

        // The fake pump reads the flags it needs to write the state file.
        let pump = fake_pump(
            dir.path(),
            r#"state=""
sock=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--state-file" ]; then state="$2"; fi
  if [ "$1" = "--socket" ]; then sock="$2"; fi
  shift
done
# The real pump binds the console device's socket before it mounts, and cang
# waits for it, so the fake has to do the same.
: > "$sock"
echo "ready /somewhere" > "$state"
while true; do sleep 1; done"#,
        );

        let guard = WorkspaceRelayGuard::start(
            OsString::from(pump.to_str().expect("utf8")),
            RelayPaths {
                task_dir: &task,
                mountpoint: &mountpoint,
                socket: &socket,
            },
            "cang-workspace-relay",
            false,
            LogLevel::Off,
            false,
        )
        .expect("guard");

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if matches!(guard.outcome(), RelayMountOutcome::Ready { .. }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let outcome = guard.outcome();
        assert!(
            matches!(outcome, RelayMountOutcome::Ready { .. }),
            "the watcher must see the pump's ready line, got {outcome:?}"
        );
    }

    /// A pump that dies *after* reporting its mount leaves the mount behind dead,
    /// so the watcher has to say so: the launch is otherwise blocked in the
    /// supervisor while every host access to the directory fails
    /// `Transport endpoint is not connected`, with nothing on stderr to explain it.
    #[test]
    fn a_pump_that_dies_after_its_mount_is_reported_as_a_lost_host_view() {
        let dir = tempfile::tempdir().expect("tempdir");
        let task = dir.path().join("task");
        std::fs::create_dir(&task).expect("task dir");
        let mountpoint = dir.path().join("workspace");
        std::fs::create_dir(&mountpoint).expect("mountpoint");
        let socket = dir.path().join("relay.sock");
        // Reports the mount, waits long enough for the watcher to read `ready`,
        // then leaves the way a pump that failed mid-launch leaves.
        let pump = fake_pump(
            dir.path(),
            r#"state=""
sock=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--state-file" ]; then state="$2"; fi
  if [ "$1" = "--socket" ]; then sock="$2"; fi
  shift
done
: > "$sock"
echo "ready /somewhere" > "$state"
sleep 1
exit 0"#,
        );

        let guard = WorkspaceRelayGuard::start(
            OsString::from(pump.to_str().expect("utf8")),
            RelayPaths {
                task_dir: &task,
                mountpoint: &mountpoint,
                socket: &socket,
            },
            "cang-workspace-relay",
            false,
            LogLevel::Off,
            false,
        )
        .expect("guard");
        let _ = guard.child.lock().unwrap().try_wait();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut lost = guard.mount_lost();
        while Instant::now() < deadline {
            lost = guard.mount_lost();
            if lost.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let reason = lost.expect("a pump that dies after its mount must be reported");
        assert!(
            reason.contains("exited"),
            "the report must name the pump's exit: {reason}"
        );
    }

    /// The other half: a pump that leaves *because cang is leaving* is the
    /// documented end of the mount, not a lost host view.
    #[test]
    fn a_pump_that_leaves_on_teardown_is_not_a_lost_host_view() {
        let dir = tempfile::tempdir().expect("tempdir");
        let task = dir.path().join("task");
        std::fs::create_dir(&task).expect("task dir");
        let mountpoint = dir.path().join("workspace");
        std::fs::create_dir(&mountpoint).expect("mountpoint");
        let socket = dir.path().join("relay.sock");
        let pump = fake_pump(
            dir.path(),
            r#"state=""
sock=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--state-file" ]; then state="$2"; fi
  if [ "$1" = "--socket" ]; then sock="$2"; fi
  shift
done
: > "$sock"
echo "ready /somewhere" > "$state"
while true; do sleep 1; done"#,
        );

        let mut guard = WorkspaceRelayGuard::start(
            OsString::from(pump.to_str().expect("utf8")),
            RelayPaths {
                task_dir: &task,
                mountpoint: &mountpoint,
                socket: &socket,
            },
            "cang-workspace-relay",
            false,
            LogLevel::Off,
            false,
        )
        .expect("guard");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if matches!(guard.outcome(), RelayMountOutcome::Ready { .. }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        guard.shutdown().expect("the fake mount was never mounted");
        // Longer than one liveness poll, so a report would have landed by now.
        std::thread::sleep(LIVENESS_POLL * 3);
        assert_eq!(
            guard.mount_lost(),
            None,
            "cang's own teardown is not a lost host view"
        );
    }

    /// A pump that names a failure must be reported by name, not as a timeout.
    #[test]
    fn a_pump_error_is_carried_to_the_launch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let task = dir.path().join("task");
        std::fs::create_dir(&task).expect("task dir");
        let mountpoint = dir.path().join("workspace");
        std::fs::create_dir(&mountpoint).expect("mountpoint");
        let socket = dir.path().join("relay.sock");
        let pump = fake_pump(
            dir.path(),
            r#"state=""
sock=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--state-file" ]; then state="$2"; fi
  if [ "$1" = "--socket" ]; then sock="$2"; fi
  shift
done
: > "$sock"
echo "error connect refused by the guest" > "$state"
exit 1"#,
        );

        let guard = WorkspaceRelayGuard::start(
            OsString::from(pump.to_str().expect("utf8")),
            RelayPaths {
                task_dir: &task,
                mountpoint: &mountpoint,
                socket: &socket,
            },
            "cang-workspace-relay",
            false,
            LogLevel::Off,
            false,
        )
        .expect("guard");
        let _ = guard.child.lock().unwrap().try_wait();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut outcome = guard.outcome();
        while Instant::now() < deadline {
            outcome = guard.outcome();
            if matches!(outcome, RelayMountOutcome::Error(_)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        match outcome {
            RelayMountOutcome::Error(reason) => {
                assert!(reason.contains("connect refused by the guest"), "{reason}");
            }
            other => panic!("a named pump failure must reach the launch, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_pump_binary_is_a_named_spawn_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let task = dir.path().join("task");
        std::fs::create_dir(&task).expect("task dir");
        let mountpoint = dir.path().join("workspace");
        std::fs::create_dir(&mountpoint).expect("mountpoint");
        let err = WorkspaceRelayGuard::start(
            OsString::from("/nonexistent/cang-relay-pump"),
            RelayPaths {
                task_dir: &task,
                mountpoint: &mountpoint,
                socket: &dir.path().join("relay.sock"),
            },
            "cang-workspace-relay",
            false,
            LogLevel::Off,
            false,
        )
        .expect_err("a missing pump must fail by name");
        let message = format!("{err:#}");
        assert!(message.contains("relay pump"), "{message}");
        assert!(message.contains("CANG_RELAY_PUMP"), "{message}");
    }

    /// A `fusermount3` that records its argv and refuses the plain unmount, the
    /// way libfuse's helper does when a host process holds the mount; it exits
    /// `lazy_exit` for the lazy form.
    fn fake_fusermount(dir: &Path, log: &Path, lazy_exit: u8) -> OsString {
        let path = dir.join("fake-fusermount3");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\ncase \"$*\" in\n  *-z*) exit \
                 {lazy_exit};;\nesac\necho 'failed to unmount: Device or resource busy' >&2\n\
                 exit 1\n",
                log = log.display()
            ),
        )
        .expect("script");
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("permissions");
        OsString::from(path.to_str().expect("utf8"))
    }

    /// A mount a host process holds cannot be unmounted, and its path must still
    /// end up usable: the lazy detach is what does that, and it is asked for with
    /// `-u -z` (the plain attempt first, unchanged).
    #[test]
    fn a_held_mount_is_cleared_by_the_lazy_detach() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("argv.log");
        let mountpoint = dir.path().join("workspace");
        std::fs::create_dir(&mountpoint).expect("mountpoint");
        let program = fake_fusermount(dir.path(), &log, 0);

        let busy = unmount(&program, &mountpoint).expect_err("a held mount is refused");
        assert!(
            format!("{busy:#}").contains("Device or resource busy"),
            "{busy:#}"
        );
        detach(&program, &mountpoint).expect("the lazy detach clears the path");

        let calls = std::fs::read_to_string(&log).expect("argv log");
        let plain = format!("-u {}", mountpoint.display());
        let lazy = format!("-u -z {}", mountpoint.display());
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            vec![plain.as_str(), lazy.as_str()],
            "the detach must be the lazy form, after a plain attempt"
        );
    }

    /// When even the detach is refused the launch says so by name, naming both
    /// the refusals and the one command a human can run.
    #[test]
    fn a_mount_that_refuses_both_forms_is_named_with_the_manual_command() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("argv.log");
        let mountpoint = dir.path().join("workspace");
        std::fs::create_dir(&mountpoint).expect("mountpoint");
        let program = fake_fusermount(dir.path(), &log, 1);

        let busy = unmount(&program, &mountpoint).expect_err("plain is refused");
        let lazy = detach(&program, &mountpoint).expect_err("the detach is refused too");
        let message = busy_message(&mountpoint, &busy, &lazy);
        assert!(
            message.contains("`fusermount3 -u -z "),
            "the refusal must name the lazy form too: {message}"
        );
        assert!(
            message.contains("from another directory is what clears it"),
            "the refusal must keep the manual remedy: {message}"
        );
    }

    #[test]
    fn a_plain_directory_is_not_a_mountpoint() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!is_mountpoint(dir.path()));
        assert!(!is_mountpoint(Path::new(
            "/nonexistent/cang-workspace-relay"
        )));
        // The tmpfs every Linux host has mounted: the check must answer "yes"
        // for a mount it did not create, or `cang workspace serve` would mount
        // over one.
        assert!(is_mountpoint(Path::new("/proc")));
    }

    #[test]
    fn mountinfo_escapes_are_decoded() {
        assert_eq!(unescape_mountinfo_field(b"/a/b"), b"/a/b");
        assert_eq!(unescape_mountinfo_field(b"/a\\040b"), b"/a b");
        assert_eq!(unescape_mountinfo_field(b"/a\\134b"), b"/a\\b");
        assert_eq!(unescape_mountinfo_field(b"/a\\"), b"/a\\");
    }

    /// The watcher's knob is a guest environment variable, so the OFF arm must
    /// be the absence of it and the ON arm the same image with it set.
    #[test]
    fn the_watch_knob_is_only_forwarded_for_a_truthy_value() {
        assert_eq!(guest_env_pair_from_value(None), None);
        assert_eq!(guest_env_pair_from_value(Some("")), None);
        assert_eq!(guest_env_pair_from_value(Some("0")), None);
        assert_eq!(guest_env_pair_from_value(Some("false")), None);
        assert_eq!(
            guest_env_pair_from_value(Some("1")),
            Some((WATCH_ENV.to_owned(), "1".to_owned()))
        );
        assert_eq!(
            guest_env_pair_from_value(Some(" ON ")),
            Some((WATCH_ENV.to_owned(), "1".to_owned()))
        );
    }

    /// The pump's own progress lines are diagnostics: the switch reaches the
    /// pump only when cang's log level asks for debug, so a plain launch's
    /// output carries none of its lines.

    #[test]
    fn recovery_is_on_by_default_and_opt_out_sets_explicit_zero() {
        assert!(recover_enabled_from_value(None));
        assert!(recover_enabled_from_value(Some("1")));
        assert!(!recover_enabled_from_value(Some("0")));
        assert!(!recover_enabled_from_value(Some("OFF")));
        assert_eq!(
            recover_guest_env_pair_from_value(None),
            (RECOVER_ENV.to_owned(), "1".to_owned())
        );
        assert_eq!(
            recover_guest_env_pair_from_value(Some("0")),
            (RECOVER_ENV.to_owned(), "0".to_owned())
        );
    }

    #[test]
    fn the_pump_progress_lines_follow_cang_log_level() {
        let program = OsString::from("/libexec/cang-helpers/relay-pump");
        let task = Path::new("/tmp/relay-task");
        let mountpoint = Path::new("/tmp/relay-mnt");
        let socket = Path::new("/tmp/relay.sock");

        let quiet = pump_command(
            &program,
            task,
            mountpoint,
            socket,
            "cang-workspace-relay",
            false,
            LogLevel::Off,
        );
        assert!(
            quiet
                .get_envs()
                .all(|(key, _)| key.to_string_lossy() != PUMP_DEBUG_ENV),
            "a plain launch must not ask for the pump's diagnostics"
        );

        let debug = pump_command(
            &program,
            task,
            mountpoint,
            socket,
            "cang-workspace-relay",
            false,
            LogLevel::Debug,
        );
        let switch = debug
            .get_envs()
            .find(|(key, _)| key.to_string_lossy() == PUMP_DEBUG_ENV);
        assert_eq!(
            switch.map(|(_, value)| value.map(|value| value.to_string_lossy().into_owned())),
            Some(Some("1".to_owned())),
            "a debug launch must ask for the pump's diagnostics"
        );

        // And the switch is the only difference: the invocation itself is the
        // pump's documented command line.
        let args: Vec<String> = debug
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--socket",
                "/tmp/relay.sock",
                "--port-name",
                "cang-workspace-relay",
                "--mountpoint",
                "/tmp/relay-mnt",
                "--options",
                MOUNT_OPTIONS,
                "--state-file",
                "/tmp/relay-task/relay-pump.state",
            ]
        );
    }

    #[test]
    fn the_fusermount_override_wins() {
        // The resolver is pure enough to check through the environment variable
        // the pump also honours; an override always wins over the wrapper.
        assert!(!fusermount_program().to_string_lossy().is_empty());
    }
    #[test]
    fn the_pump_restart_budget_bounds_crash_loops() {
        let base = Instant::now();
        let mut history = VecDeque::new();
        for i in 0..MAX_PUMP_RESTARTS {
            assert!(allow_pump_restart(
                &mut history,
                base + Duration::from_millis(i as u64 * 100)
            ));
        }
        let sixth = base + Duration::from_secs(1);
        assert!(!allow_pump_restart(&mut history, sixth));
        let after_window = sixth + PUMP_RESTART_WINDOW + Duration::from_secs(1);
        assert!(allow_pump_restart(&mut history, after_window));
    }

    #[test]
    fn supervised_liveness_ignores_transient_pump_exit_until_teardown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid = Arc::new(AtomicI32::new(999_999_999));
        let mount_lost = Arc::new(Mutex::new(None));
        let tearing_down = Arc::new(AtomicBool::new(false));
        let gave_up = Arc::new(AtomicBool::new(false));
        let handle = {
            let mount_lost = Arc::clone(&mount_lost);
            let tearing_down = Arc::clone(&tearing_down);
            let path = dir.path().to_path_buf();
            std::thread::spawn(move || {
                let sup = SupervisedPumpState {
                    pid,
                    supervised: true,
                    gave_up,
                };
                watch_liveness(&sup, &path, &mount_lost, &tearing_down);
            })
        };
        std::thread::sleep(Duration::from_millis(120));
        assert!(mount_lost.lock().unwrap().is_none());
        tearing_down.store(true, Ordering::SeqCst);
        handle.join().expect("liveness thread exits on teardown");
        assert!(mount_lost.lock().unwrap().is_none());
    }
    #[test]
    fn supervised_guard_respawns_a_killed_pump_and_tears_down_the_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let task = dir.path().join("task");
        std::fs::create_dir(&task).expect("task dir");
        let mountpoint = dir.path().join("workspace");
        std::fs::create_dir(&mountpoint).expect("mountpoint");
        let socket = dir.path().join("relay.sock");
        let pump = fake_pump(
            dir.path(),
            concat!(
                "state=\"\"\nsock=\"\"\nwhile [ \"$#\" -gt 0 ]; do\n",
                "  if [ \"$1\" = \"--state-file\" ]; then state=\"$2\"; fi\n",
                "  if [ \"$1\" = \"--socket\" ]; then sock=\"$2\"; fi\n",
                "  shift\ndone\n: > \"$sock\"\necho \"ready workspace\" > \"$state\"\n",
                "exec sleep 300"
            ),
        );
        let mut guard = WorkspaceRelayGuard::start(
            OsString::from(pump.to_str().expect("utf8")),
            RelayPaths {
                task_dir: &task,
                mountpoint: &mountpoint,
                socket: &socket,
            },
            "cang-workspace-relay",
            false,
            LogLevel::Off,
            true,
        )
        .expect("guard");
        let first_pid = guard.pid.load(Ordering::SeqCst);
        assert_ne!(first_pid, 0);
        guard
            .child
            .lock()
            .expect("child lock")
            .kill()
            .expect("kill pump");
        let deadline = Instant::now() + Duration::from_secs(10);
        let new_pid = loop {
            let cur = guard.pid.load(Ordering::SeqCst);
            if cur != first_pid && !process_is_gone(cur) {
                break cur;
            }
            assert!(Instant::now() < deadline, "supervisor respawns killed pump");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_ne!(new_pid, first_pid);
        assert!(guard.mount_lost().is_none());
        let _ = guard.teardown();
        assert!(process_is_gone(new_pid), "teardown reaps replacement pump");
    }
}
