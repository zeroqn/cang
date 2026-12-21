//! Runtime boundary for opt-in automatic balloon inflation.
//!
//! This module owns the helper watcher loop's balloon state machine and the
//! sandboxed worker's control loop. Pure decisions live in `health`, `coord`
//! and `worker`; here those decisions are driven by real descriptors, process
//! identities and the host monotonic clock.

use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cang_exec_protocol::{Frame, PROTOCOL_VERSION, read_frame, write_frame};
use cang_libkrun::{BalloonControlStatus, SharedBalloonControl};
use serde::{Deserialize, Serialize};

use super::coord::{
    ClearCause, CoordStore, DeliverOutcome, DeliveredGrant, GrantDecision, HostSample,
    MemberIdentity, ParticipantRefresh, ReconciliationOutcome, Registration, WorkerEvidenceSample,
};
use super::health::{
    AdmissionDecision, ClearReason, GuestBalloonCounters, GuestHealth, GuestHealthTracker,
    HealthRequest, RecoveryError, RecoveryEvidence,
};
use super::worker::{
    ControlMessage, NonblockingFrameReader, ReadOutcome, WorkerClearReason, WorkerState,
};
use super::{
    BALLOON_STATUS_FILE_NAME, BalloonMode, BalloonState, BalloonStatus, FallbackReason,
    PAGE_SIZE_BYTES, WORKER_PERMISSION_WINDOW_MS,
};

pub(crate) const CONTROL_FD_ENV: &str = "CANG_BALLOON_CONTROL_FD";
pub(crate) const COORD_FD_ENV: &str = "CANG_BALLOON_COORD_DIR_FD";
pub(crate) const HOST_UID_ENV: &str = "CANG_BALLOON_HOST_UID";
pub(crate) const LAUNCH_ID_ENV: &str = "CANG_BALLOON_LAUNCH_ID";

const MARKER_NAME: &str = "balloon-health.status";
const HEALTH_QUERY_TIMEOUT: Duration = Duration::from_millis(1500);
#[cfg(feature = "balloon-diagnostic")]
const REUSE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const WORKER_POLL: Duration = Duration::from_millis(25);

/// Controlled input from the memory watcher: host memory, host PSI and the
/// cache action that ran in this sample.
#[derive(Debug, Clone)]
pub(crate) struct AutoTickInput {
    pub(crate) mem_total_kib: u64,
    pub(crate) mem_available_kib: u64,
    pub(crate) psi_full_avg10_percent: f64,
    pub(crate) cgroup_pressure: Option<PathBuf>,
    pub(crate) cache_attempted: bool,
    pub(crate) cache_replied: bool,
}

/// Per-launch inputs the helper watcher needs; descriptors are transferred by
/// the launcher/helper boundary, never by a guest.
#[derive(Debug)]
pub(crate) struct AutoTarget {
    pub(crate) helper_fd: OwnedFd,
    pub(crate) exec_socket: PathBuf,
    pub(crate) task_dir: PathBuf,
    pub(crate) host_uid: u32,
    pub(crate) coord_fd: Option<OwnedFd>,
    pub(crate) launch_id: String,
    pub(crate) launch_numeric: u64,
    #[cfg(feature = "balloon-diagnostic")]
    pub(crate) diagnostic_fd: Option<OwnedFd>,
}

#[cfg(feature = "balloon-diagnostic")]
pub(crate) const DIAGNOSTIC_FD_ENV: &str = "CANG_BALLOON_DIAG_FD";
#[cfg(feature = "balloon-diagnostic")]
pub(crate) const WORKER_DIAGNOSTIC_ENV: &str = "CANG_BALLOON_WORKER_DIAG";

/// Launcher-side coordinator directory preparation. The returned descriptor is
/// kept open across the helper exec and passed by number; the helper verifies
/// its ownership/mode before using it.
pub(crate) fn prepare_launcher_coord_dir(host_uid: u32) -> Result<OwnedFd> {
    let path = CoordStore::default_dir(host_uid);
    let fd = super::open_verified_private_dir(&path, host_uid, true)?;
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error()).context("read balloon coord fd flags");
    }
    let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags & !libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error()).context("clear balloon coord fd cloexec");
    }
    Ok(fd)
}

/// Adopt the inherited coordinator directory descriptor and pin it.
pub(crate) fn adopt_coord_fd(raw: RawFd, expected_uid: u32) -> Result<OwnedFd> {
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFD);
        if flags < 0 {
            return Err(std::io::Error::last_os_error()).context("read inherited coord fd flags");
        }
        if libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
            return Err(std::io::Error::last_os_error()).context("set inherited coord fd cloexec");
        }
    }
    super::verify_private_dir_fd(raw, expected_uid)
        .context("inherited balloon coord directory is not private")?;
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

pub(crate) fn global_reclaim_disabled() -> bool {
    match std::env::var("CANG_MEMORY_RECLAIM") {
        Ok(value) => matches!(value.trim(), "0" | "false" | "no" | "off"),
        Err(_) => false,
    }
}

pub(crate) fn reserve_override_mib_from_env() -> Option<u64> {
    std::env::var("CANG_MEMORY_RECLAIM_RESERVE_MIB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}

pub(crate) fn monotonic_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts is a valid writable timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64)
        .saturating_mul(1000)
        .saturating_add((ts.tv_nsec as u64) / 1_000_000)
}

pub(crate) fn unix_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
    (ts.tv_sec as u64)
        .saturating_mul(1000)
        .saturating_add((ts.tv_nsec as u64) / 1_000_000)
}

pub(crate) fn read_boot_id() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub(crate) fn process_start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 2..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // Field 22 (starttime) is index 19 after comm (field 2) and ')'.
    fields.get(19)?.parse::<u64>().ok()
}

pub(crate) fn current_start_time() -> u64 {
    process_start_time(std::process::id()).unwrap_or(0)
}

fn first_child_pid(worker_pid: Option<i32>) -> Option<u32> {
    let pid = worker_pid?;
    let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).ok()?;
    children
        .split_whitespace()
        .filter_map(|p| p.parse::<u32>().ok())
        .find(|p| *p > 0)
}

fn discover_health_marker(task_dir: &Path) -> bool {
    for share in ["rootfs-btrfs-snapshot", "prepared-root"] {
        let dir = task_dir.join(share).join("status");
        if let Ok(meta) = fs::symlink_metadata(&dir)
            && (!meta.is_dir() || meta.file_type().is_symlink())
        {
            continue;
        }
        let path = dir.join(MARKER_NAME);
        let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
        else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > 1024 {
            continue;
        }
        let mut body = String::new();
        use std::io::Read;
        if file.take(1025).read_to_string(&mut body).is_err() || body.len() > 1024 {
            continue;
        }
        let mut version: Option<&str> = None;
        let mut protocol: Option<&str> = None;
        let mut bad = false;
        for line in body.lines() {
            let line = line.trim();
            if let Some(value) = line.strip_prefix("version=") {
                if version.is_some_and(|seen| seen != value) {
                    bad = true;
                    break;
                }
                version = Some(value);
            } else if let Some(value) = line.strip_prefix("protocol=") {
                if protocol.is_some_and(|seen| seen != value) {
                    bad = true;
                    break;
                }
                protocol = Some(value);
            }
        }
        if !bad && version == Some("1") && protocol == Some("health-v1") {
            return true;
        }
    }
    false
}

fn process_state(pid: u32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 2..)?;
    rest.chars().next()
}

fn process_identity_alive(pid: u32, start_time: u64) -> bool {
    pid > 0
        && start_time > 0
        && process_start_time(pid) == Some(start_time)
        && !matches!(process_state(pid), Some('Z' | 'X' | 'x') | None)
}

fn verify_cgroup_member(pid: u32, pressure_path: &Path) -> bool {
    let procs = pressure_path.with_file_name("cgroup.procs");
    if let Ok(text) = fs::read_to_string(&procs)
        && text
            .split_whitespace()
            .any(|value| value.parse::<u32>().ok() == Some(pid))
    {
        return true;
    }
    // Fallback for delegated cgroups whose control files are not readable by
    // the helper: match `/proc/<pid>/cgroup` to the cgroup directory name.
    let Some(dir_name) = pressure_path
        .parent()
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    let Ok(cgroup) = fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return false;
    };
    let Some(relative) = cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::trim)
    else {
        return false;
    };
    relative
        .rsplit('/')
        .next()
        .is_some_and(|leaf| leaf == dir_name)
}

fn read_vmstat_counter(name: &str) -> Option<u64> {
    let text = fs::read_to_string("/proc/vmstat").ok()?;
    text.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        if parts.next()? == name {
            parts.next()?.parse().ok()
        } else {
            None
        }
    })
}

fn read_cgroup_psi_full(cgroup: Option<&Path>) -> Option<u32> {
    let path = cgroup?;
    let text = fs::read_to_string(path).ok()?;
    let line = text.lines().find(|l| l.starts_with("full "))?;
    let value = line
        .split_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))?
        .parse::<f64>()
        .ok()?;
    Some((value * 100.0).round().max(0.0) as u32)
}

fn read_process_swap_bytes(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let line = text.lines().find(|l| l.starts_with("Swap:"))?;
    let kib = line.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(kib.saturating_mul(1024))
}

fn connect_guest_socket(exec_socket: &Path) -> Result<UnixStream> {
    let bytes = exec_socket.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() + 1 >= address.sun_path.len() {
        bail!("guest health socket path is too long");
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in bytes.iter().enumerate() {
        address.sun_path[slot] = *byte as libc::c_char;
    }
    address.sun_path[bytes.len()] = 0;
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("create guest health socket");
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let address_len =
        (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
    let rc = unsafe {
        libc::connect(
            owned.as_raw_fd(),
            &address as *const libc::sockaddr_un as *const libc::sockaddr,
            address_len,
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(err)
                .with_context(|| format!("connect guest health socket {}", exec_socket.display()));
        }
        let mut poll_fd = libc::pollfd {
            fd: owned.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let timeout_ms = HEALTH_QUERY_TIMEOUT.as_millis().min(i32::MAX as u128) as i32;
        let polled = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
        if polled <= 0 {
            return Err(anyhow::anyhow!("guest health socket connect timed out"));
        }
        let mut so_error: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                owned.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut so_error as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 || so_error != 0 {
            return Err(anyhow::anyhow!(
                "guest health socket connect failed: {}",
                std::io::Error::from_raw_os_error(so_error)
            ));
        }
    }
    let stream = UnixStream::from(owned);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn query_guest_health(
    exec_socket: &Path,
    launch_id: u64,
    request_id: u64,
) -> Result<cang_exec_protocol::GuestHealthReport> {
    let mut stream = connect_guest_socket(exec_socket)?;
    stream.set_read_timeout(Some(HEALTH_QUERY_TIMEOUT))?;
    stream.set_write_timeout(Some(HEALTH_QUERY_TIMEOUT))?;
    write_frame(
        &mut stream,
        &Frame::Hello {
            version: PROTOCOL_VERSION,
        },
    )?;
    match read_frame(&mut stream)? {
        Some(Frame::Ready) => {}
        other => bail!("unexpected guest health hello reply: {other:?}"),
    }
    write_frame(
        &mut stream,
        &Frame::HealthQuery {
            launch_id,
            request_id,
        },
    )?;
    match read_frame(&mut stream)? {
        Some(Frame::HealthReport(report)) => Ok(report),
        Some(Frame::Error(message)) => bail!("guest health error: {message}"),
        other => bail!("unexpected guest health reply: {other:?}"),
    }
}

#[cfg(feature = "balloon-diagnostic")]
fn query_guest_reuse_probe(
    exec_socket: &Path,
    launch_id: u64,
    request_id: u64,
    device_generation: u64,
    expected_pfns: &[u32],
) -> Result<cang_exec_protocol::GuestReuseProbeReport> {
    let mut stream = connect_guest_socket(exec_socket)?;
    stream.set_read_timeout(Some(REUSE_PROBE_TIMEOUT))?;
    stream.set_write_timeout(Some(REUSE_PROBE_TIMEOUT))?;
    write_frame(
        &mut stream,
        &Frame::Hello {
            version: PROTOCOL_VERSION,
        },
    )?;
    match read_frame(&mut stream)? {
        Some(Frame::Ready) => {}
        other => bail!("unexpected guest reuse probe hello reply: {other:?}"),
    }
    write_frame(
        &mut stream,
        &Frame::ReuseProbe {
            launch_id,
            request_id,
            device_generation,
            expected_pfns: expected_pfns.to_vec(),
        },
    )?;
    match read_frame(&mut stream)? {
        Some(Frame::ReuseProbeReport(report)) => Ok(report),
        Some(Frame::Error(message)) => bail!("guest reuse probe error: {message}"),
        other => bail!("unexpected guest reuse probe reply: {other:?}"),
    }
}

fn map_health_report(
    launch_id: &str,
    report: &cang_exec_protocol::GuestHealthReport,
) -> GuestHealth {
    GuestHealth {
        launch_id: launch_id.to_owned(),
        guest_boot_id: report.boot_id.clone(),
        request_id: report.request_id,
        mem_total_bytes: report.mem_total_bytes,
        mem_available_bytes: report.mem_available_bytes,
        anon_bytes: report.anon_pages_bytes,
        file_cache_bytes: report.cache_bytes,
        psi_memory_full_avg10_hundredths: report.psi_full_avg10_centipercent,
        zram_mem_used_total_bytes: report.zram_mem_used_total,
        zram_mem_limit_bytes: report.zram_mem_limit,
        swap_used_slots: report.zram_swap_used_kib,
        swap_total_slots: report.zram_swap_total_kib,
        zram_failed_reads: report.zram_failed_reads,
        zram_failed_writes: report.zram_failed_writes,
        responder_identity: (u64::from(report.responder_pid) << 32) ^ report.responder_start_time,
        responder_alive: report.responder_present,
        responder_actions: report.responder_actions,
        kernel_oom_kills: report.oom_kill_count,
        emergency_deflations: 0,
        balloon_counters_valid: report.balloon_counters_valid,
        balloon: GuestBalloonCounters {
            nr_balloon_pages: report.nr_balloon_pages,
            inflate_pages: report.inflate_pages,
            deflate_pages: report.deflate_pages,
            migrate_pages: report.migration_pages,
        },
        workload_progress: report.workload_progress,
        guest_reported_ms: 0,
    }
}

const REQUIRED_BALLOON_FEATURES: u64 = (1 << 0) | (1 << 2) | (1 << 5);

fn worker_unsupported_reason(report: &WorkerReport) -> Option<FallbackReason> {
    if !report.eligible {
        return Some(if report.eligible_bytes == 0 {
            FallbackReason::UnsupportedRam
        } else {
            FallbackReason::UnsupportedDevice
        });
    }
    if !report.active
        || (report.acked_features & REQUIRED_BALLOON_FEATURES) != REQUIRED_BALLOON_FEATURES
    {
        return Some(FallbackReason::UnsupportedDevice);
    }
    if report.error.is_some() && report.protocol_errors > 0 {
        return Some(FallbackReason::UnsupportedDevice);
    }
    None
}

// ---------------------------------------------------------------------------
// Worker-side status report and control thread
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct WorkerReport {
    pub(crate) pid: u32,
    pub(crate) start_time: u64,
    pub(crate) generation: u64,
    pub(crate) target_pages: u64,
    pub(crate) actual_pages: u64,
    pub(crate) outstanding_pages: u64,
    pub(crate) inflate_completed_pages: u64,
    pub(crate) deflate_completed_pages: u64,
    pub(crate) discard_failures: u64,
    pub(crate) migration_pages: u64,
    pub(crate) protocol_errors: u64,
    pub(crate) active: bool,
    pub(crate) acked_features: u64,
    pub(crate) eligible: bool,
    pub(crate) eligible_bytes: u64,
    pub(crate) completion_confirmed: bool,
    pub(crate) lockout: bool,
    pub(crate) error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) clear_return_pages: Vec<u32>,
    #[serde(default)]
    pub(crate) clear_return_epoch: u64,
    #[serde(default)]
    pub(crate) clear_return_ambiguous: bool,
}

fn set_nonblocking(fd: RawFd) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error()).context("read fd flags");
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error()).context("set fd nonblocking");
    }
    Ok(())
}

pub(crate) struct WorkerControlGuard {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for WorkerControlGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Start the sandboxed VM worker's independent balloon control loop. The loop
/// applies absolute targets and enforces its own deadlines even when the helper
/// stalls or disappears. It never requires filesystem access after startup.
pub(crate) fn spawn_worker_control(
    control: Option<SharedBalloonControl>,
    fd: RawFd,
    launch_id: String,
    start_time: u64,
) -> WorkerControlGuard {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread = thread::Builder::new()
        .name("cang-balloon-worker".to_owned())
        .spawn(move || worker_control_loop(control, fd, launch_id, start_time, thread_stop))
        .ok();
    WorkerControlGuard { stop, thread }
}

fn status_from_control(
    control: Option<&SharedBalloonControl>,
) -> (Option<BalloonControlStatus>, Option<String>) {
    let Some(control) = control else {
        return (None, Some("balloon control unavailable".to_owned()));
    };
    match control.status() {
        Ok(status) => {
            let error = status.error.clone();
            (Some(status), error)
        }
        Err(err) => (None, Some(format!("{err:#}"))),
    }
}

fn worker_control_loop(
    control: Option<SharedBalloonControl>,
    fd: RawFd,
    launch_id: String,
    start_time: u64,
    stop: Arc<AtomicBool>,
) {
    let _ = set_nonblocking(fd);
    let pid = std::process::id();
    let (initial, initial_err) = status_from_control(control.as_ref());
    let generation = initial.as_ref().map(|s| s.generation).unwrap_or(0);
    #[cfg(feature = "balloon-diagnostic")]
    let mut state = if std::env::var_os(WORKER_DIAGNOSTIC_ENV).is_some() {
        WorkerState::with_limits(
            launch_id,
            generation,
            super::DIAGNOSTIC_WORKER_CLEAR_MS,
            super::DIAGNOSTIC_WORKER_CLEAR_MS,
        )
    } else {
        WorkerState::new_automatic(launch_id, generation)
    };
    #[cfg(not(feature = "balloon-diagnostic"))]
    let mut state = WorkerState::new_automatic(launch_id, generation);
    tracing::debug!(
        fd,
        generation,
        control = control.is_some(),
        "balloon worker control loop starting"
    );
    let mut reader = NonblockingFrameReader::new(fd);
    let mut report_buf: Vec<u8> = Vec::new();
    let mut report_offset = 0usize;
    let mut last_inflate = 0u64;
    let mut last_deflate = 0u64;
    let mut last_error: Option<String> = initial_err.clone();
    let mut sent = false;
    let mut closed = false;
    let mut last_send_ms = 0u64;
    #[cfg(feature = "balloon-diagnostic")]
    let mut last_clear_return_epoch = 0u64;
    #[cfg(feature = "balloon-diagnostic")]
    let mut pending_clear_return: Option<(u64, bool, Vec<u32>)> = None;

    while !stop.load(Ordering::Relaxed) {
        let now = monotonic_ms();
        if !closed {
            loop {
                match reader.poll() {
                    Ok(ReadOutcome::Message(message)) => match state.apply_message(&message, now) {
                        Ok(super::worker::WorkerOutcome::AcceptedTarget {
                            target_pages, ..
                        }) => {
                            if let Some(control) = &control
                                && let Err(err) = control.set_target_pages(target_pages as u32)
                            {
                                last_error = Some(format!("{err:#}"));
                                let _ = state.record_device_error(format!("{err:#}"), now);
                            }
                        }
                        Ok(super::worker::WorkerOutcome::Cleared { .. }) => {
                            if let Some(control) = &control {
                                let _ = control.set_target_pages(0);
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            last_error = Some(err.to_string());
                            if matches!(err, super::worker::WorkerError::DeviceError(_)) {
                                let _ = control.as_ref().map(|c| c.set_target_pages(0));
                            }
                        }
                    },
                    Ok(ReadOutcome::WouldBlock) => break,
                    Ok(ReadOutcome::Closed) => {
                        tracing::debug!(fd, "balloon worker control fd reached EOF");
                        closed = true;
                        state.note_control_lost();
                        break;
                    }
                    Err(err) => {
                        tracing::debug!(fd, %err, "balloon worker control read error");
                        last_error = Some(err.to_string());
                        closed = true;
                        state.note_control_lost();
                        break;
                    }
                }
            }
        }
        if let Some(reason) = state.take_clear_request() {
            if let Some(control) = &control {
                let _ = control.set_target_pages(0);
            }
            tracing::debug!(reason = ?reason, "balloon worker cleared target");
        }
        if closed {
            if let Some(control) = &control {
                let _ = control.set_target_pages(0);
            }
            break;
        }
        let mut tick = state.tick(now);
        if let Some(control) = &control {
            let (status, _) = status_from_control(Some(control));
            if let Some(status) = status {
                if status.generation != state.device_generation() {
                    state.note_device_reset(status.generation);
                    let _ = control.set_target_pages(0);
                    last_inflate = status.inflate_completed;
                    last_deflate = status.deflate_completed;
                    last_error = Some("device reset invalidated the balloon session".to_owned());
                }
                if let Some(err) = &status.error {
                    state.record_device_error(err.clone(), now);
                    let _ = control.set_target_pages(0);
                    last_error = Some(err.clone());
                }
                if status.generation == state.device_generation() {
                    if status.target_pages != state.target_pages() as u32
                        && !tick.clear_requested
                        && !state.lockout()
                        && let Err(err) = control.set_target_pages(state.target_pages() as u32)
                    {
                        last_error = Some(format!("{err:#}"));
                        state.record_device_error(format!("{err:#}"), now);
                    }
                    let delta_inflate = status.inflate_completed.saturating_sub(last_inflate);
                    if delta_inflate > 0
                        && state.target_pages() != 0
                        && let Err(err) = state.note_inflate_complete(delta_inflate, now)
                    {
                        last_error = Some(err.to_string());
                    }
                    last_inflate = status.inflate_completed;
                    let delta_deflate = status.deflate_completed.saturating_sub(last_deflate);
                    if delta_deflate > 0
                        && let Err(err) = state.note_deflate_complete(delta_deflate)
                    {
                        last_error = Some(err.to_string());
                    }
                    last_deflate = status.deflate_completed;
                    if let Err(err) = state.note_actual(u64::from(status.actual_pages), now) {
                        last_error = Some(err.to_string());
                    }
                    if let Err(err) = state.note_outstanding(status.outstanding_pages) {
                        last_error = Some(err.to_string());
                    }
                    tick = state.tick(now);
                    #[cfg(feature = "balloon-diagnostic")]
                    if status.target_pages == 0
                        && status.actual_pages == 0
                        && status.outstanding_pages == 0
                        && let Ok(clear) = control.last_clear_return()
                        && clear.epoch != last_clear_return_epoch
                    {
                        last_clear_return_epoch = clear.epoch;
                        pending_clear_return = Some((clear.epoch, clear.ambiguous, clear.pages));
                    }
                }
                #[cfg(feature = "balloon-diagnostic")]
                let (clear_return_epoch, clear_return_ambiguous, clear_return_pages) =
                    pending_clear_return
                        .as_ref()
                        .map(|(epoch, ambiguous, pages)| (*epoch, *ambiguous, pages.clone()))
                        .unwrap_or((0u64, false, Vec::new()));
                #[cfg(not(feature = "balloon-diagnostic"))]
                let (clear_return_epoch, clear_return_ambiguous, clear_return_pages) =
                    (0u64, false, Vec::new());
                let report = WorkerReport {
                    pid,
                    start_time,
                    generation: status.generation,
                    target_pages: state.target_pages(),
                    actual_pages: state.actual_pages(),
                    outstanding_pages: state.outstanding_pages(),
                    inflate_completed_pages: state.inflate_completed_pages(),
                    deflate_completed_pages: state.deflate_completed_pages(),
                    discard_failures: status.discard_failures,
                    migration_pages: status.migration_pages,
                    protocol_errors: status.protocol_errors,
                    active: status.active,
                    acked_features: status.acked_features,
                    eligible: status.eligible,
                    eligible_bytes: status.eligible_bytes,
                    completion_confirmed: tick.completion_confirmed,
                    lockout: state.lockout(),
                    error: last_error.clone().or_else(|| status.error.clone()),
                    clear_return_pages,
                    clear_return_epoch,
                    clear_return_ambiguous,
                };
                let included_clear_return =
                    !report.clear_return_pages.is_empty() || report.clear_return_epoch != 0;
                if (!sent || now.saturating_sub(last_send_ms) >= 250 || tick.clear_requested)
                    && let Ok(mut line) = serde_json::to_vec(&report)
                {
                    line.push(b'\n');
                    if report_buf.len().saturating_add(line.len())
                        > super::worker::MAX_QUEUED_WRITE_BYTES
                    {
                        state.note_control_lost();
                        let _ = control.set_target_pages(0);
                        closed = true;
                    } else {
                        report_buf.extend_from_slice(&line);
                        sent = true;
                        last_send_ms = now;
                        #[cfg(feature = "balloon-diagnostic")]
                        if included_clear_return && pending_clear_return.is_some() {
                            pending_clear_return = None;
                        }
                        #[cfg(not(feature = "balloon-diagnostic"))]
                        let _ = included_clear_return;
                    }
                }
            }
        }
        if closed {
            if let Some(control) = &control {
                let _ = control.set_target_pages(0);
            }
            break;
        }
        while report_offset < report_buf.len() {
            let remaining = &report_buf[report_offset..];
            let rc = unsafe {
                libc::write(
                    fd,
                    remaining.as_ptr() as *const libc::c_void,
                    remaining.len(),
                )
            };
            if rc < 0 {
                match std::io::Error::last_os_error().raw_os_error() {
                    Some(libc::EAGAIN) | Some(libc::EINTR) => break,
                    _ => {
                        closed = true;
                        state.note_control_lost();
                        if let Some(control) = &control {
                            let _ = control.set_target_pages(0);
                        }
                        break;
                    }
                }
            } else if rc == 0 {
                closed = true;
                state.note_control_lost();
                if let Some(control) = &control {
                    let _ = control.set_target_pages(0);
                }
                break;
            } else {
                report_offset += rc as usize;
            }
        }
        if closed {
            break;
        }
        if report_offset == report_buf.len() {
            report_buf.clear();
            report_offset = 0;
        } else if report_offset > 8192 {
            report_buf.drain(..report_offset);
            report_offset = 0;
        }
        thread::sleep(WORKER_POLL);
    }
    if let Some(control) = &control {
        let _ = control.set_target_pages(0);
    }
    unsafe {
        libc::close(fd);
    }
}

// ---------------------------------------------------------------------------
// Helper-side automatic watcher
// ---------------------------------------------------------------------------

pub(crate) struct AutoWatcher {
    launch_id: String,
    launch_numeric: u64,
    host_uid: u32,
    host_boot_id: String,
    task_dir: PathBuf,
    exec_socket: PathBuf,
    coord: Option<Arc<CoordStore>>,
    status: BalloonStatus,
    last_status_key: Option<(BalloonState, Option<FallbackReason>, u64, u64, u64)>,
    helper_fd: OwnedFd,
    worker_fd: RawFd,
    worker_send: Vec<u8>,
    worker_recv: Vec<u8>,
    worker_report: Option<WorkerReport>,
    worker_closed: bool,
    worker_hello_deferred: bool,
    health_tracker: Option<GuestHealthTracker>,
    health_request_seq: u64,
    last_health_request: Option<HealthRequest>,
    last_health_metrics: Option<super::health::HealthMetrics>,
    registered: bool,
    identity: Option<MemberIdentity>,
    reserve_override_mib: Option<u64>,
    sequence: u64,
    active_grant: Option<DeliveredGrant>,
    clearing: Option<ClearCause>,
    clear_reason: Option<ClearReason>,
    lockout: bool,
    last_vmm_swap: Option<(u32, u64, u64, u64)>, // pid, start, swap_bytes, now_ms
    last_worker_error: Option<String>,
    last_guest_health: Option<GuestHealth>,
    last_health_received_ms: Option<u64>,
    recovery_started_at_ms: Option<u64>,
    recovery_previous_workload: Option<u64>,
    clear_fallback: Option<FallbackReason>,
    status_failed: bool,
    worker_overflow: bool,
    deferred_cache_attempted: bool,
    deferred_cache_replied: bool,
    #[cfg(feature = "balloon-diagnostic")]
    diagnostic: Option<DiagnosticRuntime>,
    #[cfg(feature = "balloon-diagnostic")]
    auto_has_inflated: bool,
    #[cfg(feature = "balloon-diagnostic")]
    auto_target_completed: bool,
    #[cfg(feature = "balloon-diagnostic")]
    auto_probe_done: bool,
    #[cfg(feature = "balloon-diagnostic")]
    auto_probe_request_id: u64,
    #[cfg(feature = "balloon-diagnostic")]
    auto_clear_return_epoch_before: u64,
}

#[cfg(feature = "balloon-diagnostic")]
struct DiagnosticRuntime {
    _fd: OwnedFd,
    io: super::diagnostic::DiagnosticSocketIo,
    session: Option<super::diagnostic::DiagnosticSession>,
    worker_sequence: u64,
    last_inflate: u64,
    last_actual: u64,
    last_target_sent: u64,
    previous_progress: u64,
    initial_heartbeat_sent: bool,
    driver_closed: bool,
    clear_sent: bool,
    last_health_query_ms: u64,
    clear_return_epoch: u64,
    clear_return_pages: Vec<u32>,
    clear_return_ambiguous: bool,
    clear_return_expected_epoch: Option<u64>,
    probe_pending: bool,
    probe_done: bool,
    probe_request_id: u64,
    probe_clear_at_ms: Option<u64>,
    target_completed: bool,
}

#[cfg(feature = "balloon-diagnostic")]
fn worker_clear_reason(
    reason: &super::diagnostic::DiagnosticClearReason,
) -> super::worker::WorkerClearReason {
    use super::diagnostic::DiagnosticClearReason as D;
    use super::worker::WorkerClearReason as W;
    match reason {
        D::HelperClear => W::HelperClear,
        D::DriverDisconnect | D::HelperLost | D::DriverLost => W::PermissionExpired,
        D::CompletionTimeout => W::CompletionTimeout,
        D::HoldComplete | D::WorkerClear => W::HoldExpired,
        D::GuestDistress => W::GuestDistress,
        D::DeviceError | D::ProtocolError => W::DeviceError,
    }
}

fn safe_headroom_for(metrics: Option<&super::health::HealthMetrics>) -> u64 {
    let Some(metrics) = metrics else {
        return 0;
    };
    if !metrics.fresh || !metrics.healthy || metrics.healthy_streak < 3 {
        return 0;
    }
    let projected = metrics.projected_available_bytes;
    if projected <= metrics.admission_limit_bytes || projected <= metrics.clear_limit_bytes {
        return 0;
    }
    let admission_room = projected - metrics.admission_limit_bytes;
    let clear_room = projected - metrics.clear_limit_bytes - 1;
    admission_room.min(clear_room) / PAGE_SIZE_BYTES * PAGE_SIZE_BYTES
}

fn recovery_evidence_from(
    report: &WorkerReport,
    guest: &GuestHealth,
    previous_workload_progress: u64,
    clear_at_ms: u64,
    now_ms: u64,
    fresh_health: bool,
) -> RecoveryEvidence {
    RecoveryEvidence {
        target_pages: report.target_pages,
        actual_pages: report.actual_pages,
        outstanding_pages: report.outstanding_pages,
        guest_nr_balloon_pages: guest.balloon.nr_balloon_pages,
        device_outstanding_pages: report.outstanding_pages,
        device_inflate_completed_pages: report.inflate_completed_pages,
        guest_inflate_pages: guest.balloon.inflate_pages,
        device_deflate_completed_pages: report.deflate_completed_pages,
        guest_deflate_pages: guest.balloon.deflate_pages,
        device_migration_pages: report.migration_pages,
        guest_migration_pages: guest.balloon.migrate_pages,
        fresh_health,
        workload_progress_counter: guest.workload_progress,
        previous_workload_progress_counter: previous_workload_progress,
        clear_at_ms,
        now_ms,
    }
}

#[cfg(feature = "balloon-diagnostic")]
fn message_authority_id(message: &super::diagnostic::DiagnosticMessage) -> u64 {
    use super::diagnostic::DiagnosticMessage as M;
    match message {
        M::DriverHeartbeat { authority_id, .. }
        | M::HelperHeartbeat { authority_id, .. }
        | M::SetTarget { authority_id, .. }
        | M::Clear { authority_id, .. }
        | M::Disconnect { authority_id, .. } => *authority_id,
    }
}

impl AutoWatcher {
    pub(crate) fn new(target: AutoTarget, worker_pid: Option<i32>) -> Self {
        #[cfg(feature = "balloon-diagnostic")]
        let diagnostic = target.diagnostic_fd.map(|fd| {
            let raw = fd.as_raw_fd();
            DiagnosticRuntime {
                _fd: fd,
                io: super::diagnostic::DiagnosticSocketIo::new(raw),
                session: None,
                worker_sequence: 0,
                last_inflate: 0,
                last_actual: 0,
                last_target_sent: 0,
                previous_progress: 0,
                initial_heartbeat_sent: false,
                driver_closed: false,
                clear_sent: false,
                last_health_query_ms: 0,
                clear_return_epoch: 0,
                clear_return_pages: Vec::new(),
                clear_return_ambiguous: false,
                clear_return_expected_epoch: None,
                probe_pending: false,
                probe_done: false,
                probe_request_id: 0,
                probe_clear_at_ms: None,
                target_completed: false,
            }
        });
        let read_boot = read_boot_id();
        let coord_path = CoordStore::default_dir(target.host_uid);
        let coord = match (target.coord_fd, read_boot.as_deref()) {
            (Some(fd), Some(boot_id)) => {
                match CoordStore::open_pinned(&coord_path, fd, target.host_uid, boot_id) {
                    Ok(store) => Some(Arc::new(store)),
                    Err(err) => {
                        tracing::warn!("balloon coordination unavailable: {err}");
                        None
                    }
                }
            }
            (Some(_), None) => {
                tracing::warn!("balloon coordination unavailable: host boot id unreadable");
                None
            }
            (None, _) => None,
        };
        let host_boot_id = read_boot.unwrap_or_default();
        #[cfg(feature = "balloon-diagnostic")]
        let diagnostic_active = diagnostic.is_some();
        #[cfg(not(feature = "balloon-diagnostic"))]
        let diagnostic_active = false;
        let initial_state = if coord.is_some() || diagnostic_active {
            BalloonState::Waiting
        } else {
            BalloonState::Fallback
        };
        let initial_reason = if coord.is_some() || diagnostic_active {
            None
        } else {
            Some(FallbackReason::UnavailableCoordination)
        };
        let status = BalloonStatus::new(&target.launch_id, BalloonMode::Auto)
            .with_state(initial_state)
            .with_reason(initial_reason);
        let helper_fd = target.helper_fd;
        let worker_fd = helper_fd.as_raw_fd();
        let _ = set_nonblocking(worker_fd);
        let _ = worker_pid;
        Self {
            launch_id: target.launch_id,
            launch_numeric: target.launch_numeric,
            host_uid: target.host_uid,
            host_boot_id,
            task_dir: target.task_dir,
            exec_socket: target.exec_socket,
            coord,
            status,
            last_status_key: None,
            helper_fd,
            worker_fd,
            worker_send: Vec::new(),
            worker_recv: Vec::new(),
            worker_report: None,
            worker_closed: false,
            worker_hello_deferred: true,
            health_tracker: None,
            health_request_seq: 0,
            last_health_request: None,
            last_health_metrics: None,
            registered: false,
            identity: None,
            reserve_override_mib: reserve_override_mib_from_env(),
            sequence: 0,
            active_grant: None,
            clearing: None,
            clear_reason: None,
            lockout: false,
            last_vmm_swap: None,
            last_worker_error: None,
            last_guest_health: None,
            last_health_received_ms: None,
            recovery_started_at_ms: None,
            recovery_previous_workload: None,
            clear_fallback: None,
            status_failed: false,
            worker_overflow: false,
            deferred_cache_attempted: false,
            deferred_cache_replied: false,
            #[cfg(feature = "balloon-diagnostic")]
            diagnostic,
            #[cfg(feature = "balloon-diagnostic")]
            auto_has_inflated: false,
            #[cfg(feature = "balloon-diagnostic")]
            auto_target_completed: false,
            #[cfg(feature = "balloon-diagnostic")]
            auto_probe_done: false,
            #[cfg(feature = "balloon-diagnostic")]
            auto_probe_request_id: 0,
            #[cfg(feature = "balloon-diagnostic")]
            auto_clear_return_epoch_before: 0,
        }
    }

    pub(crate) fn diagnostic_tick_interval(&self) -> Option<std::time::Duration> {
        #[cfg(feature = "balloon-diagnostic")]
        if self.diagnostic.is_some() {
            return Some(std::time::Duration::from_millis(100));
        }
        let _ = self;
        None
    }

    fn publish_status(&mut self) {
        let key = (
            self.status.state,
            self.status.reason,
            self.status.target_bytes,
            self.status.actual_bytes,
            self.status.retired_bytes,
        );
        if self.last_status_key == Some(key) || self.status_failed {
            return;
        }
        self.status.updated_unix_ms = unix_ms();
        match super::write_status_for_uid(&self.task_dir, &self.status, self.host_uid) {
            Ok(_) => {
                self.last_status_key = Some(key);
                tracing::debug!(
                    state = ?self.status.state,
                    reason = ?self.status.reason,
                    target_bytes = self.status.target_bytes,
                    actual_bytes = self.status.actual_bytes,
                    retired_bytes = self.status.retired_bytes,
                    "balloon status changed"
                );
            }
            Err(err) => {
                self.status_failed = true;
                tracing::warn!(
                    task_dir = %self.task_dir.display(),
                    "balloon status publication failed: {err:#}; clearing and falling back to cache reclaim"
                );
                self.note_clear_reason(ClearReason::SharedRecordUnsafe);
            }
        }
    }

    fn set_status(&mut self, state: BalloonState, reason: Option<FallbackReason>) {
        self.status.state = state;
        self.status.reason = reason;
        self.publish_status();
    }

    fn send_message(&mut self, message: ControlMessage) {
        if self.worker_closed || self.worker_overflow {
            return;
        }
        if let Ok(frame) = super::worker::encode_message(&message) {
            if self.worker_send.len().saturating_add(frame.len())
                > super::worker::MAX_QUEUED_WRITE_BYTES
            {
                self.worker_overflow = true;
                self.worker_closed = true;
                self.worker_send.clear();
                return;
            }
            self.worker_send.extend_from_slice(&frame);
        }
        self.flush_worker();
    }

    fn flush_worker(&mut self) {
        let mut offset = 0usize;
        while offset < self.worker_send.len() && !self.worker_closed {
            let remaining = &self.worker_send[offset..];
            let rc = unsafe {
                libc::write(
                    self.worker_fd,
                    remaining.as_ptr() as *const libc::c_void,
                    remaining.len(),
                )
            };
            if rc < 0 {
                match std::io::Error::last_os_error().raw_os_error() {
                    Some(libc::EAGAIN) | Some(libc::EINTR) => break,
                    Some(libc::EPIPE) | Some(libc::ECONNRESET) => {
                        self.worker_closed = true;
                        break;
                    }
                    _ => {
                        self.worker_closed = true;
                        break;
                    }
                }
            } else if rc == 0 {
                self.worker_closed = true;
                break;
            } else {
                offset += rc as usize;
            }
        }
        if offset > 0 {
            self.worker_send.drain(..offset);
        }
    }

    fn poll_worker(&mut self) {
        if self.worker_closed {
            return;
        }
        let mut buf = [0u8; 1024];
        loop {
            let rc = unsafe {
                libc::read(
                    self.worker_fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if rc < 0 {
                match std::io::Error::last_os_error().raw_os_error() {
                    Some(libc::EAGAIN) | Some(libc::EINTR) => break,
                    Some(libc::ECONNRESET) => {
                        self.worker_closed = true;
                        break;
                    }
                    _ => break,
                }
            } else if rc == 0 {
                self.worker_closed = true;
                break;
            } else {
                self.worker_recv.extend_from_slice(&buf[..rc as usize]);
                while let Some(pos) = self.worker_recv.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = self.worker_recv.drain(..=pos).collect();
                    if line.len() > super::worker::MAX_QUEUED_WRITE_BYTES {
                        self.worker_overflow = true;
                        self.worker_closed = true;
                        self.worker_recv.clear();
                        break;
                    }
                    if let Ok(mut report) =
                        serde_json::from_slice::<WorkerReport>(&line[..line.len() - 1])
                    {
                        if report.clear_return_epoch == 0
                            && let Some(previous) = &self.worker_report
                        {
                            report.clear_return_epoch = previous.clear_return_epoch;
                            report.clear_return_pages = previous.clear_return_pages.clone();
                            report.clear_return_ambiguous = previous.clear_return_ambiguous;
                        }
                        self.worker_report = Some(report);
                        self.worker_hello_deferred = false;
                    }
                }
                if self.worker_overflow
                    || self.worker_recv.len() > super::worker::MAX_QUEUED_WRITE_BYTES
                {
                    self.worker_recv.clear();
                    self.worker_overflow = true;
                    self.worker_closed = true;
                    break;
                }
            }
        }
        // Worker status also catches a closed worker channel.
        if self.worker_closed && self.worker_report.is_none() {
            self.last_worker_error = Some("balloon worker control closed".to_owned());
        }
    }

    pub(crate) fn note_cache_result(&mut self, attempted: bool, replied: bool, now_ms: u64) {
        if !attempted && !replied {
            return;
        }
        let Some(store) = self.coord.as_ref().map(Arc::clone) else {
            return;
        };
        if !self.registered {
            self.deferred_cache_attempted |= attempted;
            self.deferred_cache_replied |= replied;
            return;
        }
        if attempted && let Err(err) = store.invalidate_cache_reply(&self.launch_id, now_ms) {
            tracing::debug!("balloon cache invalidation failed: {err}");
            self.note_clear_reason(ClearReason::SharedRecordUnsafe);
        }
        if replied && let Err(err) = store.record_cache_reply(&self.launch_id, now_ms) {
            tracing::debug!("balloon cache reply registration failed: {err}");
            self.note_clear_reason(ClearReason::SharedRecordUnsafe);
        }
    }

    #[cfg(feature = "balloon-diagnostic")]
    fn send_diag_helper_heartbeat(&mut self, diag: &mut DiagnosticRuntime, now_ms: u64) {
        let Some(session) = diag.session.as_mut() else {
            return;
        };
        let authority = session.authority().clone();
        let sequence = session.last_sequence().saturating_add(1);
        let message = super::diagnostic::DiagnosticMessage::HelperHeartbeat {
            sequence,
            authority_id: authority.authority_id,
            launch_id: authority.launch_id,
            guest_boot_id: authority.guest_boot_id,
            device_generation: authority.device_generation,
            now_ms,
        };
        if session.apply_message(&message, now_ms).is_ok() {
            let _ = diag.io.queue(&message);
            let _ = diag.io.flush();
        }
    }

    #[cfg(feature = "balloon-diagnostic")]
    fn update_diagnostic_status(&mut self, now_ms: u64) {
        let Some(diag) = self.diagnostic.as_ref() else {
            return;
        };
        let Some(session) = diag.session.as_ref() else {
            self.status.state = BalloonState::Waiting;
            self.status.reason = None;
            self.status.target_bytes = 0;
            self.status.actual_bytes = 0;
            self.status.retired_bytes = 0;
            self.status.updated_unix_ms = unix_ms();
            let key = (
                self.status.state,
                self.status.reason,
                self.status.target_bytes,
                self.status.actual_bytes,
                self.status.retired_bytes,
            );
            if self.last_status_key != Some(key) && !self.status_failed {
                match super::write_status_for_uid(&self.task_dir, &self.status, self.host_uid) {
                    Ok(_) => self.last_status_key = Some(key),
                    Err(_err) => self.status_failed = true,
                }
            }
            return;
        };
        let target_pages = session.target_pages();
        let target_bytes = target_pages.saturating_mul(PAGE_SIZE_BYTES);
        let actual_bytes = session.actual_pages().saturating_mul(PAGE_SIZE_BYTES);
        self.status.target_bytes = target_bytes;
        self.status.actual_bytes = actual_bytes;
        self.status.retired_bytes = 0;
        self.status.state = if target_pages != 0 {
            BalloonState::Active
        } else if session.cleared_at_ms().is_some() {
            BalloonState::Clearing
        } else {
            BalloonState::Waiting
        };
        self.status.reason = None;
        self.status.updated_unix_ms = unix_ms();
        let _ = now_ms;
        let key = (
            self.status.state,
            self.status.reason,
            self.status.target_bytes,
            self.status.actual_bytes,
            self.status.retired_bytes,
        );
        if self.last_status_key == Some(key) || self.status_failed {
            return;
        }
        match super::write_status_for_uid(&self.task_dir, &self.status, self.host_uid) {
            Ok(_) => self.last_status_key = Some(key),
            Err(err) => {
                self.status_failed = true;
                tracing::warn!("balloon diagnostic status failed: {err:#}");
            }
        }
    }

    #[cfg(feature = "balloon-diagnostic")]
    fn on_diagnostic_tick(&mut self, now_ms: u64) {
        let Some(mut diag) = self.diagnostic.take() else {
            return;
        };
        let now_ms = now_ms.max(monotonic_ms());
        if now_ms.saturating_sub(diag.last_health_query_ms) >= 1000 {
            diag.last_health_query_ms = now_ms;
            let _ = self.query_health(now_ms);
        }
        // Build the session once the worker report and guest boot identity exist.
        if diag.session.is_none() {
            let boot = self
                .health_tracker
                .as_ref()
                .map(|tracker| tracker.guest_boot_id().to_owned())
                .unwrap_or_default();
            let ready = self.worker_report.as_ref().is_some_and(|report| {
                report.eligible
                    && report.active
                    && (report.acked_features & REQUIRED_BALLOON_FEATURES)
                        == REQUIRED_BALLOON_FEATURES
            });
            if !boot.is_empty() && ready {
                let report = self.worker_report.as_ref().expect("worker report");
                let authority = super::diagnostic::DiagnosticAuthority {
                    authority_id: self.launch_numeric,
                    launch_id: self.launch_id.clone(),
                    guest_boot_id: boot,
                    device_generation: report.generation,
                };
                match super::diagnostic::DiagnosticSession::new(authority) {
                    Ok(session) => {
                        tracing::debug!("balloon diagnostic session ready");
                        diag.last_inflate = report.inflate_completed_pages;
                        diag.last_actual = report.actual_pages;
                        diag.session = Some(session);
                    }
                    Err(err) => {
                        tracing::debug!("balloon diagnostic session refused: {err}");
                    }
                }
            }
        }
        if diag.session.is_none() {
            tracing::debug!(
                health_seen = self.health_tracker.is_some(),
                boot_present = self
                    .health_tracker
                    .as_ref()
                    .is_some_and(|t| !t.guest_boot_id().is_empty()),
                worker_report = self.worker_report.is_some(),
                worker_eligible = self.worker_report.as_ref().is_some_and(|r| r.eligible),
                worker_active = self.worker_report.as_ref().is_some_and(|r| r.active),
                worker_generation = self.worker_report.as_ref().map(|r| r.generation),
                worker_features = self.worker_report.as_ref().map(|r| r.acked_features),
                worker_error = self.last_worker_error.as_deref(),
                "balloon diagnostic waiting for session readiness"
            );
            self.diagnostic = Some(diag);
            self.update_diagnostic_status(now_ms);
            return;
        }
        // Propagate device progress into the diagnostic state.
        if let Some(report) = self.worker_report.clone() {
            if report.clear_return_epoch != 0
                && report.clear_return_epoch != diag.clear_return_epoch
            {
                diag.clear_return_epoch = report.clear_return_epoch;
                diag.clear_return_pages = report.clear_return_pages.clone();
                diag.clear_return_ambiguous = report.clear_return_ambiguous;
            }
            let session = diag.session.as_mut().expect("session");
            let delta_inflate = report
                .inflate_completed_pages
                .saturating_sub(diag.last_inflate);
            if delta_inflate > 0 && session.target_pages() != 0 {
                let _ = session.note_inflate_complete(delta_inflate, now_ms);
                diag.last_inflate = report.inflate_completed_pages;
            }
            if report.actual_pages != diag.last_actual {
                let _ = session.note_actual(report.actual_pages, now_ms);
                diag.last_actual = report.actual_pages;
            }
            session.note_outstanding(report.outstanding_pages);
        }
        // Read driver messages without blocking.
        if !diag.driver_closed {
            loop {
                match diag.io.poll() {
                    Ok(super::diagnostic::DiagnosticReadOutcome::Message(message)) => {
                        let authorization_id = message_authority_id(&message);
                        tracing::debug!(?message, "balloon diagnostic driver message");
                        let result = diag
                            .session
                            .as_mut()
                            .expect("session")
                            .apply_message(&message, now_ms);
                        match result {
                            Ok(_tick) => {
                                match &message {
                                    super::diagnostic::DiagnosticMessage::SetTarget {
                                        target_pages,
                                        ..
                                    } => {
                                        let session = diag.session.as_mut().expect("session");
                                        if *target_pages == 0 {
                                            diag.probe_pending = true;
                                            diag.probe_done = false;
                                            diag.probe_clear_at_ms = Some(now_ms);
                                            diag.previous_progress = self
                                                .last_guest_health
                                                .as_ref()
                                                .map(|h| h.workload_progress)
                                                .unwrap_or(0);
                                            self.send_diag_worker_clear(&mut diag, now_ms);
                                            diag.clear_return_expected_epoch = diag
                                                .target_completed
                                                .then(|| diag.clear_return_epoch.wrapping_add(1));
                                            if !diag.target_completed {
                                                diag.clear_return_pages.clear();
                                                diag.clear_return_ambiguous = false;
                                            }
                                        } else if let Some(grant) = session.active_grant() {
                                            let authority = session.authority().clone();
                                            diag.worker_sequence =
                                                diag.worker_sequence.saturating_add(1);
                                            let accepted_at_ms = now_ms;
                                            let msg = super::worker::ControlMessage::SetTarget {
                                                sequence: diag.worker_sequence,
                                                launch_id: authority.launch_id,
                                                device_generation: authority.device_generation,
                                                grant_id: grant,
                                                target_pages: *target_pages,
                                                accepted_at_ms,
                                                completion_deadline_ms: accepted_at_ms
                                                    + super::COMPLETION_DEADLINE_MS,
                                                hold_deadline_ms: accepted_at_ms
                                                    + super::DIAGNOSTIC_WORKER_CLEAR_MS,
                                                permission_expires_at_ms: accepted_at_ms
                                                    + super::DIAGNOSTIC_LIVENESS_WINDOW_MS,
                                            };
                                            diag.last_target_sent = *target_pages;
                                            diag.clear_sent = false;
                                            diag.target_completed = false;
                                            diag.probe_pending = false;
                                            diag.probe_done = false;
                                            diag.clear_return_expected_epoch = None;
                                            diag.previous_progress = self
                                                .last_guest_health
                                                .as_ref()
                                                .map(|h| h.workload_progress)
                                                .unwrap_or(0);
                                            self.send_message(msg);
                                        }
                                    }
                                    super::diagnostic::DiagnosticMessage::Clear { .. } => {
                                        diag.probe_pending = true;
                                        diag.probe_done = false;
                                        diag.probe_clear_at_ms = Some(now_ms);
                                        diag.previous_progress = self
                                            .last_guest_health
                                            .as_ref()
                                            .map(|h| h.workload_progress)
                                            .unwrap_or(0);
                                        self.send_diag_worker_clear(&mut diag, now_ms);
                                        diag.clear_return_expected_epoch = diag
                                            .target_completed
                                            .then(|| diag.clear_return_epoch.wrapping_add(1));
                                        if !diag.target_completed {
                                            diag.clear_return_pages.clear();
                                            diag.clear_return_ambiguous = false;
                                        }
                                    }
                                    super::diagnostic::DiagnosticMessage::DriverHeartbeat {
                                        ..
                                    } if diag
                                        .session
                                        .as_ref()
                                        .is_some_and(|s| s.target_pages() != 0) =>
                                    {
                                        self.send_diag_permission_refresh(&mut diag, now_ms);
                                    }
                                    _ => {}
                                }
                                self.send_diag_helper_heartbeat(&mut diag, now_ms);
                            }
                            Err(err) => {
                                tracing::debug!("balloon diagnostic message refused: {err}");
                            }
                        }
                        let _ = authorization_id;
                    }
                    Ok(super::diagnostic::DiagnosticReadOutcome::WouldBlock) => break,
                    Ok(super::diagnostic::DiagnosticReadOutcome::Closed) => {
                        diag.driver_closed = true;
                        let (sequence, authority) = {
                            let session = diag.session.as_ref().expect("session");
                            (
                                session.last_sequence().saturating_add(1),
                                session.authority().clone(),
                            )
                        };
                        let disconnect = super::diagnostic::DiagnosticMessage::Disconnect {
                            sequence,
                            request_id: 0,
                            authority_id: authority.authority_id,
                            launch_id: authority.launch_id,
                            guest_boot_id: authority.guest_boot_id,
                            device_generation: authority.device_generation,
                        };
                        let _ = diag
                            .session
                            .as_mut()
                            .expect("session")
                            .apply_message(&disconnect, now_ms);
                        self.send_diag_worker_clear(&mut diag, now_ms);
                        break;
                    }
                    Err(err) => {
                        tracing::debug!("balloon diagnostic socket read failed: {err}");
                        break;
                    }
                }
            }
        }
        if !diag.initial_heartbeat_sent && diag.session.is_some() {
            diag.initial_heartbeat_sent = true;
            self.send_diag_helper_heartbeat(&mut diag, now_ms);
        }
        // Deadlines, hold completion and recovery.
        let tick = diag.session.as_mut().expect("session").tick(now_ms);
        if tick.in_hold {
            diag.target_completed = true;
        }
        if tick.clear_requested && !diag.clear_sent {
            diag.probe_pending = true;
            diag.probe_done = false;
            diag.probe_clear_at_ms.get_or_insert(now_ms);
            diag.previous_progress = self
                .last_guest_health
                .as_ref()
                .map(|h| h.workload_progress)
                .unwrap_or(0);
            self.send_diag_worker_clear(&mut diag, now_ms);
            diag.clear_return_expected_epoch = diag
                .target_completed
                .then(|| diag.clear_return_epoch.wrapping_add(1));
            if !diag.target_completed {
                diag.clear_return_pages.clear();
                diag.clear_return_ambiguous = false;
            }
        }
        if let Some(reason) = diag.session.as_mut().expect("session").take_clear_request() {
            tracing::debug!(?reason, "balloon diagnostic clear requested");
        }
        #[cfg(feature = "balloon-diagnostic")]
        if diag.probe_pending && !diag.probe_done {
            let session = diag.session.as_ref().expect("session");
            let clear_at = session.cleared_at_ms();
            let target_zero = session.target_pages() == 0 && clear_at.is_some();
            let expected_ready = if diag.target_completed {
                diag.clear_return_expected_epoch
                    .is_some_and(|epoch| diag.clear_return_epoch >= epoch)
            } else {
                true
            };
            let report_ok = self.worker_report.as_ref().is_some_and(|report| {
                report.target_pages == 0
                    && report.actual_pages == 0
                    && report.outstanding_pages == 0
                    && report.generation == session.authority().device_generation
            });
            let counters_ok = match (&self.worker_report, &self.last_guest_health) {
                (Some(report), Some(guest)) => {
                    guest.balloon.nr_balloon_pages == 0
                        && report.inflate_completed_pages == guest.balloon.inflate_pages
                        && report.deflate_completed_pages == guest.balloon.deflate_pages
                        && report.migration_pages == guest.balloon.migrate_pages
                }
                _ => false,
            };
            let fresh_health = self
                .last_health_received_ms
                .is_some_and(|at| now_ms.saturating_sub(at) <= super::HEALTH_REPLY_EXPIRY_MS);
            if target_zero && expected_ready && report_ok && counters_ok && fresh_health {
                diag.probe_done = true;
                diag.probe_request_id = diag.probe_request_id.saturating_add(1);
                let request_id = diag.probe_request_id;
                let authority = session.authority().clone();
                let expected = if diag.target_completed {
                    diag.clear_return_pages.clone()
                } else {
                    Vec::new()
                };
                let elapsed_ok = clear_at
                    .is_some_and(|at| now_ms.saturating_sub(at) <= super::DIAGNOSTIC_RECOVERY_MS);
                let probe_result = query_guest_reuse_probe(
                    &self.exec_socket,
                    self.launch_numeric,
                    request_id,
                    authority.device_generation,
                    &expected,
                );
                let probe_ok = probe_result.is_ok();
                let mut probe_matched = 0u64;
                let mut probe_alloc = 0u64;
                let verdict = match probe_result {
                    Ok(report) => {
                        probe_matched = report.matched_returned_pages;
                        probe_alloc = report.allocation_bytes;
                        let identity_ok = report.launch_id == self.launch_numeric
                            && report.request_id == request_id
                            && report.device_generation == authority.device_generation
                            && report.boot_id == authority.guest_boot_id;
                        let observation = super::diagnostic::ReuseProbeObservation {
                            allocation_bytes: report.allocation_bytes,
                            capacity_restored_within_60s: elapsed_ok,
                            safe_headroom_present: report.safe_headroom_present,
                            safety_breach: report.safety_breach,
                            data_mismatch: report.data_mismatch,
                            access_missing: report.access_missing,
                            generation_matches: identity_ok,
                            ambiguous_ownership: diag.clear_return_ambiguous,
                            excluded_pages_only: false,
                            stable_returned_frame_matched: report.stable_present_matched
                                && report.matched_returned_pages > 0
                                && !expected.is_empty(),
                            write_readback_matched: report.write_readback_matched,
                            target_completed: diag.target_completed,
                            recovery_verified: counters_ok && elapsed_ok,
                        };
                        super::diagnostic::evaluate_reuse_probe(&observation)
                    }
                    Err(err) => {
                        tracing::debug!("balloon reuse probe query failed: {err:#}");
                        super::diagnostic::ReuseProbeVerdict::Inconclusive(
                            super::diagnostic::ProbeInconclusive::AccessMissing,
                        )
                    }
                };
                self.status.probe_verdict = Some(format!("{verdict:?}"));
                self.status.probe_matched_pages = probe_matched;
                self.status.probe_allocation_bytes = if probe_ok { probe_alloc } else { 0 };
                self.last_status_key = None;
                tracing::debug!(
                    verdict = ?verdict,
                    "balloon diagnostic reuse probe completed"
                );
            }
        }
        let session = diag.session.as_ref().expect("session");
        if session.clearing()
            && !session.recovery_verified()
            && session.target_pages() == 0
            && let Some(clear_at) = session.cleared_at_ms()
        {
            let fresh = self
                .last_health_received_ms
                .is_some_and(|at| now_ms.saturating_sub(at) <= super::HEALTH_REPLY_EXPIRY_MS);
            if let (Some(report), Some(guest)) = (&self.worker_report, &self.last_guest_health) {
                let evidence = super::health::RecoveryEvidence {
                    target_pages: report.target_pages,
                    actual_pages: report.actual_pages,
                    outstanding_pages: report.outstanding_pages,
                    guest_nr_balloon_pages: guest.balloon.nr_balloon_pages,
                    device_outstanding_pages: report.outstanding_pages,
                    device_inflate_completed_pages: report.inflate_completed_pages,
                    guest_inflate_pages: guest.balloon.inflate_pages,
                    device_deflate_completed_pages: report.deflate_completed_pages,
                    guest_deflate_pages: guest.balloon.deflate_pages,
                    device_migration_pages: report.migration_pages,
                    guest_migration_pages: guest.balloon.migrate_pages,
                    fresh_health: fresh,
                    workload_progress_counter: guest.workload_progress,
                    previous_workload_progress_counter: diag.previous_progress,
                    clear_at_ms: clear_at,
                    now_ms,
                };
                let verified = diag
                    .session
                    .as_mut()
                    .expect("session")
                    .verify_recovery(&evidence);
                if verified.is_ok() {
                    diag.previous_progress = guest.workload_progress;
                    tracing::debug!("balloon diagnostic recovery verified");
                }
            }
        }
        self.diagnostic = Some(diag);
        self.update_diagnostic_status(now_ms);
    }

    #[cfg(feature = "balloon-diagnostic")]
    fn send_diag_worker_clear(&mut self, diag: &mut DiagnosticRuntime, now_ms: u64) {
        if diag.clear_sent {
            return;
        }
        let Some(session) = diag.session.as_mut() else {
            return;
        };
        let authority = session.authority().clone();
        let grant = session.active_grant();
        let reason = session
            .take_clear_request()
            .map(|r| worker_clear_reason(&r))
            .unwrap_or(super::worker::WorkerClearReason::HelperClear);
        diag.worker_sequence = diag.worker_sequence.saturating_add(1);
        let message = super::worker::ControlMessage::Clear {
            sequence: diag.worker_sequence,
            launch_id: authority.launch_id,
            device_generation: authority.device_generation,
            grant_id: grant,
            reason,
        };
        diag.clear_sent = true;
        self.send_message(message);
        let _ = now_ms;
    }

    #[cfg(feature = "balloon-diagnostic")]
    fn send_diag_permission_refresh(&mut self, diag: &mut DiagnosticRuntime, now_ms: u64) {
        let Some(session) = diag.session.as_mut() else {
            return;
        };
        let authority = session.authority().clone();
        diag.worker_sequence = diag.worker_sequence.saturating_add(1);
        let message = super::worker::ControlMessage::UpdatePermission {
            sequence: diag.worker_sequence,
            launch_id: authority.launch_id,
            device_generation: authority.device_generation,
            permission_expires_at_ms: now_ms + super::DIAGNOSTIC_LIVENESS_WINDOW_MS,
        };
        self.send_message(message);
    }

    fn query_health(&mut self, now_ms: u64) -> u64 {
        let mut current = monotonic_ms().max(now_ms);
        if !discover_health_marker(&self.task_dir) {
            let clear_reason = self.health_tracker.as_mut().and_then(|tracker| {
                let tick = tracker.tick(current);
                tick.needs_clear
                    .then(|| tracker.clear_reason().unwrap_or(ClearReason::StaleEvidence))
            });
            if let Some(reason) = clear_reason {
                self.note_clear_reason(reason);
            } else if self.health_tracker.is_none() {
                self.status.reason = Some(FallbackReason::MissingGuestProtection);
                self.publish_status();
            }
            return current;
        }
        self.health_request_seq = self.health_request_seq.saturating_add(1);
        let request_id = self.health_request_seq;
        let started_at_ms = monotonic_ms().max(current);
        let request = HealthRequest {
            launch_id: self.launch_id.clone(),
            guest_boot_id: self
                .health_tracker
                .as_ref()
                .map(|t| t.guest_boot_id().to_owned())
                .unwrap_or_default(),
            request_id,
            started_at_ms,
        };
        let result = query_guest_health(&self.exec_socket, self.launch_numeric, request_id);
        let received = monotonic_ms().max(started_at_ms);
        current = received;
        let mut new_metrics = None;
        let mut new_sample = None;
        let mut new_request = None;
        match result {
            Ok(report) => {
                if report.launch_id != self.launch_numeric || report.request_id != request_id {
                    if let Some(tracker) = &mut self.health_tracker {
                        tracker.mark_invalid_health();
                    }
                    tracing::debug!("balloon guest health identity mismatch");
                } else {
                    if self.health_tracker.is_none() {
                        self.health_tracker = Some(
                            GuestHealthTracker::new(self.launch_id.clone(), report.boot_id.clone())
                                .with_measured_mem_total(report.mem_total_bytes),
                        );
                    }
                    let mut mapped = map_health_report(&self.launch_id, &report);
                    let previous_deflate = self
                        .last_guest_health
                        .as_ref()
                        .map(|health| health.balloon.deflate_pages);
                    let previous_emergency = self
                        .last_guest_health
                        .as_ref()
                        .map(|health| health.emergency_deflations)
                        .unwrap_or(0);
                    let mut emergency = previous_emergency;
                    if previous_deflate.is_some_and(|prev| mapped.balloon.deflate_pages > prev)
                        && self.active_grant.is_some()
                        && self.clearing.is_none()
                    {
                        emergency = emergency.saturating_add(1);
                    }
                    mapped.emergency_deflations = emergency;
                    let mut effective_request = request.clone();
                    effective_request.guest_boot_id = report.boot_id.clone();
                    let unconfirmed = self
                        .status
                        .target_bytes
                        .saturating_sub(self.status.actual_bytes);
                    let outcome = {
                        let tracker = self.health_tracker.as_mut().expect("tracker exists");
                        match tracker.accept_report(
                            &effective_request,
                            &mapped,
                            received,
                            unconfirmed,
                        ) {
                            Ok(metrics) => Some(Ok(metrics)),
                            Err(err) => {
                                tracing::debug!("balloon guest health rejected: {err}");
                                if !tracker.needs_clear() {
                                    tracker.mark_invalid_health();
                                }
                                Some(Err(()))
                            }
                        }
                    };
                    if let Some(Ok(metrics)) = outcome {
                        new_metrics = Some(metrics);
                        new_sample = Some(mapped);
                        new_request = Some(effective_request);
                    }
                }
            }
            Err(err) => {
                tracing::debug!("balloon guest health query failed: {err:#}");
                if let Some(tracker) = &mut self.health_tracker {
                    let _ = tracker.note_missed_reply(request_id, received);
                }
            }
        }
        if let Some(metrics) = new_metrics {
            self.last_health_metrics = Some(metrics);
        }
        if let Some(sample) = new_sample {
            self.last_guest_health = Some(sample);
            self.last_health_received_ms = Some(received);
        }
        if let Some(request) = new_request {
            self.last_health_request = Some(request);
        }
        let clear_reason = self.health_tracker.as_mut().and_then(|tracker| {
            let tick = tracker.tick(received);
            tick.needs_clear
                .then(|| tracker.clear_reason().unwrap_or(ClearReason::StaleEvidence))
        });
        if let Some(reason) = clear_reason {
            self.note_clear_reason(reason);
        }
        current
    }

    fn note_clear_reason(&mut self, reason: ClearReason) {
        let cause = match reason {
            ClearReason::ProjectedAvailability
            | ClearReason::GuestPsi
            | ClearReason::ZramLimit
            | ClearReason::SwapSlots
            | ClearReason::ZramIoFailure
            | ClearReason::ResponderAction
            | ClearReason::ResponderUnavailable
            | ClearReason::KernelOom
            | ClearReason::EmergencyDeflation
            | ClearReason::MissingProtection => ClearCause::GuestDistress,
            ClearReason::FailedTarget | ClearReason::InvalidHealth => ClearCause::FailedTarget,
            ClearReason::ChangedMemTotal
            | ClearReason::PermissionExpired
            | ClearReason::SharedRecordUnsafe
            | ClearReason::IncompatibleSettings
            | ClearReason::MissingHostObservation
            | ClearReason::NormalRelief => ClearCause::LocalSafety,
            _ => ClearCause::LostEvidence,
        };
        if self.clearing.is_none() {
            self.clear_reason = Some(reason);
            self.clearing = Some(cause);
            if matches!(reason, ClearReason::NormalRelief) {
                self.clear_fallback = Some(FallbackReason::Waiting);
            }
        } else if !matches!(cause, ClearCause::LocalSafety)
            && (self.active_grant.is_some()
                || self.status.target_bytes != 0
                || self.worker_report.as_ref().is_some_and(|report| {
                    report.target_pages != 0
                        || report.actual_pages != 0
                        || report.outstanding_pages != 0
                }))
        {
            self.clearing = Some(cause);
            self.clear_reason = Some(reason);
            self.lockout = true;
        }
    }

    fn request_worker_clear(&mut self, reason: WorkerClearReason) {
        self.sequence = self.sequence.saturating_add(1);
        let grant = self.active_grant.as_ref().map(|g| g.grant_id);
        self.send_message(ControlMessage::Clear {
            sequence: self.sequence,
            launch_id: self.launch_id.clone(),
            device_generation: self
                .worker_report
                .as_ref()
                .map(|r| r.generation)
                .unwrap_or(0),
            grant_id: grant,
            reason,
        });
    }

    fn worker_vmm_identity(&self) -> Option<(u32, u64, u64)> {
        if let Some(report) = &self.worker_report
            && report.pid > 0
            && report.start_time > 0
            && process_identity_alive(report.pid, report.start_time)
        {
            return Some((report.pid, report.start_time, report.generation));
        }
        None
    }

    fn ensure_registered(&mut self, now_ms: u64) -> bool {
        if self.registered {
            return true;
        }
        let Some(store) = &self.coord else {
            return false;
        };
        let Some((vmm_pid, vmm_start, generation)) = self.worker_vmm_identity() else {
            return false;
        };
        let identity = MemberIdentity {
            host_boot_id: self.host_boot_id.clone(),
            host_uid: self.host_uid,
            launch_id: self.launch_id.clone(),
            helper_pid: std::process::id(),
            helper_start_time: current_start_time(),
            vmm_pid,
            vmm_start_time: vmm_start,
            device_generation: generation,
        };
        let registration = Registration {
            identity: identity.clone(),
            mode: BalloonMode::Auto,
            reserve_override_mib: self.reserve_override_mib,
        };
        match store.register(registration, now_ms) {
            Ok(_) => {
                self.identity = Some(identity);
                self.registered = true;
                true
            }
            Err(err) => {
                tracing::warn!("balloon registration failed: {err}");
                self.set_status(
                    BalloonState::Fallback,
                    Some(FallbackReason::UnavailableCoordination),
                );
                false
            }
        }
    }

    fn worker_evidence(&mut self, input: &AutoTickInput, now_ms: u64) -> WorkerEvidenceSample {
        let Some((pid, start, _generation)) = self.worker_vmm_identity() else {
            return WorkerEvidenceSample {
                vmm_pid: 0,
                vmm_start_time: 0,
                readable: false,
                net_swap_growth_bytes_per_sec: None,
                cgroup_psi_full_avg10_hundredths: None,
                cgroup_verified_dedicated: false,
            };
        };
        let swap = read_process_swap_bytes(pid);
        let mut net = None;
        if let Some(swap_bytes) = swap {
            if let Some((last_pid, last_start, last_swap, last_ms)) = self.last_vmm_swap
                && last_pid == pid
                && last_start == start
                && now_ms > last_ms
                && swap_bytes >= last_swap
            {
                let delta = swap_bytes - last_swap;
                let elapsed = now_ms - last_ms;
                net = Some(((delta as u128 * 1000) / elapsed as u128).min(u64::MAX as u128) as u64);
            }
            self.last_vmm_swap = Some((pid, start, swap_bytes, now_ms));
        } else {
            // A missing sample breaks continuity; do not later average over a
            // gap that included unreadable intervals.
            self.last_vmm_swap = None;
        }
        let psi = input
            .cgroup_pressure
            .as_deref()
            .filter(|path| verify_cgroup_member(pid, path))
            .and_then(|path| read_cgroup_psi_full(Some(path)));
        WorkerEvidenceSample {
            vmm_pid: pid,
            vmm_start_time: start,
            readable: swap.is_some() || psi.is_some(),
            net_swap_growth_bytes_per_sec: net,
            cgroup_psi_full_avg10_hundredths: psi,
            cgroup_verified_dedicated: psi.is_some(),
        }
    }

    pub(crate) fn on_tick(&mut self, input: &AutoTickInput, now_ms: u64) {
        let mut now_ms = now_ms.max(monotonic_ms());
        self.poll_worker();
        #[cfg(feature = "balloon-diagnostic")]
        if self.diagnostic.is_some() {
            self.on_diagnostic_tick(now_ms);
            return;
        }
        if self.worker_closed || self.worker_overflow {
            self.note_clear_reason(ClearReason::LostEvidence);
        }
        let Some(store) = self.coord.as_ref().map(Arc::clone) else {
            self.set_status(
                BalloonState::Fallback,
                Some(FallbackReason::UnavailableCoordination),
            );
            if self.status.target_bytes != 0 || self.active_grant.is_some() {
                self.request_worker_clear(WorkerClearReason::HelperClear);
                self.status.target_bytes = 0;
                self.status.actual_bytes = 0;
                self.active_grant = None;
            }
            self.publish_status();
            return;
        };
        now_ms = self.query_health(now_ms);
        if self
            .health_tracker
            .as_ref()
            .is_some_and(|t| t.needs_clear())
        {
            let reason = self
                .health_tracker
                .as_ref()
                .and_then(|t| t.clear_reason())
                .unwrap_or(ClearReason::StaleEvidence);
            self.note_clear_reason(reason);
        }
        if let Some(report) = self.worker_report.clone() {
            if report.lockout {
                self.lockout = true;
                if self.active_grant.is_some()
                    || self.status.target_bytes != 0
                    || report.target_pages != 0
                {
                    self.note_clear_reason(ClearReason::FailedTarget);
                }
            }
            if let Some(reason) = worker_unsupported_reason(&report) {
                if self.active_grant.is_some() || self.status.target_bytes != 0 {
                    self.note_clear_reason(ClearReason::FailedTarget);
                } else if !self.registered {
                    self.set_status(BalloonState::Fallback, Some(reason));
                }
            }
        }
        if self.status_failed && self.clearing.is_none() {
            self.note_clear_reason(ClearReason::SharedRecordUnsafe);
        }
        if self.registered
            && let (Some(identity), Some(report)) = (&self.identity, &self.worker_report)
            && report.generation != identity.device_generation
        {
            self.lockout = true;
            self.note_clear_reason(ClearReason::FailedTarget);
        }

        // Reconcile other stale participants only when their VMM process is
        // proven gone. A missing helper with a live VMM remains unresolved.
        match store.snapshot(now_ms) {
            Ok(snapshot) => {
                for member in &snapshot.participants {
                    if member.launch_id == self.launch_id {
                        continue;
                    }
                    if now_ms.saturating_sub(member.last_refresh_ms) >= super::COORD_UPDATE_CLEAR_MS
                        && !process_identity_alive(
                            member.identity.vmm_pid,
                            member.identity.vmm_start_time,
                        )
                    {
                        let _ = store.record_verified_exit(
                            &member.launch_id,
                            &member.identity,
                            true,
                            now_ms,
                        );
                    }
                }
            }
            Err(err) => {
                tracing::debug!("balloon coordination snapshot failed: {err}");
                self.note_clear_reason(ClearReason::SharedRecordUnsafe);
            }
        }

        if !self.ensure_registered(now_ms) {
            if self.clearing.is_some()
                || self.active_grant.is_some()
                || self.status.target_bytes != 0
            {
                self.note_clear_reason(ClearReason::SharedRecordUnsafe);
            }
            self.publish_status();
            return;
        }
        let Some(identity) = self.identity.clone() else {
            return;
        };
        let cache_attempted = input.cache_attempted || self.deferred_cache_attempted;
        let cache_replied = input.cache_replied || self.deferred_cache_replied;
        self.deferred_cache_attempted = false;
        self.deferred_cache_replied = false;
        if cache_attempted && let Err(err) = store.invalidate_cache_reply(&self.launch_id, now_ms) {
            tracing::debug!("balloon cache invalidation failed: {err}");
            self.note_clear_reason(ClearReason::SharedRecordUnsafe);
        }
        if cache_replied && let Err(err) = store.record_cache_reply(&self.launch_id, now_ms) {
            tracing::debug!("balloon cache reply registration failed: {err}");
            self.note_clear_reason(ClearReason::SharedRecordUnsafe);
        }

        // Publish this interval's shared host observation (first helper wins).
        let page_size = (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).max(4096) as u64;
        let pswpout = read_vmstat_counter("pswpout");
        let pswpin = read_vmstat_counter("pswpin");
        if let (Some(pswpout_pages), Some(pswpin_pages)) = (pswpout, pswpin) {
            let host_sample = HostSample {
                host_boot_id: self.host_boot_id.clone(),
                interval_start_ms: now_ms / 1000 * 1000,
                host_page_size: page_size,
                mem_total_bytes: input.mem_total_kib.saturating_mul(1024),
                mem_available_bytes: input.mem_available_kib.saturating_mul(1024),
                pswpout_pages,
                pswpin_pages,
                psi_full_avg10_hundredths: (input.psi_full_avg10_percent * 100.0).round().max(0.0)
                    as u32,
            };
            if let Err(err) = store.publish_observation(&self.launch_id, host_sample, now_ms) {
                tracing::debug!("balloon host observation rejected: {err}");
                self.note_clear_reason(ClearReason::SharedRecordUnsafe);
            }
        } else {
            tracing::debug!(
                "balloon host swap counters unreadable; treating observation as missing"
            );
            self.note_clear_reason(ClearReason::MissingHostObservation);
        }
        match store.tick(now_ms) {
            Ok(events) => {
                for event in &events {
                    match event {
                        super::coord::CoordEvent::MaximumHoldCutoff => {
                            self.clear_fallback = Some(FallbackReason::MaximumHold);
                            self.clearing = Some(ClearCause::LocalSafety);
                        }
                        super::coord::CoordEvent::CoordinationUnavailable => {
                            self.clear_fallback = Some(FallbackReason::UnavailableCoordination);
                            self.clearing = Some(ClearCause::LocalSafety);
                        }
                        super::coord::CoordEvent::MissingHostObservation => {
                            self.clear_fallback = Some(FallbackReason::UnavailableCoordination);
                            self.clearing = Some(ClearCause::LocalSafety);
                        }
                        super::coord::CoordEvent::SettingsConflict => {
                            self.clear_fallback = Some(FallbackReason::IncompatibleSettings);
                            self.clearing = Some(ClearCause::LocalSafety);
                        }
                        super::coord::CoordEvent::NormalReliefClear => {
                            self.clear_fallback = Some(FallbackReason::Waiting);
                            self.clearing = Some(ClearCause::LocalSafety);
                        }
                        super::coord::CoordEvent::CompletionTimeout { .. } => {
                            self.clear_fallback = Some(FallbackReason::UnreconciledGrant);
                            self.clearing = Some(ClearCause::LocalSafety);
                        }
                        super::coord::CoordEvent::LostEvidence { .. } => {
                            self.lockout = true;
                            self.clear_fallback = Some(FallbackReason::SafetyLockout);
                            self.clearing = Some(ClearCause::LostEvidence);
                        }
                        super::coord::CoordEvent::ShortageEnded => {
                            if self.active_grant.is_none() && self.status.target_bytes == 0 {
                                if let Some(tracker) = &mut self.health_tracker {
                                    tracker.acknowledge_clear();
                                }
                                self.set_status(
                                    BalloonState::Waiting,
                                    Some(FallbackReason::Waiting),
                                );
                            }
                        }
                    }
                }
            }
            Err(err) => {
                tracing::debug!("balloon coordination tick failed: {err}");
                self.note_clear_reason(ClearReason::SharedRecordUnsafe);
            }
        }
        match store.member_snapshot(&self.launch_id, now_ms) {
            Ok(view) => {
                if view.locked_out {
                    self.lockout = true;
                }
                if view.clearing
                    && self.clearing.is_none()
                    && (self.active_grant.is_some()
                        || self.status.target_bytes != 0
                        || view.charged_bytes != 0)
                {
                    let latest = store.snapshot(now_ms).ok();
                    let reason = if view.locked_out {
                        FallbackReason::SafetyLockout
                    } else if latest.as_ref().is_some_and(|snap| snap.cutoff_triggered)
                        || view.effective_fallback == Some(FallbackReason::MaximumHold)
                    {
                        FallbackReason::MaximumHold
                    } else if latest.as_ref().is_some_and(|snap| snap.settings_conflict)
                        || view.effective_fallback == Some(FallbackReason::IncompatibleSettings)
                    {
                        FallbackReason::IncompatibleSettings
                    } else if view.effective_fallback == Some(FallbackReason::SafetyLockout) {
                        FallbackReason::SafetyLockout
                    } else if latest
                        .as_ref()
                        .is_some_and(|snap| snap.quiet_streak >= super::RELIEF_QUIET_INTERVALS)
                    {
                        FallbackReason::Waiting
                    } else if self.status.target_bytes == 0 {
                        view.effective_fallback.unwrap_or(FallbackReason::Waiting)
                    } else {
                        FallbackReason::UnavailableCoordination
                    };
                    self.clear_fallback = Some(reason);
                    self.clearing = Some(ClearCause::LocalSafety);
                }
            }
            Err(err) => {
                tracing::debug!("balloon member snapshot failed: {err}");
                self.note_clear_reason(ClearReason::SharedRecordUnsafe);
            }
        }

        let metrics = self.last_health_metrics.clone();
        let health_fresh = self
            .health_tracker
            .as_ref()
            .map(|t| t.is_fresh(now_ms))
            .unwrap_or(false);
        let missing_protection = self
            .health_tracker
            .as_ref()
            .and_then(|t| t.clear_reason())
            .is_some_and(|reason| {
                matches!(
                    reason,
                    ClearReason::MissingProtection | ClearReason::ResponderUnavailable
                )
            });
        let healthy = metrics
            .as_ref()
            .map(|m| m.healthy && m.healthy_streak >= 3)
            .unwrap_or(false)
            && health_fresh
            && !self.lockout
            && !self.status_failed;
        let worker_unsupported = self
            .worker_report
            .as_ref()
            .and_then(worker_unsupported_reason);
        let fallback = if self.lockout {
            Some(FallbackReason::SafetyLockout)
        } else if self.status_failed {
            Some(FallbackReason::UnavailableCoordination)
        } else if let Some(reason) = worker_unsupported {
            Some(reason)
        } else if !healthy {
            Some(if metrics.is_none() || missing_protection {
                FallbackReason::MissingGuestProtection
            } else {
                FallbackReason::Waiting
            })
        } else {
            None
        };
        let worker_evidence = self.worker_evidence(input, now_ms);
        let worker_pressure = if !worker_evidence.readable {
            super::coord::WorkerPressure::Unreadable
        } else {
            let net_ok = worker_evidence
                .net_swap_growth_bytes_per_sec
                .is_some_and(|b| b >= super::coord::WORKER_SWAP_MIN_BYTES_PER_SEC);
            let cgroup_ok = worker_evidence.cgroup_verified_dedicated
                && worker_evidence
                    .cgroup_psi_full_avg10_hundredths
                    .is_some_and(|p| p >= super::coord::WORKER_PSI_MIN_HUNDREDTHS);
            if net_ok || cgroup_ok {
                super::coord::WorkerPressure::Qualifying
            } else {
                super::coord::WorkerPressure::BelowThreshold
            }
        };
        let safe_headroom = safe_headroom_for(metrics.as_ref());
        let refresh = ParticipantRefresh {
            identity: identity.clone(),
            eligible: healthy
                && worker_pressure == super::coord::WorkerPressure::Qualifying
                && worker_unsupported.is_none(),
            fallback: fallback.or(Some(match worker_pressure {
                super::coord::WorkerPressure::BelowThreshold => FallbackReason::LowWorkerPressure,
                super::coord::WorkerPressure::Unreadable => {
                    FallbackReason::UnreadableWorkerPressure
                }
                super::coord::WorkerPressure::Qualifying => FallbackReason::Waiting,
            })),
            safe_headroom_bytes: safe_headroom,
            remaining_cap_bytes: metrics
                .as_ref()
                .map(|m| {
                    m.automatic_cap_bytes
                        .saturating_sub(self.status.target_bytes)
                })
                .unwrap_or(0),
            health_fresh,
            health_ready: healthy,
            worker: worker_evidence,
        };
        if let Err(err) = store.refresh(&self.launch_id, refresh, now_ms) {
            tracing::debug!("balloon participant refresh failed: {err}");
            self.note_clear_reason(ClearReason::SharedRecordUnsafe);
        }
        if self.clearing.is_some() {
            self.do_clear(&store, now_ms);
            return;
        }
        if let Some(grant) = self.active_grant.clone() {
            let mut settled = false;
            if let Some(report) = self.worker_report.clone() {
                self.status.actual_bytes = report.actual_pages.saturating_mul(PAGE_SIZE_BYTES);
                if report.target_pages == 0
                    && report.actual_pages == 0
                    && report.outstanding_pages == 0
                    && self.status.target_bytes != 0
                {
                    self.note_clear_reason(ClearReason::FailedTarget);
                } else if report.actual_pages == grant.target_pages
                    && report.completion_confirmed
                    && report.inflate_completed_pages >= grant.target_pages
                {
                    match store.complete_grant(
                        &self.launch_id,
                        grant.grant_id,
                        report.actual_pages.saturating_mul(PAGE_SIZE_BYTES),
                        now_ms,
                    ) {
                        Ok(super::coord::CompletionOutcome::Completed { .. }) => {
                            settled = true;
                            self.status.target_bytes = grant.absolute_target_bytes;
                            self.active_grant = None;
                            #[cfg(feature = "balloon-diagnostic")]
                            {
                                self.auto_target_completed = true;
                            }
                        }
                        Ok(super::coord::CompletionOutcome::RejectedIncomplete { .. })
                        | Ok(super::coord::CompletionOutcome::RejectedStale) => {
                            self.note_clear_reason(ClearReason::FailedTarget);
                        }
                        Err(err) => {
                            tracing::debug!("balloon grant settlement failed: {err}");
                            self.note_clear_reason(ClearReason::SharedRecordUnsafe);
                        }
                    }
                }
            }
            if self.clearing.is_some() {
                self.do_clear(&store, now_ms);
                return;
            }
            if !settled {
                if healthy
                    && !self.lockout
                    && !self.status_failed
                    && let Some(report) = &self.worker_report
                    && (report.target_pages != 0
                        || report.actual_pages != 0
                        || report.outstanding_pages != 0
                        || self.status.target_bytes != 0)
                {
                    self.sequence = self.sequence.saturating_add(1);
                    self.send_message(ControlMessage::UpdatePermission {
                        sequence: self.sequence,
                        launch_id: self.launch_id.clone(),
                        device_generation: report.generation,
                        permission_expires_at_ms: now_ms
                            .saturating_add(WORKER_PERMISSION_WINDOW_MS),
                    });
                }
                if self.active_grant.is_some() {
                    self.publish_status();
                    return;
                }
            }
        }
        if self.status.target_bytes > 0
            && let Some(report) = self.worker_report.clone()
            && report.target_pages == 0
            && report.actual_pages == 0
            && report.outstanding_pages == 0
            && self.clearing.is_none()
        {
            self.note_clear_reason(ClearReason::FailedTarget);
        }
        if self.clearing.is_some() {
            self.do_clear(&store, now_ms);
            return;
        }
        if self.lockout || !healthy {
            self.set_status(
                if self.lockout {
                    BalloonState::LockedOut
                } else {
                    BalloonState::Waiting
                },
                self.status
                    .reason
                    .or(fallback)
                    .or(Some(FallbackReason::Waiting)),
            );
            self.publish_status();
            return;
        }
        if self.status.target_bytes > 0
            && let Some(report) = self.worker_report.clone()
            && report.target_pages != 0
            && !self.status_failed
        {
            self.sequence = self.sequence.saturating_add(1);
            self.send_message(ControlMessage::UpdatePermission {
                sequence: self.sequence,
                launch_id: self.launch_id.clone(),
                device_generation: report.generation,
                permission_expires_at_ms: now_ms.saturating_add(WORKER_PERMISSION_WINDOW_MS),
            });
            self.status.actual_bytes = report.actual_pages.saturating_mul(PAGE_SIZE_BYTES);
        }
        match store.try_reserve_increase(&self.launch_id, now_ms) {
            Ok(GrantDecision::Granted(pending)) => {
                let unconfirmed = self
                    .status
                    .target_bytes
                    .saturating_sub(self.status.actual_bytes);
                let decision = self.health_tracker.as_mut().map(|tracker| {
                    tracker.admit_increment(
                        pending.increment_bytes,
                        self.status.target_bytes,
                        unconfirmed,
                        now_ms,
                    )
                });
                match decision {
                    Some(AdmissionDecision::Admit { .. }) => {
                        match store.deliver_grant(&self.launch_id, pending.grant_id, now_ms) {
                            Ok(DeliverOutcome::Delivered(grant)) => {
                                if let Some(tracker) = &mut self.health_tracker {
                                    tracker.note_inflation_started();
                                }
                                self.sequence = self.sequence.saturating_add(1);
                                if let Some(report) = &self.worker_report {
                                    self.send_message(ControlMessage::SetTarget {
                                        sequence: self.sequence,
                                        launch_id: self.launch_id.clone(),
                                        device_generation: report.generation,
                                        grant_id: grant.grant_id,
                                        target_pages: grant.target_pages,
                                        accepted_at_ms: grant.accepted_at_ms,
                                        completion_deadline_ms: grant.completion_deadline_ms,
                                        hold_deadline_ms: grant.hold_deadline_ms,
                                        permission_expires_at_ms: now_ms
                                            .saturating_add(WORKER_PERMISSION_WINDOW_MS),
                                    });
                                }
                                self.status.target_bytes = grant.absolute_target_bytes;
                                self.active_grant = Some(grant);
                                #[cfg(feature = "balloon-diagnostic")]
                                {
                                    self.auto_has_inflated = true;
                                    self.auto_target_completed = false;
                                    self.auto_probe_done = false;
                                    self.auto_clear_return_epoch_before = self
                                        .worker_report
                                        .as_ref()
                                        .map(|r| r.clear_return_epoch)
                                        .unwrap_or(0);
                                }
                                self.set_status(BalloonState::Active, None);
                            }
                            Ok(DeliverOutcome::Rejected { reason }) => {
                                let _ =
                                    store.cancel_pending(&self.launch_id, pending.grant_id, now_ms);
                                self.clear_fallback = Some(reason);
                                self.clearing = Some(ClearCause::LocalSafety);
                                self.do_clear(&store, now_ms);
                                return;
                            }
                            Err(err) => {
                                tracing::debug!("balloon grant delivery failed: {err}");
                                self.note_clear_reason(ClearReason::SharedRecordUnsafe);
                            }
                        }
                    }
                    Some(AdmissionDecision::Clear { reason, .. }) => {
                        let _ = store.cancel_pending(&self.launch_id, pending.grant_id, now_ms);
                        self.note_clear_reason(reason);
                    }
                    Some(AdmissionDecision::Hold { .. }) | None => {
                        let _ = store.cancel_pending(&self.launch_id, pending.grant_id, now_ms);
                        self.set_status(BalloonState::Waiting, Some(FallbackReason::Waiting));
                    }
                }
            }
            Ok(GrantDecision::NotTurn { .. })
            | Ok(GrantDecision::Waiting { .. })
            | Ok(GrantDecision::Blocked { .. }) => {
                let reason = match store
                    .member_snapshot(&self.launch_id, now_ms)
                    .ok()
                    .and_then(|v| v.fallback)
                {
                    Some(r) => r,
                    None => FallbackReason::Waiting,
                };
                self.set_status(BalloonState::Waiting, Some(reason));
            }
            Err(err) => {
                tracing::debug!("balloon reserve failed: {err}");
                self.note_clear_reason(ClearReason::SharedRecordUnsafe);
            }
        }
        self.publish_status();
    }

    #[cfg(feature = "balloon-diagnostic")]
    fn maybe_run_auto_reuse_probe(
        &mut self,
        now_ms: u64,
        clear_at_ms: u64,
        guest: &GuestHealth,
        report: &WorkerReport,
    ) {
        if self.diagnostic.is_some()
            || !self.auto_has_inflated
            || self.auto_probe_done
            || !self.auto_target_completed
        {
            return;
        }
        if report.clear_return_epoch == 0
            || report.clear_return_epoch == self.auto_clear_return_epoch_before
        {
            return;
        }
        self.auto_probe_done = true;
        self.auto_probe_request_id = self.auto_probe_request_id.saturating_add(1);
        let request_id = self.auto_probe_request_id;
        let expected = report.clear_return_pages.clone();
        let probe_result = query_guest_reuse_probe(
            &self.exec_socket,
            self.launch_numeric,
            request_id,
            report.generation,
            &expected,
        );
        let elapsed_ok = now_ms.saturating_sub(clear_at_ms) <= super::DIAGNOSTIC_RECOVERY_MS;
        let mut matched = 0u64;
        let mut allocation = 0u64;
        let verdict = match probe_result {
            Ok(probe) => {
                matched = probe.matched_returned_pages;
                allocation = probe.allocation_bytes;
                let identity_ok = probe.launch_id == self.launch_numeric
                    && probe.request_id == request_id
                    && probe.device_generation == report.generation
                    && probe.boot_id == guest.guest_boot_id;
                let observation = super::diagnostic::ReuseProbeObservation {
                    allocation_bytes: probe.allocation_bytes,
                    capacity_restored_within_60s: elapsed_ok,
                    safe_headroom_present: probe.safe_headroom_present,
                    safety_breach: probe.safety_breach,
                    data_mismatch: probe.data_mismatch,
                    access_missing: probe.access_missing,
                    generation_matches: identity_ok,
                    ambiguous_ownership: report.clear_return_ambiguous,
                    excluded_pages_only: false,
                    stable_returned_frame_matched: probe.stable_present_matched
                        && probe.matched_returned_pages > 0
                        && !expected.is_empty(),
                    write_readback_matched: probe.write_readback_matched,
                    target_completed: self.auto_target_completed,
                    recovery_verified: elapsed_ok && !self.lockout,
                };
                super::diagnostic::evaluate_reuse_probe(&observation)
            }
            Err(err) => {
                tracing::debug!("balloon automatic reuse probe query failed: {err:#}");
                super::diagnostic::ReuseProbeVerdict::Inconclusive(
                    super::diagnostic::ProbeInconclusive::AccessMissing,
                )
            }
        };
        tracing::debug!(
            expected_pages = expected.len(),
            clear_return_epoch = report.clear_return_epoch,
            clear_return_ambiguous = report.clear_return_ambiguous,
            matched,
            allocation,
            verdict = ?verdict,
            "balloon automatic reuse probe details"
        );
        self.status.probe_verdict = Some(format!("{verdict:?}"));
        self.status.probe_matched_pages = matched;
        self.status.probe_allocation_bytes = allocation;
        self.last_status_key = None;
        self.publish_status();
        tracing::debug!(verdict = ?verdict, "balloon automatic reuse probe completed");
    }

    fn do_clear(&mut self, store: &CoordStore, now_ms: u64) {
        let cause = self.clearing.unwrap_or(ClearCause::LocalSafety);
        if let Ok(directive) = store.clear_participant(&self.launch_id, cause, now_ms)
            && directive.locked_out
        {
            self.lockout = true;
        }
        let _ = store.deliver_cleared(&self.launch_id, now_ms);
        if self.recovery_started_at_ms.is_none() {
            self.recovery_started_at_ms = Some(now_ms);
            self.recovery_previous_workload = self
                .last_guest_health
                .as_ref()
                .map(|health| health.workload_progress);
            if let Some(tracker) = &mut self.health_tracker {
                tracker.acknowledge_clear();
            }
        }
        let report = self.worker_report.clone();
        let need_clear = report.as_ref().is_none_or(|report| {
            report.target_pages != 0 || report.actual_pages != 0 || report.outstanding_pages != 0
        }) || self.status.target_bytes != 0;
        if need_clear {
            self.request_worker_clear(WorkerClearReason::HelperClear);
        }
        self.status.target_bytes = 0;
        if let Some(report) = &report {
            self.status.actual_bytes = report.actual_pages.saturating_mul(PAGE_SIZE_BYTES);
        }
        self.active_grant = None;
        let fallback = if self.lockout {
            Some(FallbackReason::SafetyLockout)
        } else {
            self.clear_fallback
                .or(self.status.reason)
                .or(Some(FallbackReason::Waiting))
        };
        self.set_status(
            if self.lockout {
                BalloonState::LockedOut
            } else {
                BalloonState::Clearing
            },
            fallback,
        );
        let clear_at = self.recovery_started_at_ms.unwrap_or(now_ms);
        if now_ms.saturating_sub(clear_at) > super::DIAGNOSTIC_RECOVERY_MS {
            tracing::debug!("balloon recovery exceeded 60 seconds");
            self.lockout = true;
            self.clear_fallback = Some(FallbackReason::UnreconciledGrant);
            self.set_status(
                BalloonState::LockedOut,
                Some(FallbackReason::UnreconciledGrant),
            );
            return;
        }
        let Some(report) = report else {
            return;
        };
        let report_zero =
            report.target_pages == 0 && report.actual_pages == 0 && report.outstanding_pages == 0;
        let health_fresh = self
            .health_tracker
            .as_ref()
            .map(|tracker| tracker.is_fresh(now_ms))
            .unwrap_or(false);
        let received_after_clear = self
            .last_health_received_ms
            .is_some_and(|received| received >= clear_at);
        if !report_zero || !health_fresh || !received_after_clear {
            return;
        }
        let Some(guest) = self.last_guest_health.clone() else {
            return;
        };
        if !guest.balloon_counters_valid {
            return;
        }
        let previous_progress = self.recovery_previous_workload.unwrap_or(0);
        let evidence = recovery_evidence_from(
            &report,
            &guest,
            previous_progress,
            clear_at,
            now_ms,
            health_fresh,
        );
        match store.reconcile_recovered(&self.launch_id, &evidence, now_ms) {
            Ok(ReconciliationOutcome::Released { .. })
            | Ok(ReconciliationOutcome::Retired { .. }) => {
                self.clearing = None;
                self.clear_reason = None;
                self.recovery_started_at_ms = None;
                self.recovery_previous_workload = None;
                self.clear_fallback = None;
                self.status.actual_bytes = 0;
                if let Ok(snapshot) = store.snapshot(now_ms) {
                    self.status.retired_bytes = snapshot.retired_bytes;
                }
                if let Some(tracker) = &mut self.health_tracker {
                    tracker.acknowledge_clear();
                }
                self.set_status(
                    if self.lockout {
                        BalloonState::LockedOut
                    } else {
                        BalloonState::Waiting
                    },
                    if self.lockout {
                        Some(FallbackReason::SafetyLockout)
                    } else {
                        Some(FallbackReason::Waiting)
                    },
                );
                #[cfg(feature = "balloon-diagnostic")]
                self.maybe_run_auto_reuse_probe(now_ms, clear_at, &guest, &report);
            }
            Ok(ReconciliationOutcome::NotVerified(err)) => {
                tracing::debug!("balloon recovery not verified: {err}");
                if matches!(err, RecoveryError::DeadlineExceeded { .. }) {
                    self.lockout = true;
                    self.clear_fallback = Some(FallbackReason::UnreconciledGrant);
                    self.set_status(
                        BalloonState::LockedOut,
                        Some(FallbackReason::UnreconciledGrant),
                    );
                }
            }
            Ok(ReconciliationOutcome::NotClearing) => {
                self.clearing = None;
                self.recovery_started_at_ms = None;
                self.recovery_previous_workload = None;
            }
            Err(err) => {
                tracing::debug!("balloon reconciliation failed: {err}");
            }
        }
    }
}

impl Drop for AutoWatcher {
    fn drop(&mut self) {
        if self.active_grant.is_some() || self.status.target_bytes != 0 {
            self.request_worker_clear(WorkerClearReason::HelperClear);
        }
        if let (Some(store), Some(identity)) = (&self.coord, &self.identity)
            && !process_identity_alive(identity.vmm_pid, identity.vmm_start_time)
        {
            let now_ms = monotonic_ms();
            let _ = store.record_verified_exit(&self.launch_id, identity, true, now_ms);
        }
        let _ = &self.helper_fd;
    }
}

/// Marker/status helpers used by tests and entry wiring.
pub(crate) fn status_path_for_task(task_dir: &Path) -> PathBuf {
    task_dir.join(BALLOON_STATUS_FILE_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn marker_fixture(share: &str, body: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let status = dir.path().join(share).join("status");
        fs::create_dir_all(&status).unwrap();
        fs::write(status.join(MARKER_NAME), body).unwrap();
        dir
    }

    #[test]
    fn health_marker_discovery_requires_a_regular_versioned_file_beneath_the_task_dir() {
        let good = marker_fixture("rootfs-btrfs-snapshot", "version=1\nprotocol=health-v1\n");
        assert!(discover_health_marker(good.path()));
        let prepared = marker_fixture("prepared-root", "protocol=health-v1\nversion=1\n");
        assert!(discover_health_marker(prepared.path()));
        let old = marker_fixture("rootfs-btrfs-snapshot", "version=2\nprotocol=health-v1\n");
        assert!(!discover_health_marker(old.path()));
        let missing = tempfile::tempdir().unwrap();
        assert!(!discover_health_marker(missing.path()));
        let link = marker_fixture("rootfs-btrfs-snapshot", "version=1\nprotocol=health-v1\n");
        let target = link.path().join("target");
        fs::write(&target, "version=1\nprotocol=health-v1\n").unwrap();
        let marker = link
            .path()
            .join("rootfs-btrfs-snapshot/status")
            .join(MARKER_NAME);
        fs::remove_file(&marker).unwrap();
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        assert!(!discover_health_marker(link.path()));
    }

    #[test]
    fn health_report_mapping_preserves_guest_facts_and_identity() {
        let report = cang_exec_protocol::GuestHealthReport {
            launch_id: 7,
            request_id: 11,
            boot_id: "boot-a".into(),
            mem_total_bytes: 6000 << 20,
            mem_available_bytes: 2000 << 20,
            anon_pages_bytes: 1000 << 20,
            cache_bytes: 400 << 20,
            psi_full_avg10_centipercent: 100,
            zram_active: true,
            zram_mem_used_total: 800,
            zram_mem_limit: 1000,
            zram_swap_used_kib: 79,
            zram_swap_total_kib: 100,
            zram_failed_reads: 1,
            zram_failed_writes: 2,
            responder_present: true,
            responder_pid: 1234,
            responder_start_time: 5678,
            responder_actions: 3,
            oom_kill_count: 4,
            balloon_counters_valid: true,
            nr_balloon_pages: 5,
            inflate_pages: 6,
            deflate_pages: 7,
            migration_pages: 8,
            workload_progress: 99,
        };
        let mapped = map_health_report("launch-x", &report);
        assert_eq!(mapped.launch_id, "launch-x");
        assert_eq!(mapped.guest_boot_id, "boot-a");
        assert_eq!(mapped.zram_mem_used_total_bytes, 800);
        assert_eq!(mapped.swap_used_slots, 79);
        assert_eq!(mapped.psi_memory_full_avg10_hundredths, 100);
        assert!(mapped.responder_alive);
        assert_eq!(mapped.workload_progress, 99);
        assert_eq!(mapped.balloon.migrate_pages, 8);
    }
    #[test]
    fn marker_rejects_conflicting_version_lines() {
        let dir = marker_fixture(
            "rootfs-btrfs-snapshot",
            "version=1\nversion=2\nprotocol=health-v1\n",
        );
        assert!(!discover_health_marker(dir.path()));
    }

    #[test]
    fn cgroup_membership_requires_the_vmm_pid_in_cgroup_procs() {
        let dir = tempfile::tempdir().unwrap();
        let pressure = dir.path().join("memory.pressure");
        fs::write(&pressure, "full avg10=1.00\n").unwrap();
        fs::write(dir.path().join("cgroup.procs"), "42\n99\n").unwrap();
        assert!(verify_cgroup_member(42, &pressure));
        assert!(!verify_cgroup_member(7, &pressure));
        fs::remove_file(dir.path().join("cgroup.procs")).unwrap();
        assert!(!verify_cgroup_member(42, &pressure));
    }

    #[test]
    fn safe_headroom_respects_admission_clear_and_page_rounding() {
        use super::super::health::HealthMetrics;
        let metrics = HealthMetrics {
            mem_total_bytes: 6000 << 20,
            mem_available_bytes: 2000 << 20,
            demand_cushion_bytes: 0,
            projected_available_bytes: 1536 << 20,
            admission_limit_bytes: 1500 << 20,
            clear_limit_bytes: 1200 << 20,
            automatic_cap_bytes: 256 << 20,
            healthy_streak: 3,
            healthy: true,
            fresh: true,
        };
        assert_eq!(safe_headroom_for(Some(&metrics)), 36 << 20);
        let below = HealthMetrics {
            projected_available_bytes: 1500 << 20,
            ..metrics.clone()
        };
        assert_eq!(safe_headroom_for(Some(&below)), 0);
        let equal_floors = HealthMetrics {
            mem_total_bytes: 2000 << 20,
            projected_available_bytes: 512 << 20,
            admission_limit_bytes: 512 << 20,
            clear_limit_bytes: 512 << 20,
            ..metrics
        };
        assert_eq!(safe_headroom_for(Some(&equal_floors)), 0);
    }
    #[test]
    fn recovery_evidence_uses_real_guest_and_device_counters() {
        let report = WorkerReport {
            pid: 1,
            start_time: 2,
            generation: 3,
            target_pages: 0,
            actual_pages: 0,
            outstanding_pages: 0,
            inflate_completed_pages: 10,
            deflate_completed_pages: 7,
            discard_failures: 0,
            migration_pages: 2,
            protocol_errors: 0,
            active: true,
            acked_features: 0,
            eligible: true,
            eligible_bytes: 1,
            completion_confirmed: false,
            lockout: false,
            error: None,
            clear_return_pages: Vec::new(),
            clear_return_epoch: 0,
            clear_return_ambiguous: false,
        };
        let guest = GuestHealth {
            launch_id: "launch-a".into(),
            guest_boot_id: "boot-a".into(),
            request_id: 1,
            mem_total_bytes: 6000 << 20,
            mem_available_bytes: 2000 << 20,
            anon_bytes: 1000 << 20,
            file_cache_bytes: 400 << 20,
            psi_memory_full_avg10_hundredths: 0,
            zram_mem_used_total_bytes: 100,
            zram_mem_limit_bytes: 1000,
            swap_used_slots: 10,
            swap_total_slots: 100,
            zram_failed_reads: 0,
            zram_failed_writes: 0,
            responder_identity: 7,
            responder_alive: true,
            responder_actions: 0,
            kernel_oom_kills: 0,
            emergency_deflations: 0,
            balloon_counters_valid: true,
            balloon: GuestBalloonCounters {
                nr_balloon_pages: 0,
                inflate_pages: 10,
                deflate_pages: 7,
                migrate_pages: 2,
            },
            workload_progress: 42,
            guest_reported_ms: 0,
        };
        let evidence = recovery_evidence_from(&report, &guest, 41, 1000, 2000, true);
        assert_eq!(evidence.guest_nr_balloon_pages, 0);
        assert_eq!(evidence.guest_inflate_pages, 10);
        assert_eq!(evidence.guest_deflate_pages, 7);
        assert_eq!(evidence.device_migration_pages, 2);
        assert_eq!(evidence.guest_migration_pages, 2);
        assert_eq!(evidence.workload_progress_counter, 42);
        assert_eq!(evidence.previous_workload_progress_counter, 41);
        assert_eq!(evidence.clear_at_ms, 1000);
        assert!(evidence.verify().is_ok());
        let mut no_progress = guest.clone();
        no_progress.workload_progress = 41;
        let failed = recovery_evidence_from(&report, &no_progress, 41, 1000, 2000, true);
        assert!(failed.verify().is_err());
    }

    #[test]
    fn health_query_timeout_fits_within_reply_expiry() {
        assert!(HEALTH_QUERY_TIMEOUT >= Duration::from_millis(1200));
        assert!(HEALTH_QUERY_TIMEOUT < Duration::from_millis(2000));
    }
}
