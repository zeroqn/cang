//! Same-host-user balloon coordination: one locked record per host UID, a
//! shared one-second host observation, the byte budget and the round-robin turn
//! (issues 07, 08 and 09).
//!
//! The record is host-only policy state. Helpers under the same host UID use
//! the same `/run/user/<uid>/cang-balloon` directory across workspaces; a
//! separate directory is never a fallback.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{c_name, is_directory, stat_fd};
use serde::{Deserialize, Serialize};

use super::health::RecoveryEvidence;
use super::{
    BalloonMode, COMPLETION_DEADLINE_MS, COORD_UPDATE_CLEAR_MS, COORD_UPDATE_FREEZE_MS,
    FallbackReason, GROUP_CAP_BYTES, GROUP_CUTOFF_MIN_REMAINING_MS, GROUP_MAX_HOLD_MS, GrantId,
    MIB_BYTES, PAGE_SIZE_BYTES, RELIEF_QUIET_INTERVALS, atomic_write_at, current_euid,
    open_regular_at, open_verified_private_dir, read_at_bounded, verify_path_matches_fd,
    verify_private_dir_fd, write_all_fd,
};

pub(crate) const COORD_DIR_NAME: &str = "cang-balloon";
pub(crate) const LOCK_FILE_NAME: &str = "state.lock";
pub(crate) const RECORD_FILE_NAME: &str = "record.json";
pub(crate) const RECORD_FORMAT_VERSION: u32 = 1;
pub(crate) const LOCK_HEADER_PREFIX: &str = "cang-balloon-lock-v1:";
pub(crate) const INTERVAL_MS: u64 = 1000;
pub(crate) const DEFAULT_RESERVE_PERCENT: u64 = 5;
pub(crate) const DEFAULT_RESERVE_FLOOR_BYTES: u64 = 512 * MIB_BYTES;
pub(crate) const SWAP_OUT_PRESSURE_PAGES_PER_INTERVAL: u64 = 64;
pub(crate) const RELIEF_SWAP_OUT_MAX_PAGES: u64 = 8; // below 8 pages/s
pub(crate) const HOST_PSI_PRESSURE_HUNDREDTHS: u32 = 100; // 1%
pub(crate) const HOST_PSI_RELIEF_HUNDREDTHS: u32 = 50; // below 0.5%
pub(crate) const MIN_DEFICIT_FOR_PSI_BYTES: u64 = 64 * MIB_BYTES;
pub(crate) const WORKER_SWAP_MIN_BYTES_PER_SEC: u64 = MIB_BYTES;
pub(crate) const WORKER_PSI_MIN_HUNDREDTHS: u32 = 100;
pub(crate) const MAX_RECORD_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_LOCK_HEADER_BYTES: usize = 128;

static RECORD_NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_nonce() -> u64 {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let counter = RECORD_NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    time.rotate_left(17) ^ (pid << 32) ^ counter
}

// ---------------------------------------------------------------------------
// Errors and public outcomes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CoordError {
    Io(String),
    LockBusy,
    UnsafeDirectory(String),
    UnsafeFile(String),
    ReplacedLock,
    MissingRecord,
    TornRecord,
    InvalidRecord(String),
    BootMismatch,
    UidMismatch,
    NotAuto,
    UnknownParticipant(String),
    DuplicateParticipant(String),
    ProcessAlreadyBound,
    IdentityMismatch,
    InvalidSample(String),
    SettingsConflict,
    StaleGrant,
    InvalidGrant(String),
    NotClearing(String),
    StaleActual,
    InvalidActual(String),
}

impl fmt::Display for CoordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(m) => write!(f, "coordination I/O error: {m}"),
            Self::LockBusy => write!(f, "coordination lock is busy"),
            Self::UnsafeDirectory(m) => write!(f, "unsafe coordination directory: {m}"),
            Self::UnsafeFile(m) => write!(f, "unsafe coordination file: {m}"),
            Self::ReplacedLock => write!(f, "coordination lock object was replaced"),
            Self::MissingRecord => write!(f, "coordination record is missing"),
            Self::TornRecord => write!(f, "coordination record is torn or invalid JSON"),
            Self::InvalidRecord(m) => write!(f, "invalid coordination record: {m}"),
            Self::BootMismatch => write!(f, "coordination record belongs to another host boot"),
            Self::UidMismatch => write!(f, "coordination record belongs to another host UID"),
            Self::NotAuto => write!(f, "only --balloon=auto launches join the shared budget"),
            Self::UnknownParticipant(id) => write!(f, "unknown balloon participant {id}"),
            Self::DuplicateParticipant(id) => write!(f, "duplicate balloon participant {id}"),
            Self::ProcessAlreadyBound => {
                write!(f, "helper or VMM process identity is already registered")
            }
            Self::IdentityMismatch => write!(f, "participant identity does not match membership"),
            Self::InvalidSample(m) => write!(f, "invalid host observation: {m}"),
            Self::SettingsConflict => write!(f, "participants disagree on balloon settings"),
            Self::StaleGrant => write!(f, "grant is stale or no longer pending"),
            Self::InvalidGrant(m) => write!(f, "invalid grant: {m}"),
            Self::NotClearing(id) => write!(f, "participant {id} is not clearing"),
            Self::StaleActual => write!(f, "stale or out-of-range actual report"),
            Self::InvalidActual(m) => write!(f, "invalid actual report: {m}"),
        }
    }
}

impl std::error::Error for CoordError {}

fn io_err(context: &str, err: io::Error) -> CoordError {
    CoordError::Io(format!("{context}: {err}"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MemberIdentity {
    pub(crate) host_boot_id: String,
    pub(crate) host_uid: u32,
    pub(crate) launch_id: String,
    pub(crate) helper_pid: u32,
    pub(crate) helper_start_time: u64,
    pub(crate) vmm_pid: u32,
    pub(crate) vmm_start_time: u64,
    pub(crate) device_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Registration {
    pub(crate) identity: MemberIdentity,
    pub(crate) mode: BalloonMode,
    /// `CANG_MEMORY_RECLAIM_RESERVE_MIB` parsed as whole MiB, if set.
    pub(crate) reserve_override_mib: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkerPressure {
    Qualifying,
    BelowThreshold,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkerEvidenceSample {
    pub(crate) vmm_pid: u32,
    pub(crate) vmm_start_time: u64,
    pub(crate) readable: bool,
    /// Net growth of this VMM's swap in the complete one-second interval, in
    /// bytes. `None` means partial/unreadable.
    pub(crate) net_swap_growth_bytes_per_sec: Option<u64>,
    /// Verified dedicated worker cgroup `memory.pressure` full avg10 in
    /// hundredths of a percent.
    pub(crate) cgroup_psi_full_avg10_hundredths: Option<u32>,
    pub(crate) cgroup_verified_dedicated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParticipantRefresh {
    pub(crate) identity: MemberIdentity,
    pub(crate) eligible: bool,
    pub(crate) fallback: Option<FallbackReason>,
    /// Safe increment headroom from guest health for this interval.
    pub(crate) safe_headroom_bytes: u64,
    /// Guest automatic cap remaining for a new increment.
    pub(crate) remaining_cap_bytes: u64,
    pub(crate) health_fresh: bool,
    pub(crate) health_ready: bool,
    pub(crate) worker: WorkerEvidenceSample,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingGrant {
    pub(crate) grant_id: GrantId,
    pub(crate) increment_bytes: u64,
    pub(crate) absolute_target_bytes: u64,
    pub(crate) observation_interval_ms: u64,
    pub(crate) accepted_at_ms: u64,
    pub(crate) completion_deadline_ms: u64,
    pub(crate) hold_deadline_ms: u64,
    pub(crate) delivered_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveredGrant {
    pub(crate) launch_id: String,
    pub(crate) grant_id: GrantId,
    pub(crate) absolute_target_bytes: u64,
    pub(crate) target_pages: u64,
    pub(crate) accepted_at_ms: u64,
    pub(crate) completion_deadline_ms: u64,
    pub(crate) hold_deadline_ms: u64,
    pub(crate) redelivery: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeliverOutcome {
    Delivered(DeliveredGrant),
    Rejected { reason: FallbackReason },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrantDecision {
    Granted(PendingGrant),
    NotTurn { next: Option<String> },
    Blocked { reason: FallbackReason },
    Waiting { reason: FallbackReason },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CompletionOutcome {
    Completed {
        grant_id: GrantId,
        absolute_target_bytes: u64,
    },
    RejectedIncomplete {
        grant_id: GrantId,
        actual_bytes: u64,
        target_bytes: u64,
    },
    RejectedStale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClearCause {
    GuestDistress,
    InvalidHealth,
    LostEvidence,
    FailedTarget,
    GuestOom,
    EmergencyDeflation,
    ResponderAction,
    ZramDistress,
    LocalSafety,
}

impl ClearCause {
    const fn locks_out(self) -> bool {
        !matches!(self, Self::LocalSafety)
    }

    const fn retires(self) -> bool {
        self.locks_out()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClearDirective {
    pub(crate) launch_id: String,
    pub(crate) cause: ClearCause,
    pub(crate) invalidated_grant: Option<GrantId>,
    pub(crate) locked_out: bool,
    pub(crate) clearing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveredClear {
    pub(crate) launch_id: String,
    pub(crate) target_bytes: u64,
    pub(crate) grant_invalidated: Option<GrantId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObservationOutcome {
    BaselineEstablished {
        interval_start_ms: u64,
    },
    DuplicateIgnored {
        interval_start_ms: u64,
    },
    Outdated {
        interval_start_ms: u64,
    },
    ContinuityGapBaseline {
        interval_start_ms: u64,
    },
    CounterResetBaseline {
        interval_start_ms: u64,
    },
    Updated {
        interval_start_ms: u64,
        pressure_qualified: bool,
        quiet: bool,
        quiet_streak: u32,
        reserve_bytes: u64,
        deficit_bytes: u64,
        swap_out_bytes: u64,
        swap_in_bytes: u64,
        ceiling_bytes: u64,
        relief_clear_issued: bool,
        pressure_streak: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReconciliationOutcome {
    Retired { bytes: u64 },
    Released { bytes: u64 },
    NotVerified(super::health::RecoveryError),
    NotClearing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExitOutcome {
    Released { bytes: u64 },
    Retired { bytes: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShortageEndOutcome {
    Ended,
    NotActive,
    NotYet { reason: FallbackReason },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CoordEvent {
    MaximumHoldCutoff,
    CoordinationUnavailable,
    MissingHostObservation,
    SettingsConflict,
    CompletionTimeout { launch_id: String },
    LostEvidence { launch_id: String },
    NormalReliefClear,
    ShortageEnded,
}

// ---------------------------------------------------------------------------
// Host observation input and stored view
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostSample {
    pub(crate) host_boot_id: String,
    /// Start of the one-second interval, aligned to 1,000 ms.
    pub(crate) interval_start_ms: u64,
    pub(crate) host_page_size: u64,
    pub(crate) mem_total_bytes: u64,
    pub(crate) mem_available_bytes: u64,
    /// Cumulative host `/proc/vmstat` pswpout/pswpin page counters.
    pub(crate) pswpout_pages: u64,
    pub(crate) pswpin_pages: u64,
    /// Host memory PSI full avg10 in hundredths of a percent.
    pub(crate) psi_full_avg10_hundredths: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ObservationView {
    interval_start_ms: u64,
    received_at_ms: u64,
    host_mem_total_bytes: u64,
    host_mem_available_bytes: u64,
    reserve_bytes: u64,
    deficit_bytes: u64,
    swap_out_pages: u64,
    swap_in_pages: u64,
    swap_out_bytes: u64,
    swap_in_bytes: u64,
    psi_full_avg10_hundredths: u32,
    ceiling_bytes: u64,
    pressure_qualified: bool,
    quiet: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ObservationState {
    last_interval_start_ms: Option<u64>,
    baseline: Option<HostSampleRecord>,
    last_observation: Option<ObservationView>,
    last_observation_received_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HostSampleRecord {
    host_page_size: u64,
    mem_total_bytes: u64,
    mem_available_bytes: u64,
    pswpout_pages: u64,
    pswpin_pages: u64,
    psi_full_avg10_hundredths: u32,
}

impl From<&HostSample> for HostSampleRecord {
    fn from(sample: &HostSample) -> Self {
        Self {
            host_page_size: sample.host_page_size,
            mem_total_bytes: sample.mem_total_bytes,
            mem_available_bytes: sample.mem_available_bytes,
            pswpout_pages: sample.pswpout_pages,
            pswpin_pages: sample.pswpin_pages,
            psi_full_avg10_hundredths: sample.psi_full_avg10_hundredths,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ShortageState {
    active: bool,
    started_at_ms: Option<u64>,
    deadline_ms: Option<u64>,
    cutoff_triggered: bool,
    relief_clear_issued: bool,
    quiet_streak: u32,
}

// ---------------------------------------------------------------------------
// Record schema
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MemberRecord {
    identity: MemberIdentity,
    reserve_override_mib: Option<u64>,
    registration_order: u64,
    last_refresh_ms: u64,
    last_health_valid_ms: u64,
    last_valid_worker_ms: Option<u64>,
    eligible: bool,
    fallback: Option<FallbackReason>,
    safe_headroom_bytes: u64,
    remaining_cap_bytes: u64,
    health_fresh: bool,
    health_ready: bool,
    worker_pressure: WorkerPressure,
    worker_updated_at_ms: u64,
    charged_bytes: u64,
    held_bytes: u64,
    target_bytes: u64,
    actual_bytes: u64,
    pending: Option<PendingGrant>,
    clearing: bool,
    retire_on_reconcile: bool,
    locked_out: bool,
    cache_reply_active: bool,
    cache_reply_at_ms: Option<u64>,
    pressure_streak: u8,
}

impl MemberRecord {
    fn has_inflation(&self) -> bool {
        self.target_bytes != 0 || self.pending.is_some() || self.charged_bytes != 0
    }

    fn has_unresolved(&self) -> bool {
        self.clearing
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    version: u32,
    host_boot_id: String,
    host_uid: u32,
    record_nonce: u64,
    generation: u64,
    shortage_epoch: u64,
    next_registration_order: u64,
    next_grant_sequence: u64,
    participants: BTreeMap<String, MemberRecord>,
    last_recipient: Option<String>,
    retired_bytes: u64,
    shortage: ShortageState,
    observation: ObservationState,
    last_settlement_interval_ms: Option<u64>,
    consumed_observation_interval_ms: Option<u64>,
    settings_conflict_active: bool,
    coordination_lost_active: bool,
    observation_lost_active: bool,
}

impl Record {
    fn new(host_boot_id: String, host_uid: u32, record_nonce: u64) -> Self {
        Self {
            version: RECORD_FORMAT_VERSION,
            host_boot_id,
            host_uid,
            record_nonce,
            generation: 1,
            shortage_epoch: 0,
            next_registration_order: 1,
            next_grant_sequence: 0,
            participants: BTreeMap::new(),
            last_recipient: None,
            retired_bytes: 0,
            shortage: ShortageState::default(),
            observation: ObservationState {
                last_interval_start_ms: None,
                baseline: None,
                last_observation: None,
                last_observation_received_ms: None,
            },
            last_settlement_interval_ms: None,
            consumed_observation_interval_ms: None,
            settings_conflict_active: false,
            coordination_lost_active: false,
            observation_lost_active: false,
        }
    }

    fn bump(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    fn total_charged_bytes(&self) -> u64 {
        self.participants
            .values()
            .fold(0u64, |sum, p| sum.saturating_add(p.charged_bytes))
    }

    fn any_clearing(&self) -> bool {
        self.participants.values().any(MemberRecord::has_unresolved)
    }

    fn any_pending(&self) -> bool {
        self.participants.values().any(|p| p.pending.is_some())
    }

    fn active_shortage_has_holders(&self) -> bool {
        self.participants.values().any(|p| p.has_inflation())
    }

    fn current_interval_start_ms(now_ms: u64) -> u64 {
        now_ms - now_ms % INTERVAL_MS
    }

    fn room_bytes(&self) -> u64 {
        let Some(view) = &self.observation.last_observation else {
            return 0;
        };
        view.ceiling_bytes
            .saturating_sub(self.total_charged_bytes())
            .saturating_sub(self.retired_bytes)
    }

    fn settings_conflict(&self) -> bool {
        let mut overrides = self.participants.values().map(|p| p.reserve_override_mib);
        let Some(first) = overrides.next() else {
            return false;
        };
        if overrides.any(|other| other != first) {
            return true;
        }
        if let Some(mib) = first
            && mib.checked_mul(MIB_BYTES).is_none()
        {
            return true;
        }
        false
    }

    fn call_member(&self, id: &str) -> Result<&MemberRecord, CoordError> {
        self.participants
            .get(id)
            .ok_or_else(|| CoordError::UnknownParticipant(id.to_owned()))
    }

    fn call_member_mut(&mut self, id: &str) -> Result<&mut MemberRecord, CoordError> {
        self.participants
            .get_mut(id)
            .ok_or_else(|| CoordError::UnknownParticipant(id.to_owned()))
    }

    fn reserve_bytes(&self, host_total: u64) -> Result<u64, CoordError> {
        if self.settings_conflict() {
            return Err(CoordError::SettingsConflict);
        }
        let first_override = self
            .participants
            .values()
            .next()
            .and_then(|p| p.reserve_override_mib);
        if let Some(mib) = first_override {
            return mib
                .checked_mul(MIB_BYTES)
                .ok_or(CoordError::SettingsConflict);
        }
        let share = (host_total as u128 * DEFAULT_RESERVE_PERCENT as u128 / 100)
            .min(u64::MAX as u128) as u64;
        Ok(share.max(DEFAULT_RESERVE_FLOOR_BYTES))
    }

    fn membership_stale_ms(&self, now_ms: u64) -> u64 {
        self.participants
            .values()
            .map(|p| now_ms.saturating_sub(p.last_refresh_ms))
            .max()
            .unwrap_or(0)
    }

    fn observation_age_ms(&self, now_ms: u64) -> Option<u64> {
        self.observation
            .last_observation_received_ms
            .map(|at| now_ms.saturating_sub(at))
    }

    fn observation_required_fresh(&self, now_ms: u64) -> bool {
        match &self.observation.last_observation {
            Some(view) => {
                view.interval_start_ms == Self::current_interval_start_ms(now_ms)
                    && view.pressure_qualified
                    && !view.quiet
                    && self
                        .observation_age_ms(now_ms)
                        .is_some_and(|age| age < INTERVAL_MS)
            }
            None => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Locked file store
// ---------------------------------------------------------------------------

struct FlockGuard<'a> {
    fd: &'a OwnedFd,
}

impl Drop for FlockGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: fd is an open lock file descriptor; unlocking ignores errors.
        unsafe {
            libc::flock(self.fd.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn acquire_flock(fd: &OwnedFd) -> Result<FlockGuard<'_>, CoordError> {
    // SAFETY: fd is a valid open file descriptor.
    let rc = unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::EAGAIN) => Err(CoordError::LockBusy),
            _ => Err(io_err("flock coordination lock", err)),
        };
    }
    Ok(FlockGuard { fd })
}

fn read_small_fd(fd: RawFd, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    let mut offset = 0usize;
    loop {
        // SAFETY: fd valid, buf writable, offset within file.
        let rc = unsafe {
            libc::pread(
                fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                offset as libc::off_t,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            break;
        }
        let n = rc as usize;
        if out.len() + n > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "coordination lock header exceeds bound",
            ));
        }
        out.extend_from_slice(&buf[..n]);
        offset += n;
    }
    Ok(out)
}

fn parse_lock_header(bytes: &[u8]) -> Result<u64, CoordError> {
    let text = std::str::from_utf8(bytes).map_err(|_| CoordError::TornRecord)?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    let Some(nonce) = text.strip_prefix(LOCK_HEADER_PREFIX) else {
        return Err(CoordError::TornRecord);
    };
    nonce.parse::<u64>().map_err(|_| CoordError::TornRecord)
}

#[derive(Debug)]
pub(crate) struct CoordStore {
    dir_path: PathBuf,
    dir_fd: OwnedFd,
    parent_fd: OwnedFd,
    dir_name: String,
    lock_fd: OwnedFd,
    host_boot_id: String,
    host_uid: u32,
    record_nonce: u64,
}

fn pin_parent_directory(path: &Path) -> Result<(OwnedFd, String), CoordError> {
    let parent = path.parent().ok_or_else(|| {
        CoordError::UnsafeDirectory(format!("{} has no parent directory", path.display()))
    })?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
        .ok_or_else(|| {
            CoordError::UnsafeDirectory(format!("{} has no safe directory name", path.display()))
        })?
        .to_owned();
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(parent)
        .map_err(|err| CoordError::UnsafeDirectory(format!("{}: {err}", parent.display())))?;
    Ok((file.into(), name))
}

fn same_directory(a: &libc::stat, b: &libc::stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

impl CoordStore {
    pub(crate) fn default_dir(host_uid: u32) -> PathBuf {
        PathBuf::from(format!("/run/user/{host_uid}")).join(COORD_DIR_NAME)
    }

    pub(crate) fn open(
        dir_path: impl AsRef<Path>,
        host_uid: u32,
        host_boot_id: impl Into<String>,
    ) -> Result<Self, CoordError> {
        let dir_path = dir_path.as_ref().to_path_buf();
        let dir_fd = open_verified_private_dir(&dir_path, host_uid, true).map_err(|err| {
            CoordError::UnsafeDirectory(format!("{}: {err:#}", dir_path.display()))
        })?;

        // Create or open the stable lock object. The header carries the record
        // nonce so a deleted record or a replaced lock is detected instead of
        // being treated as an empty group.
        let (lock_fd, new_lock) = match open_regular_at(
            dir_fd.as_raw_fd(),
            LOCK_FILE_NAME,
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            host_uid,
        ) {
            Ok((fd, _)) => (fd, true),
            Err(err) if err.raw_os_error() == Some(libc::EEXIST) => {
                let (fd, _) =
                    open_regular_at(dir_fd.as_raw_fd(), LOCK_FILE_NAME, libc::O_RDWR, host_uid)
                        .map_err(|err| {
                            CoordError::UnsafeFile(format!("{LOCK_FILE_NAME}: {err}"))
                        })?;
                (fd, false)
            }
            Err(err) => {
                return Err(CoordError::UnsafeFile(format!("{LOCK_FILE_NAME}: {err}")));
            }
        };

        let lock_guard = acquire_flock(&lock_fd)?;
        verify_path_matches_fd(
            dir_fd.as_raw_fd(),
            LOCK_FILE_NAME,
            lock_fd.as_raw_fd(),
            host_uid,
        )
        .map_err(|err| CoordError::UnsafeFile(format!("{LOCK_FILE_NAME}: {err}")))?;

        let host_boot_id = host_boot_id.into();
        let record_nonce = if new_lock {
            match read_at_bounded(
                dir_fd.as_raw_fd(),
                RECORD_FILE_NAME,
                host_uid,
                MAX_RECORD_BYTES,
            ) {
                Ok(None) => {}
                Ok(Some(_)) => {
                    return Err(CoordError::InvalidRecord(
                        "coordination record exists without its lock object".to_owned(),
                    ));
                }
                Err(err) => return Err(map_record_io("check record absence", err)),
            }
            let nonce = unique_nonce();
            let header = format!("{LOCK_HEADER_PREFIX}{nonce}\n");
            write_all_fd(lock_fd.as_raw_fd(), header.as_bytes())
                .map_err(|err| coord_io("write lock header", err))?;
            let record = Record::new(host_boot_id.clone(), host_uid, nonce);
            let payload = serde_json::to_vec(&record)
                .map_err(|err| CoordError::InvalidRecord(err.to_string()))?;
            atomic_write_at(dir_fd.as_raw_fd(), RECORD_FILE_NAME, &payload, host_uid)
                .map_err(|err| coord_io("write initial coordination record", err))?;
            nonce
        } else {
            let header = read_small_fd(lock_fd.as_raw_fd(), MAX_LOCK_HEADER_BYTES)
                .map_err(|err| coord_io("read lock header", err))?;
            let nonce = parse_lock_header(&header)?;
            let record_bytes = match read_at_bounded(
                dir_fd.as_raw_fd(),
                RECORD_FILE_NAME,
                host_uid,
                MAX_RECORD_BYTES,
            ) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => return Err(CoordError::MissingRecord),
                Err(err) => return Err(map_record_io("read coordination record", err)),
            };
            let record: Record =
                serde_json::from_slice(&record_bytes).map_err(|_| CoordError::TornRecord)?;
            if record.version != RECORD_FORMAT_VERSION {
                return Err(CoordError::InvalidRecord(format!(
                    "unsupported record version {}",
                    record.version
                )));
            }
            if record.record_nonce != nonce {
                return Err(CoordError::ReplacedLock);
            }
            if record.host_uid != host_uid {
                return Err(CoordError::UidMismatch);
            }
            if record.host_boot_id != host_boot_id {
                return Err(CoordError::BootMismatch);
            }
            nonce
        };
        drop(lock_guard);
        let (parent_fd, dir_name) = pin_parent_directory(&dir_path)?;
        Ok(Self {
            dir_path,
            dir_fd,
            parent_fd,
            dir_name,
            lock_fd,
            host_boot_id,
            host_uid,
            record_nonce,
        })
    }

    /// Open the coordination store from a launcher-pinned verified directory
    /// descriptor. The descriptor proves the common-view directory identity
    /// across the helper namespace handoff; the path string is only recorded.
    pub(crate) fn open_pinned(
        dir_path: impl AsRef<Path>,
        dir_fd: OwnedFd,
        host_uid: u32,
        host_boot_id: impl Into<String>,
    ) -> Result<Self, CoordError> {
        let dir_path = dir_path.as_ref().to_path_buf();
        verify_private_dir_fd(dir_fd.as_raw_fd(), host_uid)
            .map_err(|err| CoordError::UnsafeDirectory(format!("{}: {err}", dir_path.display())))?;
        // Create or open the stable lock object. The header carries the record
        // nonce so a deleted record or a replaced lock is detected instead of
        // being treated as an empty group.
        let (lock_fd, new_lock) = match open_regular_at(
            dir_fd.as_raw_fd(),
            LOCK_FILE_NAME,
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            host_uid,
        ) {
            Ok((fd, _)) => (fd, true),
            Err(err) if err.raw_os_error() == Some(libc::EEXIST) => {
                let (fd, _) =
                    open_regular_at(dir_fd.as_raw_fd(), LOCK_FILE_NAME, libc::O_RDWR, host_uid)
                        .map_err(|err| {
                            CoordError::UnsafeFile(format!("{LOCK_FILE_NAME}: {err}"))
                        })?;
                (fd, false)
            }
            Err(err) => {
                return Err(CoordError::UnsafeFile(format!("{LOCK_FILE_NAME}: {err}")));
            }
        };

        let lock_guard = acquire_flock(&lock_fd)?;
        verify_path_matches_fd(
            dir_fd.as_raw_fd(),
            LOCK_FILE_NAME,
            lock_fd.as_raw_fd(),
            host_uid,
        )
        .map_err(|err| CoordError::UnsafeFile(format!("{LOCK_FILE_NAME}: {err}")))?;

        let host_boot_id = host_boot_id.into();
        let record_nonce = if new_lock {
            match read_at_bounded(
                dir_fd.as_raw_fd(),
                RECORD_FILE_NAME,
                host_uid,
                MAX_RECORD_BYTES,
            ) {
                Ok(None) => {}
                Ok(Some(_)) => {
                    return Err(CoordError::InvalidRecord(
                        "coordination record exists without its lock object".to_owned(),
                    ));
                }
                Err(err) => return Err(map_record_io("check record absence", err)),
            }
            let nonce = unique_nonce();
            let header = format!("{LOCK_HEADER_PREFIX}{nonce}\n");
            write_all_fd(lock_fd.as_raw_fd(), header.as_bytes())
                .map_err(|err| coord_io("write lock header", err))?;
            let record = Record::new(host_boot_id.clone(), host_uid, nonce);
            let payload = serde_json::to_vec(&record)
                .map_err(|err| CoordError::InvalidRecord(err.to_string()))?;
            atomic_write_at(dir_fd.as_raw_fd(), RECORD_FILE_NAME, &payload, host_uid)
                .map_err(|err| coord_io("write initial coordination record", err))?;
            nonce
        } else {
            let header = read_small_fd(lock_fd.as_raw_fd(), MAX_LOCK_HEADER_BYTES)
                .map_err(|err| coord_io("read lock header", err))?;
            let nonce = parse_lock_header(&header)?;
            let record_bytes = match read_at_bounded(
                dir_fd.as_raw_fd(),
                RECORD_FILE_NAME,
                host_uid,
                MAX_RECORD_BYTES,
            ) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => return Err(CoordError::MissingRecord),
                Err(err) => return Err(map_record_io("read coordination record", err)),
            };
            let record: Record =
                serde_json::from_slice(&record_bytes).map_err(|_| CoordError::TornRecord)?;
            if record.version != RECORD_FORMAT_VERSION {
                return Err(CoordError::InvalidRecord(format!(
                    "unsupported record version {}",
                    record.version
                )));
            }
            if record.record_nonce != nonce {
                return Err(CoordError::ReplacedLock);
            }
            if record.host_uid != host_uid {
                return Err(CoordError::UidMismatch);
            }
            if record.host_boot_id != host_boot_id {
                return Err(CoordError::BootMismatch);
            }
            nonce
        };
        drop(lock_guard);
        let (parent_fd, dir_name) = pin_parent_directory(&dir_path)?;
        Ok(Self {
            dir_path,
            dir_fd,
            parent_fd,
            dir_name,
            lock_fd,
            host_boot_id,
            host_uid,
            record_nonce,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.dir_path
    }

    fn verify_directory_pinned(&self) -> Result<(), CoordError> {
        let dir_stat = stat_fd(self.dir_fd.as_raw_fd())
            .map_err(|err| CoordError::UnsafeDirectory(format!("pinned directory: {err}")))?;
        let cname = c_name(&self.dir_name)
            .map_err(|err| CoordError::UnsafeDirectory(format!("pinned directory name: {err}")))?;
        let mut entry: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                self.parent_fd.as_raw_fd(),
                cname.as_ptr() as *const libc::c_char,
                &mut entry,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(CoordError::UnsafeDirectory(format!(
                "pinned directory entry missing: {}",
                std::io::Error::last_os_error()
            )));
        }
        if !is_directory(&entry) || !same_directory(&dir_stat, &entry) {
            return Err(CoordError::UnsafeDirectory(
                "coordination directory was replaced or split".to_owned(),
            ));
        }
        Ok(())
    }

    pub(crate) fn record_nonce(&self) -> u64 {
        self.record_nonce
    }

    pub(crate) fn host_uid(&self) -> u32 {
        self.host_uid
    }

    fn with_record_locked<R>(
        &self,
        f: impl FnOnce(&mut Record) -> Result<R, CoordError>,
    ) -> Result<R, CoordError> {
        self.verify_directory_pinned()?;
        let guard = acquire_flock(&self.lock_fd)?;
        verify_path_matches_fd(
            self.dir_fd.as_raw_fd(),
            LOCK_FILE_NAME,
            self.lock_fd.as_raw_fd(),
            self.host_uid,
        )
        .map_err(|err| match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => CoordError::ReplacedLock,
            _ => CoordError::UnsafeFile(format!("{LOCK_FILE_NAME}: {err}")),
        })?;
        let lock_header = read_small_fd(self.lock_fd.as_raw_fd(), MAX_LOCK_HEADER_BYTES)
            .map_err(|err| coord_io("read lock header", err))?;
        let nonce = parse_lock_header(&lock_header)?;
        if nonce != self.record_nonce {
            return Err(CoordError::ReplacedLock);
        }
        let record_bytes = match read_at_bounded(
            self.dir_fd.as_raw_fd(),
            RECORD_FILE_NAME,
            self.host_uid,
            MAX_RECORD_BYTES,
        ) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Err(CoordError::MissingRecord),
            Err(err) => return Err(map_record_io("read coordination record", err)),
        };
        let mut record: Record =
            serde_json::from_slice(&record_bytes).map_err(|_| CoordError::TornRecord)?;
        if record.version != RECORD_FORMAT_VERSION {
            return Err(CoordError::InvalidRecord(format!(
                "unsupported record version {}",
                record.version
            )));
        }
        if record.record_nonce != self.record_nonce {
            return Err(CoordError::ReplacedLock);
        }
        if record.host_uid != self.host_uid {
            return Err(CoordError::UidMismatch);
        }
        if record.host_boot_id != self.host_boot_id {
            return Err(CoordError::BootMismatch);
        }
        let old_generation = record.generation;
        let result = f(&mut record);
        if record.generation != old_generation {
            let payload = serde_json::to_vec(&record)
                .map_err(|err| CoordError::InvalidRecord(err.to_string()))?;
            atomic_write_at(
                self.dir_fd.as_raw_fd(),
                RECORD_FILE_NAME,
                &payload,
                self.host_uid,
            )
            .map_err(|err| coord_io("write coordination record", err))?;
        }
        drop(guard);
        result
    }

    // -- membership --------------------------------------------------------

    pub(crate) fn register(
        &self,
        registration: Registration,
        now_ms: u64,
    ) -> Result<MemberView, CoordError> {
        self.with_record_locked(|record| {
            let mut events = apply_timeouts(record, now_ms);
            let id = registration.identity.launch_id.clone();
            if id.is_empty() {
                return Err(CoordError::InvalidRecord(
                    "launch id must not be empty".to_owned(),
                ));
            }
            if !registration.mode.is_auto() {
                return Err(CoordError::NotAuto);
            }
            if registration.identity.host_boot_id != record.host_boot_id {
                return Err(CoordError::BootMismatch);
            }
            if registration.identity.host_uid != record.host_uid {
                return Err(CoordError::UidMismatch);
            }
            if record.participants.contains_key(&id) {
                return Err(CoordError::DuplicateParticipant(id));
            }
            for existing in record.participants.values() {
                if (existing.identity.helper_pid == registration.identity.helper_pid
                    && existing.identity.helper_start_time
                        == registration.identity.helper_start_time)
                    || (existing.identity.vmm_pid == registration.identity.vmm_pid
                        && existing.identity.vmm_start_time == registration.identity.vmm_start_time)
                {
                    return Err(CoordError::ProcessAlreadyBound);
                }
            }
            let order = record.next_registration_order;
            record.next_registration_order = record.next_registration_order.wrapping_add(1);
            record.participants.insert(
                id.clone(),
                MemberRecord {
                    identity: registration.identity,
                    reserve_override_mib: registration.reserve_override_mib,
                    registration_order: order,
                    last_refresh_ms: now_ms,
                    last_health_valid_ms: now_ms,
                    last_valid_worker_ms: None,
                    eligible: false,
                    fallback: Some(FallbackReason::Waiting),
                    safe_headroom_bytes: 0,
                    remaining_cap_bytes: 0,
                    health_fresh: false,
                    health_ready: false,
                    worker_pressure: WorkerPressure::Unreadable,
                    worker_updated_at_ms: now_ms,
                    charged_bytes: 0,
                    held_bytes: 0,
                    target_bytes: 0,
                    actual_bytes: 0,
                    pending: None,
                    clearing: false,
                    retire_on_reconcile: false,
                    locked_out: false,
                    cache_reply_active: false,
                    cache_reply_at_ms: None,
                    pressure_streak: 0,
                },
            );
            // A conflicting setting introduced by this join stops grants and
            // requires a clear immediately.
            events.extend(apply_timeouts(record, now_ms));
            let _ = events;
            record.bump();
            member_view(record, &id, now_ms)
        })
    }

    pub(crate) fn refresh(
        &self,
        launch_id: &str,
        refresh: ParticipantRefresh,
        now_ms: u64,
    ) -> Result<MemberView, CoordError> {
        self.with_record_locked(|record| {
            let events = apply_timeouts(record, now_ms);
            let _ = events;
            let member = record.call_member_mut(launch_id)?;
            if refresh.identity != member.identity {
                return Err(CoordError::IdentityMismatch);
            }
            if now_ms < member.last_refresh_ms {
                return Err(CoordError::InvalidSample(
                    "participant refresh clock moved backwards".to_owned(),
                ));
            }
            member.last_refresh_ms = now_ms;
            member.eligible = refresh.eligible;
            member.fallback = refresh.fallback;
            member.safe_headroom_bytes = refresh.safe_headroom_bytes;
            member.remaining_cap_bytes = refresh.remaining_cap_bytes;
            member.health_fresh = refresh.health_fresh;
            member.health_ready = refresh.health_ready;
            if refresh.health_fresh {
                member.last_health_valid_ms = now_ms;
            }
            let pressure = evaluate_worker(member, &refresh.worker);
            member.worker_pressure = pressure;
            member.worker_updated_at_ms = now_ms;
            if pressure != WorkerPressure::Unreadable {
                member.last_valid_worker_ms = Some(now_ms);
            }
            record.bump();
            member_view(record, launch_id, now_ms)
        })
    }

    // -- shared observation ------------------------------------------------

    pub(crate) fn publish_observation(
        &self,
        sampler_launch_id: &str,
        sample: HostSample,
        now_ms: u64,
    ) -> Result<ObservationOutcome, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            if sample.host_boot_id != record.host_boot_id {
                return Err(CoordError::BootMismatch);
            }
            if !record.participants.contains_key(sampler_launch_id) {
                return Err(CoordError::UnknownParticipant(sampler_launch_id.to_owned()));
            }
            validate_host_sample(&sample, now_ms)?;
            if record.settings_conflict() {
                return Err(CoordError::SettingsConflict);
            }

            let interval = sample.interval_start_ms;
            match record.observation.last_interval_start_ms {
                Some(last) if interval == last => {
                    return Ok(ObservationOutcome::DuplicateIgnored {
                        interval_start_ms: interval,
                    });
                }
                Some(last) if interval < last => {
                    return Ok(ObservationOutcome::Outdated {
                        interval_start_ms: interval,
                    });
                }
                _ => {}
            }

            let previous_interval = record.observation.last_interval_start_ms;
            let previous_baseline = record.observation.baseline.clone();

            let continuity_lost_reason = match (previous_interval, &previous_baseline) {
                (None, _) | (_, None) => Some("first"),
                (Some(last), Some(base)) if interval == last + INTERVAL_MS => {
                    if sample.pswpout_pages < base.pswpout_pages
                        || sample.pswpin_pages < base.pswpin_pages
                    {
                        Some("reset")
                    } else {
                        None
                    }
                }
                (Some(_), Some(_)) => Some("gap"),
            };

            if let Some(kind) = continuity_lost_reason {
                record.observation.last_interval_start_ms = Some(interval);
                record.observation.baseline = Some(HostSampleRecord::from(&sample));
                record.observation.last_observation = None;
                record.observation.last_observation_received_ms = Some(now_ms);
                record.shortage.quiet_streak = 0;
                if kind != "first" {
                    // A gap resets pressure streaks but keeps a genuine cache
                    // reply; the next full intervals after that reply still
                    // count. A counter reset invalidates cache evidence too.
                    for participant in record.participants.values_mut() {
                        participant.pressure_streak = 0;
                        if kind == "reset" {
                            participant.cache_reply_active = false;
                            participant.cache_reply_at_ms = None;
                        }
                    }
                }
                record.bump();
                return Ok(match kind {
                    "first" => ObservationOutcome::BaselineEstablished {
                        interval_start_ms: interval,
                    },
                    "reset" => ObservationOutcome::CounterResetBaseline {
                        interval_start_ms: interval,
                    },
                    _ => ObservationOutcome::ContinuityGapBaseline {
                        interval_start_ms: interval,
                    },
                });
            }

            let baseline = record
                .observation
                .baseline
                .as_ref()
                .expect("continuity checked baseline");
            let delta_pswpout = sample.pswpout_pages - baseline.pswpout_pages;
            let delta_pswpin = sample.pswpin_pages - baseline.pswpin_pages;
            let swap_out_bytes = pages_volume_bytes(delta_pswpout, sample.host_page_size);
            let swap_in_bytes = pages_volume_bytes(delta_pswpin, sample.host_page_size);
            let reserve_bytes = record.reserve_bytes(sample.mem_total_bytes)?;
            let deficit_bytes = reserve_bytes.saturating_sub(sample.mem_available_bytes);
            let ceiling_bytes = GROUP_CAP_BYTES.min(deficit_bytes.max(swap_out_bytes));
            let pressure_qualified = delta_pswpout >= SWAP_OUT_PRESSURE_PAGES_PER_INTERVAL
                || (sample.psi_full_avg10_hundredths >= HOST_PSI_PRESSURE_HUNDREDTHS
                    && deficit_bytes >= MIN_DEFICIT_FOR_PSI_BYTES);
            let quiet = delta_pswpout < RELIEF_SWAP_OUT_MAX_PAGES
                && sample.psi_full_avg10_hundredths < HOST_PSI_RELIEF_HUNDREDTHS
                && sample.mem_available_bytes >= reserve_bytes;

            record.observation.baseline = Some(HostSampleRecord::from(&sample));
            record.observation.last_interval_start_ms = Some(interval);

            // Per-guest qualification streak: only full intervals after the
            // guest's own successful cache reply count.
            let mut max_streak = 0u8;
            for participant in record.participants.values_mut() {
                if participant.cache_reply_active
                    && participant.cache_reply_at_ms.is_some_and(|reply_at| {
                        // The delta from previous_interval to interval describes
                        // the full interval ending at `interval`. Exclude any
                        // interval that started before the reply: it straddles
                        // the reply and is not a full interval after it.
                        previous_interval.is_some_and(|prev| prev >= reply_at)
                    })
                {
                    if pressure_qualified {
                        participant.pressure_streak =
                            participant.pressure_streak.saturating_add(1).min(3);
                    } else {
                        participant.pressure_streak = 0;
                    }
                } else {
                    participant.pressure_streak = 0;
                }
                max_streak = max_streak.max(participant.pressure_streak);
            }

            if quiet {
                record.shortage.quiet_streak = record.shortage.quiet_streak.saturating_add(1);
            } else {
                record.shortage.quiet_streak = 0;
            }
            // Sustained relief before any reservation invalidates old cache
            // evidence; a later pressure period needs a fresh reply.
            if record.shortage.quiet_streak >= RELIEF_QUIET_INTERVALS && !record.shortage.active {
                for participant in record.participants.values_mut() {
                    if participant.cache_reply_active || participant.cache_reply_at_ms.is_some() {
                        participant.cache_reply_active = false;
                        participant.cache_reply_at_ms = None;
                        participant.pressure_streak = 0;
                    }
                }
            }

            let view = ObservationView {
                interval_start_ms: interval,
                received_at_ms: now_ms,
                host_mem_total_bytes: sample.mem_total_bytes,
                host_mem_available_bytes: sample.mem_available_bytes,
                reserve_bytes,
                deficit_bytes,
                swap_out_pages: delta_pswpout,
                swap_in_pages: delta_pswpin,
                swap_out_bytes,
                swap_in_bytes,
                psi_full_avg10_hundredths: sample.psi_full_avg10_hundredths,
                ceiling_bytes,
                pressure_qualified,
                quiet,
            };
            record.observation.last_observation = Some(view);
            record.observation.last_observation_received_ms = Some(now_ms);

            let mut relief_clear_issued = false;
            if record.shortage.quiet_streak >= RELIEF_QUIET_INTERVALS
                && record.active_shortage_has_holders()
                && !record.shortage.relief_clear_issued
            {
                relief_clear_issued = clear_all_targets(record);
                if relief_clear_issued {
                    record.shortage.relief_clear_issued = true;
                    // Invalidate queued increases and keep reservations until
                    // each holder reconciles.
                }
            }

            record.bump();
            Ok(ObservationOutcome::Updated {
                interval_start_ms: interval,
                pressure_qualified,
                quiet,
                quiet_streak: record.shortage.quiet_streak,
                reserve_bytes,
                deficit_bytes,
                swap_out_bytes,
                swap_in_bytes,
                ceiling_bytes,
                relief_clear_issued,
                pressure_streak: max_streak,
            })
        })
    }

    pub(crate) fn record_cache_reply(
        &self,
        launch_id: &str,
        now_ms: u64,
    ) -> Result<MemberView, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            let member = record.call_member_mut(launch_id)?;
            member.cache_reply_active = true;
            member.cache_reply_at_ms = Some(now_ms);
            member.pressure_streak = 0;
            record.bump();
            member_view(record, launch_id, now_ms)
        })
    }

    /// A new release attempt, an error, timeout or superseded reply clears
    /// the qualification; only a fresh successful reply can set it again.
    pub(crate) fn invalidate_cache_reply(
        &self,
        launch_id: &str,
        now_ms: u64,
    ) -> Result<MemberView, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            let member = record.call_member_mut(launch_id)?;
            if member.cache_reply_active || member.cache_reply_at_ms.is_some() {
                member.cache_reply_active = false;
                member.cache_reply_at_ms = None;
                member.pressure_streak = 0;
                record.bump();
            }
            member_view(record, launch_id, now_ms)
        })
    }

    // -- budget and turn ---------------------------------------------------

    pub(crate) fn try_reserve_increase(
        &self,
        launch_id: &str,
        now_ms: u64,
    ) -> Result<GrantDecision, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            let member = record.call_member(launch_id)?;

            if record.settings_conflict() {
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::IncompatibleSettings,
                });
            }
            if record.membership_stale_ms(now_ms) >= COORD_UPDATE_CLEAR_MS {
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::UnavailableCoordination,
                });
            }
            if record.shortage.cutoff_triggered {
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::MaximumHold,
                });
            }
            if let Some(age) = record.observation_age_ms(now_ms)
                && age >= COORD_UPDATE_FREEZE_MS
                && record.observation.last_observation_received_ms.is_some()
            {
                // Missing current interval freezes increases; at 2 s the
                // timeout sweep has already requested clears.
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::UnavailableCoordination,
                });
            }
            if record.membership_stale_ms(now_ms) >= COORD_UPDATE_FREEZE_MS
                && record.membership_stale_ms(now_ms) < COORD_UPDATE_CLEAR_MS
            {
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::UnavailableCoordination,
                });
            }
            if record.shortage.relief_clear_issued {
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::Waiting,
                });
            }
            if member.locked_out {
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::SafetyLockout,
                });
            }
            if member.clearing || record.any_clearing() {
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::UnreconciledGrant,
                });
            }
            if record.any_pending() {
                return Ok(GrantDecision::Waiting {
                    reason: FallbackReason::Waiting,
                });
            }
            if !member.cache_reply_active {
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::MissingCacheReply,
                });
            }
            if !member.eligible {
                return Ok(GrantDecision::Blocked {
                    reason: member.fallback.unwrap_or(FallbackReason::Waiting),
                });
            }
            if member.worker_pressure == WorkerPressure::Unreadable {
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::UnreadableWorkerPressure,
                });
            }
            if member.worker_pressure == WorkerPressure::BelowThreshold {
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::LowWorkerPressure,
                });
            }
            if !record.observation_required_fresh(now_ms) {
                return Ok(GrantDecision::Blocked {
                    reason: FallbackReason::Waiting,
                });
            }
            let view_interval_ms = record
                .observation
                .last_observation
                .as_ref()
                .expect("fresh observation checked")
                .interval_start_ms;
            if record.consumed_observation_interval_ms == Some(view_interval_ms)
                || record
                    .last_settlement_interval_ms
                    .is_some_and(|settled| view_interval_ms <= settled)
            {
                return Ok(GrantDecision::Waiting {
                    reason: FallbackReason::Waiting,
                });
            }

            // Round-robin among eligible participants in registration order,
            // starting after the last recipient. Sampler and lock order do not
            // influence this.
            let next = select_turn_recipient(record, now_ms);
            let Some(next_id) = next else {
                return Ok(GrantDecision::Waiting {
                    reason: FallbackReason::Waiting,
                });
            };
            if next_id != launch_id {
                return Ok(GrantDecision::NotTurn {
                    next: Some(next_id),
                });
            }

            // The selected recipient must have pressure_streak>=3 (checked by
            // select), health fresh and ready, and sufficient headroom.
            if !member.health_fresh
                || !member.health_ready
                || now_ms.saturating_sub(member.last_health_valid_ms) >= COORD_UPDATE_CLEAR_MS
            {
                return Ok(GrantDecision::Waiting {
                    reason: FallbackReason::Waiting,
                });
            }
            let capacity = member.safe_headroom_bytes.min(member.remaining_cap_bytes);
            let room = record.room_bytes();
            let raw_increment = room.min(super::MAX_TURN_BYTES).min(capacity);
            let increment = raw_increment / PAGE_SIZE_BYTES * PAGE_SIZE_BYTES;
            if increment == 0 {
                return Ok(GrantDecision::Waiting {
                    reason: FallbackReason::Waiting,
                });
            }

            // First reservation starts the non-renewable hold limit. Grants
            // need at least 15 seconds remaining before the 180-second cutoff.
            let deadline_ms = match record.shortage.deadline_ms {
                Some(deadline) => {
                    if now_ms >= deadline {
                        return Ok(GrantDecision::Blocked {
                            reason: FallbackReason::MaximumHold,
                        });
                    }
                    if deadline.saturating_sub(now_ms) < GROUP_CUTOFF_MIN_REMAINING_MS {
                        return Ok(GrantDecision::Blocked {
                            reason: FallbackReason::MaximumHold,
                        });
                    }
                    deadline
                }
                None => {
                    let deadline = now_ms.saturating_add(GROUP_MAX_HOLD_MS);
                    record.shortage.active = true;
                    record.shortage.started_at_ms = Some(now_ms);
                    record.shortage.deadline_ms = Some(deadline);
                    deadline
                }
            };

            let sequence = record.next_grant_sequence.wrapping_add(1);
            record.next_grant_sequence = sequence;
            let grant_id = GrantId {
                record_nonce: record.record_nonce,
                sequence,
            };
            let member = record.call_member_mut(launch_id)?;
            let absolute_target_bytes = member
                .held_bytes
                .checked_add(increment)
                .ok_or_else(|| CoordError::InvalidGrant("target bytes overflow".to_owned()))?;
            let pending = PendingGrant {
                grant_id,
                increment_bytes: increment,
                absolute_target_bytes,
                observation_interval_ms: view_interval_ms,
                accepted_at_ms: now_ms,
                completion_deadline_ms: now_ms.saturating_add(COMPLETION_DEADLINE_MS),
                hold_deadline_ms: deadline_ms,
                delivered_at_ms: None,
            };
            member.charged_bytes = member
                .charged_bytes
                .checked_add(increment)
                .ok_or_else(|| CoordError::InvalidGrant("charge exceeds u64".to_owned()))?;
            member.pending = Some(pending.clone());
            record.last_recipient = Some(launch_id.to_owned());
            record.consumed_observation_interval_ms = Some(view_interval_ms);
            record.bump();
            Ok(GrantDecision::Granted(pending))
        })
    }

    /// Cancel a pending grant that was reserved but never delivered. The
    /// charge is released only while delivery is still known not to have
    /// happened; a delivered uncertain grant stays charged.
    pub(crate) fn cancel_pending(
        &self,
        launch_id: &str,
        grant_id: GrantId,
        now_ms: u64,
    ) -> Result<bool, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            let Some(member) = record.participants.get_mut(launch_id) else {
                return Err(CoordError::UnknownParticipant(launch_id.to_owned()));
            };
            let Some(pending) = member.pending.as_ref() else {
                return Ok(false);
            };
            if pending.grant_id != grant_id || pending.delivered_at_ms.is_some() {
                return Ok(false);
            }
            let increment = pending.increment_bytes;
            member.pending = None;
            member.charged_bytes = member.charged_bytes.saturating_sub(increment);
            record.bump();
            Ok(true)
        })
    }

    pub(crate) fn deliver_grant(
        &self,
        launch_id: &str,
        grant_id: GrantId,
        now_ms: u64,
    ) -> Result<DeliverOutcome, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            let Some(member) = record.participants.get(launch_id) else {
                return Err(CoordError::UnknownParticipant(launch_id.to_owned()));
            };
            let Some(pending) = member.pending.clone() else {
                return Ok(DeliverOutcome::Rejected {
                    reason: FallbackReason::UnreconciledGrant,
                });
            };
            if pending.grant_id != grant_id {
                return Ok(DeliverOutcome::Rejected {
                    reason: FallbackReason::UnreconciledGrant,
                });
            }
            if pending.delivered_at_ms.is_some() {
                // Repeating a set cannot add pages or restart a timer.
                return Ok(DeliverOutcome::Delivered(DeliveredGrant {
                    launch_id: launch_id.to_owned(),
                    grant_id,
                    absolute_target_bytes: pending.absolute_target_bytes,
                    target_pages: pending.absolute_target_bytes / PAGE_SIZE_BYTES,
                    accepted_at_ms: pending.accepted_at_ms,
                    completion_deadline_ms: pending.completion_deadline_ms,
                    hold_deadline_ms: pending.hold_deadline_ms,
                    redelivery: true,
                }));
            }
            let reason = if record.settings_conflict() {
                Some(FallbackReason::IncompatibleSettings)
            } else if record.shortage.cutoff_triggered {
                Some(FallbackReason::MaximumHold)
            } else if record.shortage.relief_clear_issued {
                Some(FallbackReason::Waiting)
            } else if member.locked_out {
                Some(FallbackReason::SafetyLockout)
            } else if member.clearing {
                Some(FallbackReason::UnreconciledGrant)
            } else if record.membership_stale_ms(now_ms) >= COORD_UPDATE_FREEZE_MS
                || record
                    .observation_age_ms(now_ms)
                    .is_some_and(|age| age >= COORD_UPDATE_FREEZE_MS)
                || !record.observation_required_fresh(now_ms)
            {
                Some(FallbackReason::UnavailableCoordination)
            } else if !member.eligible || !member.health_fresh || !member.health_ready {
                Some(member.fallback.unwrap_or(FallbackReason::Waiting))
            } else if member.worker_pressure == WorkerPressure::Unreadable {
                Some(FallbackReason::UnreadableWorkerPressure)
            } else if member.worker_pressure == WorkerPressure::BelowThreshold {
                Some(FallbackReason::LowWorkerPressure)
            } else if now_ms.saturating_sub(member.last_health_valid_ms) >= COORD_UPDATE_CLEAR_MS
                || member.safe_headroom_bytes.min(member.remaining_cap_bytes)
                    < pending.increment_bytes
            {
                Some(FallbackReason::Waiting)
            } else if now_ms >= pending.completion_deadline_ms
                || now_ms >= pending.hold_deadline_ms
                || pending.hold_deadline_ms.saturating_sub(now_ms) < GROUP_CUTOFF_MIN_REMAINING_MS
            {
                Some(FallbackReason::MaximumHold)
            } else {
                None
            };
            if let Some(reason) = reason {
                // A failed recheck cancels the pending grant but keeps the
                // uncertain charge until recovery/exit reconciliation.
                if let Some(member) = record.participants.get_mut(launch_id) {
                    if member
                        .pending
                        .as_ref()
                        .is_some_and(|p| p.grant_id == grant_id && p.delivered_at_ms.is_none())
                    {
                        member.pending = None;
                    }
                    if member.target_bytes != 0 {
                        member.target_bytes = 0;
                    }
                    if member.charged_bytes > 0 && !member.clearing {
                        member.clearing = true;
                    }
                }
                record.bump();
                return Ok(DeliverOutcome::Rejected { reason });
            }

            let member = record.call_member_mut(launch_id)?;
            let pending = member.pending.as_mut().expect("pending checked");
            pending.delivered_at_ms = Some(now_ms);
            let absolute_target_bytes = pending.absolute_target_bytes;
            let accepted_at_ms = pending.accepted_at_ms;
            let completion_deadline_ms = pending.completion_deadline_ms;
            let hold_deadline_ms = pending.hold_deadline_ms;
            member.target_bytes = absolute_target_bytes;
            record.bump();
            Ok(DeliverOutcome::Delivered(DeliveredGrant {
                launch_id: launch_id.to_owned(),
                grant_id,
                absolute_target_bytes,
                target_pages: absolute_target_bytes / PAGE_SIZE_BYTES,
                accepted_at_ms,
                completion_deadline_ms,
                hold_deadline_ms,
                redelivery: false,
            }))
        })
    }

    pub(crate) fn record_actual(
        &self,
        launch_id: &str,
        actual_bytes: u64,
        now_ms: u64,
    ) -> Result<MemberView, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            let member = record.call_member_mut(launch_id)?;
            if !actual_bytes.is_multiple_of(PAGE_SIZE_BYTES) {
                return Err(CoordError::InvalidActual(
                    "actual bytes must be page aligned".to_owned(),
                ));
            }
            if actual_bytes > member.target_bytes {
                return Err(CoordError::InvalidActual(format!(
                    "actual {actual_bytes} exceeds target {}",
                    member.target_bytes
                )));
            }
            if member.target_bytes == 0 && actual_bytes != 0 {
                return Err(CoordError::StaleActual);
            }
            if actual_bytes != member.actual_bytes {
                member.actual_bytes = actual_bytes;
                record.bump();
            }
            member_view(record, launch_id, now_ms)
        })
    }

    pub(crate) fn complete_grant(
        &self,
        launch_id: &str,
        grant_id: GrantId,
        actual_bytes: u64,
        now_ms: u64,
    ) -> Result<CompletionOutcome, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            let Some(member) = record.participants.get(launch_id) else {
                return Err(CoordError::UnknownParticipant(launch_id.to_owned()));
            };
            let Some(pending) = member.pending.as_ref() else {
                return Ok(CompletionOutcome::RejectedStale);
            };
            if pending.grant_id != grant_id || pending.delivered_at_ms.is_none() {
                return Ok(CompletionOutcome::RejectedStale);
            }
            if member.locked_out || member.clearing || member.target_bytes == 0 {
                return Ok(CompletionOutcome::RejectedStale);
            }
            if now_ms >= pending.completion_deadline_ms {
                return Ok(CompletionOutcome::RejectedStale);
            }
            if !actual_bytes.is_multiple_of(PAGE_SIZE_BYTES)
                || actual_bytes != pending.absolute_target_bytes
                || actual_bytes != member.target_bytes
            {
                return Ok(CompletionOutcome::RejectedIncomplete {
                    grant_id,
                    actual_bytes,
                    target_bytes: pending.absolute_target_bytes,
                });
            }
            let member = record.call_member_mut(launch_id)?;
            let pending = member.pending.take().expect("pending checked");
            let absolute_target_bytes = pending.absolute_target_bytes;
            member.held_bytes = absolute_target_bytes;
            member.actual_bytes = absolute_target_bytes;
            member.target_bytes = absolute_target_bytes;
            // Charge is unchanged: pending transfers to held without adding
            // again. A fresh interval is required after settlement.
            record.last_settlement_interval_ms = Some(Record::current_interval_start_ms(now_ms));
            record.bump();
            Ok(CompletionOutcome::Completed {
                grant_id,
                absolute_target_bytes,
            })
        })
    }

    // -- clearing, reconciliation, exit ------------------------------------

    pub(crate) fn clear_participant(
        &self,
        launch_id: &str,
        cause: ClearCause,
        now_ms: u64,
    ) -> Result<ClearDirective, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            let member = record.call_member_mut(launch_id)?;
            let invalidated_grant = member.pending.as_ref().map(|p| p.grant_id);
            let locked_out = cause.locks_out();
            let retire = cause.retires();
            let mut changed = false;
            if member.pending.take().is_some() {
                changed = true;
            }
            if member.target_bytes != 0 {
                member.target_bytes = 0;
                changed = true;
            }
            if member.charged_bytes > 0 && !member.clearing {
                member.clearing = true;
                changed = true;
            }
            if locked_out && !member.locked_out {
                member.locked_out = true;
                changed = true;
            }
            if retire && !member.retire_on_reconcile {
                member.retire_on_reconcile = true;
                changed = true;
            }
            let clearing = member.clearing;
            let locked_out_now = member.locked_out;
            if changed {
                record.bump();
            }
            Ok(ClearDirective {
                launch_id: launch_id.to_owned(),
                cause,
                invalidated_grant,
                locked_out: locked_out_now,
                clearing,
            })
        })
    }

    pub(crate) fn deliver_cleared(
        &self,
        launch_id: &str,
        now_ms: u64,
    ) -> Result<DeliveredClear, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            let member = record.call_member_mut(launch_id)?;
            let grant_invalidated = member.pending.as_ref().map(|p| p.grant_id);
            member.pending = None;
            member.target_bytes = 0;
            record.bump();
            Ok(DeliveredClear {
                launch_id: launch_id.to_owned(),
                target_bytes: 0,
                grant_invalidated,
            })
        })
    }

    pub(crate) fn reconcile_recovered(
        &self,
        launch_id: &str,
        evidence: &RecoveryEvidence,
        now_ms: u64,
    ) -> Result<ReconciliationOutcome, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            let member = record.call_member(launch_id)?;
            if !member.clearing {
                return Ok(ReconciliationOutcome::NotClearing);
            }
            if let Err(err) = evidence.verify() {
                return Ok(ReconciliationOutcome::NotVerified(err));
            }
            let member = record.call_member_mut(launch_id)?;
            let bytes = member.charged_bytes;
            let retire = member.retire_on_reconcile;
            member.charged_bytes = 0;
            member.held_bytes = 0;
            member.target_bytes = 0;
            member.actual_bytes = 0;
            member.pending = None;
            member.clearing = false;
            member.retire_on_reconcile = false;
            // locked_out deliberately survives reconciliation and reset.
            if retire {
                record.retired_bytes = record.retired_bytes.saturating_add(bytes);
            }
            record.bump();
            Ok(if retire {
                ReconciliationOutcome::Retired { bytes }
            } else {
                ReconciliationOutcome::Released { bytes }
            })
        })
    }

    pub(crate) fn record_verified_exit(
        &self,
        launch_id: &str,
        identity: &MemberIdentity,
        verified_exit: bool,
        now_ms: u64,
    ) -> Result<ExitOutcome, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            let member = record.call_member(launch_id)?;
            if !verified_exit || member.identity != *identity {
                return Err(CoordError::IdentityMismatch);
            }
            let member = record
                .participants
                .remove(launch_id)
                .expect("member checked");
            let bytes = member.charged_bytes;
            if member.retire_on_reconcile {
                record.retired_bytes = record.retired_bytes.saturating_add(bytes);
            }
            // A verified VMM exit resolves an abandoned reservation without
            // proving guest recovery; it is not credited as success.
            if record.last_recipient.as_deref() == Some(launch_id) {
                // Keep the marker as a position; select_turn handles absence by
                // starting at registration order 0.
            }
            record.bump();
            Ok(if member.retire_on_reconcile {
                ExitOutcome::Retired { bytes }
            } else {
                ExitOutcome::Released { bytes }
            })
        })
    }

    // -- periodic timeout sweep --------------------------------------------

    pub(crate) fn tick(&self, now_ms: u64) -> Result<Vec<CoordEvent>, CoordError> {
        self.with_record_locked(|record| {
            let mut events = apply_timeouts(record, now_ms);
            if maybe_end_shortage_locked(record, now_ms)? {
                events.push(CoordEvent::ShortageEnded);
            }
            Ok(events)
        })
    }

    pub(crate) fn try_end_shortage(&self, now_ms: u64) -> Result<ShortageEndOutcome, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            if !record.shortage.active {
                return Ok(ShortageEndOutcome::NotActive);
            }
            if let Some(reason) = shortage_end_blocker(record, now_ms) {
                return Ok(ShortageEndOutcome::NotYet { reason });
            }
            end_shortage_locked(record);
            record.bump();
            Ok(ShortageEndOutcome::Ended)
        })
    }

    // -- read views --------------------------------------------------------

    pub(crate) fn snapshot(&self, now_ms: u64) -> Result<GroupSnapshot, CoordError> {
        self.with_record_locked(|record| {
            let mut events = apply_timeouts(record, now_ms);
            if maybe_end_shortage_locked(record, now_ms)? {
                events.push(CoordEvent::ShortageEnded);
            }
            let _ = events;
            Ok(group_snapshot(record, now_ms))
        })
    }

    pub(crate) fn member_snapshot(
        &self,
        launch_id: &str,
        now_ms: u64,
    ) -> Result<MemberView, CoordError> {
        self.with_record_locked(|record| {
            let _ = apply_timeouts(record, now_ms);
            member_view(record, launch_id, now_ms)
        })
    }
}

fn coord_io(context: &str, err: io::Error) -> CoordError {
    CoordError::Io(format!("{context}: {err}"))
}

fn map_record_io(context: &str, err: io::Error) -> CoordError {
    match err.raw_os_error() {
        Some(libc::ELOOP) | Some(libc::ENOTDIR) => {
            CoordError::UnsafeFile(format!("{context}: {err}"))
        }
        _ => CoordError::Io(format!("{context}: {err}")),
    }
}

fn pages_volume_bytes(pages: u64, page_size: u64) -> u64 {
    (pages as u128 * page_size as u128).min(u64::MAX as u128) as u64
}

fn validate_host_sample(sample: &HostSample, now_ms: u64) -> Result<(), CoordError> {
    if sample.host_page_size == 0 {
        return Err(CoordError::InvalidSample(
            "host page size must be nonzero".to_owned(),
        ));
    }
    if sample.mem_total_bytes == 0 {
        return Err(CoordError::InvalidSample(
            "host MemTotal must be nonzero".to_owned(),
        ));
    }
    if sample.mem_available_bytes > sample.mem_total_bytes {
        return Err(CoordError::InvalidSample(
            "host MemAvailable exceeds MemTotal".to_owned(),
        ));
    }
    if !sample.interval_start_ms.is_multiple_of(INTERVAL_MS) {
        return Err(CoordError::InvalidSample(
            "observation interval must align to 1000 ms".to_owned(),
        ));
    }
    if now_ms < sample.interval_start_ms {
        return Err(CoordError::InvalidSample(
            "observation received before its interval started".to_owned(),
        ));
    }
    if now_ms >= sample.interval_start_ms + INTERVAL_MS {
        return Err(CoordError::InvalidSample(
            "observation arrived late for its interval".to_owned(),
        ));
    }
    Ok(())
}

fn evaluate_worker(member: &MemberRecord, sample: &WorkerEvidenceSample) -> WorkerPressure {
    if sample.vmm_pid != member.identity.vmm_pid
        || sample.vmm_start_time != member.identity.vmm_start_time
    {
        return WorkerPressure::Unreadable;
    }
    let swap = sample.net_swap_growth_bytes_per_sec;
    let psi = if sample.cgroup_verified_dedicated {
        sample.cgroup_psi_full_avg10_hundredths
    } else {
        None
    };
    // Either worker signal may independently qualify or report low pressure.
    // Only a missing/invalid reading is unreadable.
    if swap.is_none() && psi.is_none() {
        return WorkerPressure::Unreadable;
    }
    let swap_qualifies = swap.is_some_and(|bytes| bytes >= WORKER_SWAP_MIN_BYTES_PER_SEC);
    let psi_qualifies = psi.is_some_and(|value| value >= WORKER_PSI_MIN_HUNDREDTHS);
    if swap_qualifies || psi_qualifies {
        WorkerPressure::Qualifying
    } else {
        WorkerPressure::BelowThreshold
    }
}

fn member_fresh_for_turn(member: &MemberRecord, now_ms: u64) -> bool {
    if member.locked_out
        || member.clearing
        || member.pending.is_some()
        || !member.eligible
        || !member.health_fresh
        || !member.health_ready
        || !member.cache_reply_active
        || member.pressure_streak < 3
        || member.worker_pressure != WorkerPressure::Qualifying
    {
        return false;
    }
    if now_ms.saturating_sub(member.last_health_valid_ms) >= COORD_UPDATE_CLEAR_MS {
        return false;
    }
    if let Some(last) = member.last_valid_worker_ms
        && now_ms.saturating_sub(last) >= COORD_UPDATE_CLEAR_MS
    {
        return false;
    }
    member.safe_headroom_bytes.min(member.remaining_cap_bytes) >= PAGE_SIZE_BYTES
}

fn select_turn_recipient(record: &Record, now_ms: u64) -> Option<String> {
    if record.any_pending() || record.any_clearing() {
        return None;
    }
    let mut ordered: Vec<&MemberRecord> = record.participants.values().collect();
    ordered.sort_by_key(|member| member.registration_order);
    if ordered.is_empty() {
        return None;
    }
    let start = record
        .last_recipient
        .as_ref()
        .and_then(|last| ordered.iter().position(|m| &m.identity.launch_id == last))
        .map(|index| (index + 1) % ordered.len())
        .unwrap_or(0);
    for offset in 0..ordered.len() {
        let candidate = ordered[(start + offset) % ordered.len()];
        if member_fresh_for_turn(candidate, now_ms) {
            return Some(candidate.identity.launch_id.clone());
        }
    }
    None
}

fn clear_all_targets(record: &mut Record) -> bool {
    let mut changed = false;
    for member in record.participants.values_mut() {
        if member.pending.take().is_some() {
            changed = true;
        }
        if member.target_bytes != 0 {
            member.target_bytes = 0;
            changed = true;
        }
        if member.charged_bytes > 0 && !member.clearing {
            member.clearing = true;
            changed = true;
        }
    }
    changed
}

fn apply_timeouts(record: &mut Record, now_ms: u64) -> Vec<CoordEvent> {
    let mut events = Vec::new();
    let mut changed = false;

    // Settings conflict detection and immediate clear.
    let conflict = record.settings_conflict();
    if conflict != record.settings_conflict_active {
        record.settings_conflict_active = conflict;
        changed = true;
        if conflict {
            events.push(CoordEvent::SettingsConflict);
        }
    }
    if conflict && clear_all_targets(record) {
        changed = true;
    }

    // 180-second maximum hold: clearing takes precedence over completion.
    if let Some(deadline) = record.shortage.deadline_ms
        && !record.shortage.cutoff_triggered
        && now_ms >= deadline
    {
        record.shortage.cutoff_triggered = true;
        clear_all_targets(record);
        events.push(CoordEvent::MaximumHoldCutoff);
        changed = true;
    }

    // Pending grants have 15 seconds from acceptance; retries cannot renew.
    let pending_timeouts: Vec<(String, u64)> = record
        .participants
        .iter()
        .filter_map(|(id, member)| {
            member
                .pending
                .as_ref()
                .filter(|pending| now_ms >= pending.completion_deadline_ms)
                .map(|_| (id.clone(), now_ms))
        })
        .collect();
    for (id, _) in pending_timeouts {
        if let Some(member) = record.participants.get_mut(&id) {
            let had = member.pending.take().is_some();
            if member.target_bytes != 0 {
                member.target_bytes = 0;
                changed = true;
            }
            if member.charged_bytes > 0 && !member.clearing {
                member.clearing = true;
                changed = true;
            }
            if !member.locked_out {
                member.locked_out = true;
                changed = true;
            }
            if !member.retire_on_reconcile {
                member.retire_on_reconcile = true;
                changed = true;
            }
            if had {
                changed = true;
                events.push(CoordEvent::CompletionTimeout { launch_id: id });
            }
        }
    }

    // Missing participant update: freeze at 1 s, clear at 2 s. Unknown
    // liveness never releases a reservation and never proves exit.
    let stale_ms = record.membership_stale_ms(now_ms);
    if stale_ms >= COORD_UPDATE_CLEAR_MS && !record.participants.is_empty() {
        if !record.coordination_lost_active {
            record.coordination_lost_active = true;
            changed = true;
            events.push(CoordEvent::CoordinationUnavailable);
        }
        if clear_all_targets(record) {
            changed = true;
        }
    } else if stale_ms >= COORD_UPDATE_FREEZE_MS && record.coordination_lost_active {
        // Still frozen; no new event.
    } else if stale_ms < COORD_UPDATE_FREEZE_MS && record.coordination_lost_active {
        record.coordination_lost_active = false;
        changed = true;
    }

    // Missing shared host observation: same freeze/clear timing.
    if let Some(age) = record.observation_age_ms(now_ms)
        && age >= COORD_UPDATE_CLEAR_MS
    {
        if !record.observation_lost_active {
            record.observation_lost_active = true;
            changed = true;
            events.push(CoordEvent::MissingHostObservation);
        }
        if clear_all_targets(record) {
            changed = true;
        }
    } else if record
        .observation_age_ms(now_ms)
        .is_some_and(|age| age < COORD_UPDATE_FREEZE_MS)
        && record.observation_lost_active
    {
        record.observation_lost_active = false;
        changed = true;
    }

    // Lost guest health or unreadable worker evidence during inflation clears
    // the affected target and locks the launch out.
    let lost_evidence: Vec<String> = record
        .participants
        .iter()
        .filter_map(|(id, member)| {
            if !member.has_inflation() || member.locked_out {
                return None;
            }
            let health_lost = !member.health_fresh
                && now_ms.saturating_sub(member.last_health_valid_ms) >= COORD_UPDATE_CLEAR_MS;
            let worker_lost = member.worker_pressure == WorkerPressure::Unreadable
                && member
                    .last_valid_worker_ms
                    .map(|last| now_ms.saturating_sub(last) >= COORD_UPDATE_CLEAR_MS)
                    .unwrap_or(false);
            (health_lost || worker_lost).then(|| id.clone())
        })
        .collect();
    for id in lost_evidence {
        if let Some(member) = record.participants.get_mut(&id) {
            let _ = member.pending.take();
            member.target_bytes = 0;
            if member.charged_bytes > 0 {
                member.clearing = true;
            }
            member.locked_out = true;
            member.retire_on_reconcile = true;
            events.push(CoordEvent::LostEvidence { launch_id: id });
            changed = true;
        }
    }

    if changed {
        record.bump();
    }
    events
}

fn shortage_end_blocker(record: &Record, now_ms: u64) -> Option<FallbackReason> {
    if record
        .participants
        .values()
        .any(|member| member.clearing || member.charged_bytes != 0 || member.pending.is_some())
    {
        return Some(FallbackReason::UnreconciledGrant);
    }
    if record.settings_conflict() {
        return Some(FallbackReason::IncompatibleSettings);
    }
    let Some(view) = &record.observation.last_observation else {
        return Some(FallbackReason::UnavailableCoordination);
    };
    if !view.quiet || record.shortage.quiet_streak < RELIEF_QUIET_INTERVALS {
        return Some(FallbackReason::Waiting);
    }
    if record
        .observation_age_ms(now_ms)
        .is_none_or(|age| age >= COORD_UPDATE_CLEAR_MS)
    {
        return Some(FallbackReason::UnavailableCoordination);
    }
    None
}

fn maybe_end_shortage_locked(record: &mut Record, now_ms: u64) -> Result<bool, CoordError> {
    if !record.shortage.active {
        return Ok(false);
    }
    if shortage_end_blocker(record, now_ms).is_some() {
        return Ok(false);
    }
    end_shortage_locked(record);
    record.bump();
    Ok(true)
}

fn end_shortage_locked(record: &mut Record) {
    record.shortage_epoch = record.shortage_epoch.wrapping_add(1);
    record.shortage = ShortageState::default();
    record.retired_bytes = 0;
    record.last_settlement_interval_ms = None;
    record.consumed_observation_interval_ms = None;
    for member in record.participants.values_mut() {
        member.cache_reply_active = false;
        member.cache_reply_at_ms = None;
        member.pressure_streak = 0;
        // locked_out deliberately survives reset.
    }
}

// ---------------------------------------------------------------------------
// Serializable read views
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct GroupSnapshot {
    pub(crate) generation: u64,
    pub(crate) shortage_epoch: u64,
    pub(crate) shortage_active: bool,
    pub(crate) shortage_deadline_ms: Option<u64>,
    pub(crate) cutoff_triggered: bool,
    pub(crate) quiet_streak: u32,
    pub(crate) retired_bytes: u64,
    pub(crate) total_charged_bytes: u64,
    pub(crate) ceiling_bytes: u64,
    pub(crate) deficit_bytes: u64,
    pub(crate) swap_out_bytes: u64,
    pub(crate) room_bytes: u64,
    pub(crate) pressure_qualified: bool,
    pub(crate) quiet: bool,
    pub(crate) settings_conflict: bool,
    pub(crate) participants: Vec<MemberView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct MemberView {
    pub(crate) launch_id: String,
    pub(crate) identity: MemberIdentity,
    pub(crate) registration_order: u64,
    pub(crate) last_refresh_ms: u64,
    pub(crate) charged_bytes: u64,
    pub(crate) held_bytes: u64,
    pub(crate) target_bytes: u64,
    pub(crate) actual_bytes: u64,
    pub(crate) pending: Option<PendingGrant>,
    pub(crate) clearing: bool,
    pub(crate) locked_out: bool,
    pub(crate) retire_on_reconcile: bool,
    pub(crate) eligible: bool,
    pub(crate) fallback: Option<FallbackReason>,
    pub(crate) effective_fallback: Option<FallbackReason>,
    pub(crate) safe_headroom_bytes: u64,
    pub(crate) remaining_cap_bytes: u64,
    pub(crate) health_fresh: bool,
    pub(crate) health_ready: bool,
    pub(crate) worker_pressure: WorkerPressure,
    pub(crate) cache_reply_active: bool,
    pub(crate) pressure_streak: u8,
}

fn effective_fallback(
    record: &Record,
    member: &MemberRecord,
    now_ms: u64,
) -> Option<FallbackReason> {
    if member.locked_out {
        return Some(FallbackReason::SafetyLockout);
    }
    if record.shortage.cutoff_triggered {
        return Some(FallbackReason::MaximumHold);
    }
    if record.settings_conflict() {
        return Some(FallbackReason::IncompatibleSettings);
    }
    if member.clearing {
        return Some(FallbackReason::UnreconciledGrant);
    }
    if record.membership_stale_ms(now_ms) >= COORD_UPDATE_FREEZE_MS
        || record
            .observation_age_ms(now_ms)
            .is_some_and(|age| age >= COORD_UPDATE_FREEZE_MS)
    {
        return Some(FallbackReason::UnavailableCoordination);
    }
    if !member.eligible {
        return Some(member.fallback.unwrap_or(FallbackReason::Waiting));
    }
    if !member.cache_reply_active {
        return Some(FallbackReason::MissingCacheReply);
    }
    match member.worker_pressure {
        WorkerPressure::Unreadable => return Some(FallbackReason::UnreadableWorkerPressure),
        WorkerPressure::BelowThreshold => return Some(FallbackReason::LowWorkerPressure),
        WorkerPressure::Qualifying => {}
    }
    Some(FallbackReason::Waiting)
}

fn member_view(record: &Record, launch_id: &str, now_ms: u64) -> Result<MemberView, CoordError> {
    let member = record.call_member(launch_id)?;
    Ok(MemberView {
        launch_id: launch_id.to_owned(),
        identity: member.identity.clone(),
        registration_order: member.registration_order,
        last_refresh_ms: member.last_refresh_ms,
        charged_bytes: member.charged_bytes,
        held_bytes: member.held_bytes,
        target_bytes: member.target_bytes,
        actual_bytes: member.actual_bytes,
        pending: member.pending.clone(),
        clearing: member.clearing,
        locked_out: member.locked_out,
        retire_on_reconcile: member.retire_on_reconcile,
        eligible: member.eligible,
        fallback: member.fallback,
        effective_fallback: effective_fallback(record, member, now_ms),
        safe_headroom_bytes: member.safe_headroom_bytes,
        remaining_cap_bytes: member.remaining_cap_bytes,
        health_fresh: member.health_fresh,
        health_ready: member.health_ready,
        worker_pressure: member.worker_pressure,
        cache_reply_active: member.cache_reply_active,
        pressure_streak: member.pressure_streak,
    })
}

fn group_snapshot(record: &Record, now_ms: u64) -> GroupSnapshot {
    let participants = record
        .participants
        .keys()
        .filter_map(|id| member_view(record, id, now_ms).ok())
        .map(|mut view| {
            let member = record
                .participants
                .get(&view.launch_id)
                .expect("member exists");
            view.effective_fallback = effective_fallback(record, member, now_ms);
            view
        })
        .collect();
    let (ceiling_bytes, deficit_bytes, swap_out_bytes, pressure_qualified, quiet) =
        match &record.observation.last_observation {
            Some(view) => (
                view.ceiling_bytes,
                view.deficit_bytes,
                view.swap_out_bytes,
                view.pressure_qualified,
                view.quiet,
            ),
            None => (0, 0, 0, false, false),
        };
    GroupSnapshot {
        generation: record.generation,
        shortage_epoch: record.shortage_epoch,
        shortage_active: record.shortage.active,
        shortage_deadline_ms: record.shortage.deadline_ms,
        cutoff_triggered: record.shortage.cutoff_triggered,
        quiet_streak: record.shortage.quiet_streak,
        retired_bytes: record.retired_bytes,
        total_charged_bytes: record.total_charged_bytes(),
        ceiling_bytes,
        deficit_bytes,
        swap_out_bytes,
        room_bytes: record.room_bytes(),
        pressure_qualified,
        quiet,
        settings_conflict: record.settings_conflict(),
        participants,
    }
}

// Keep imports used for tests/tooling.
#[allow(dead_code)]
fn _unused_file_type_check(file: &File) -> bool {
    file.metadata()
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
}

#[allow(dead_code)]
fn _unused_default_dir() -> u32 {
    current_euid()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::session::balloon::MIB_BYTES;
    use crate::runtime::session::balloon::health::RecoveryEvidence;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const MIB: u64 = MIB_BYTES;
    const HOST_TOTAL: u64 = 20480 * MIB;

    fn make_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn identity(launch: &str, boot: &str, uid: u32, pid: u32) -> MemberIdentity {
        MemberIdentity {
            host_boot_id: boot.to_owned(),
            host_uid: uid,
            launch_id: launch.to_owned(),
            helper_pid: pid,
            helper_start_time: 1000 + pid as u64,
            vmm_pid: pid + 100,
            vmm_start_time: 2000 + pid as u64,
            device_generation: 1,
        }
    }

    fn registration(launch: &str, boot: &str, uid: u32, pid: u32) -> Registration {
        Registration {
            identity: identity(launch, boot, uid, pid),
            mode: BalloonMode::Auto,
            reserve_override_mib: None,
        }
    }

    fn qualifying_worker(identity: &MemberIdentity) -> WorkerEvidenceSample {
        WorkerEvidenceSample {
            vmm_pid: identity.vmm_pid,
            vmm_start_time: identity.vmm_start_time,
            readable: true,
            net_swap_growth_bytes_per_sec: Some(MIB),
            cgroup_psi_full_avg10_hundredths: Some(150),
            cgroup_verified_dedicated: true,
        }
    }

    fn refresh_for(
        store: &CoordStore,
        identity: &MemberIdentity,
        now_ms: u64,
        available_headroom: u64,
    ) {
        let view = store
            .refresh(
                &identity.launch_id,
                ParticipantRefresh {
                    identity: identity.clone(),
                    eligible: true,
                    fallback: None,
                    safe_headroom_bytes: available_headroom,
                    remaining_cap_bytes: 256 * MIB,
                    health_fresh: true,
                    health_ready: true,
                    worker: qualifying_worker(identity),
                },
                now_ms,
            )
            .unwrap();
        assert!(view.health_fresh);
    }

    fn publish(
        store: &CoordStore,
        sampler: &str,
        boot: &str,
        interval_ms: u64,
        now_ms: u64,
        pswpout_pages: u64,
        avail_mib: u64,
    ) -> ObservationOutcome {
        store
            .publish_observation(
                sampler,
                HostSample {
                    host_boot_id: boot.to_owned(),
                    interval_start_ms: interval_ms,
                    host_page_size: 4096,
                    mem_total_bytes: HOST_TOTAL,
                    mem_available_bytes: avail_mib * MIB,
                    pswpout_pages,
                    pswpin_pages: 0,
                    psi_full_avg10_hundredths: 0,
                },
                now_ms,
            )
            .unwrap()
    }

    /// Baseline at 1s, then `count` pressure intervals with 40 MiB swap-out per
    /// second (>=64 pages/s) and a 96 MiB deficit (reserve 1024, available 928).
    fn prime_pressure(
        store: &CoordStore,
        sampler: &str,
        boot: &str,
        count: usize,
        start_sec: u64,
        base_pages: u64,
        fixed_avail_mib: Option<u64>,
    ) -> u64 {
        let mut pages = base_pages;
        let mut sec = start_sec;
        let _ = publish(store, sampler, boot, sec * 1000, sec * 1000, pages, 928);
        sec += 1;
        for _ in 0..count {
            pages += (40 * MIB) / 4096;
            let avail = fixed_avail_mib.unwrap_or(928);
            publish(store, sampler, boot, sec * 1000, sec * 1000, pages, avail);
            sec += 1;
        }
        sec
    }

    #[test]
    fn record_is_private_locked_and_rejects_replacement_and_missing_state() {
        let dir = make_dir();
        let uid = current_euid();
        let path = dir.path().join("cang-balloon");
        let store = CoordStore::open(&path, uid, "boot-a").unwrap();
        let meta = fs::metadata(store.path()).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        let lock_path = path.join(LOCK_FILE_NAME);
        let record_path = path.join(RECORD_FILE_NAME);
        assert_eq!(
            fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&record_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let restore_record = |bytes: &[u8]| {
            fs::write(&record_path, bytes).unwrap();
            fs::set_permissions(&record_path, fs::Permissions::from_mode(0o600)).unwrap();
        };
        // A torn record is rejected, not treated as an empty group.
        let original = fs::read(&record_path).unwrap();
        restore_record(b"{not json");
        assert_eq!(store.snapshot(0), Err(CoordError::TornRecord));
        restore_record(&original);

        // A missing active record is rejected.
        fs::remove_file(&record_path).unwrap();
        assert_eq!(store.snapshot(0), Err(CoordError::MissingRecord));
        restore_record(&original);

        // A symlink record is rejected and not followed.
        fs::remove_file(&record_path).unwrap();
        let elsewhere = dir.path().join("elsewhere.json");
        fs::write(&elsewhere, &original).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &record_path).unwrap();
        assert!(matches!(
            store.snapshot(0),
            Err(CoordError::MissingRecord | CoordError::TornRecord | CoordError::UnsafeFile(_))
        ));
        assert_eq!(fs::read(&elsewhere).unwrap(), original);
        fs::remove_file(&record_path).unwrap();
        restore_record(&original);

        // Replacing the lock object is detected by inode identity.
        let lock_backup = path.join("lock.backup");
        fs::rename(&lock_path, &lock_backup).unwrap();
        fs::write(&lock_path, b"cang-balloon-lock-v1:1\n").unwrap();
        assert_eq!(store.snapshot(0), Err(CoordError::ReplacedLock));
        fs::remove_file(&lock_path).unwrap();
        fs::rename(&lock_backup, &lock_path).unwrap();

        // Boot/uid mismatch on reopening is rejected.
        assert_eq!(
            CoordStore::open(&path, uid, "boot-b").unwrap_err(),
            CoordError::BootMismatch
        );
        // Unsafe directory mode is refused.
        let unsafe_dir = dir.path().join("unsafe");
        fs::create_dir(&unsafe_dir).unwrap();
        fs::set_permissions(&unsafe_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            CoordStore::open(&unsafe_dir, uid, "boot-a"),
            Err(CoordError::UnsafeDirectory(_))
        ));
    }

    #[test]
    fn only_auto_launches_join_and_process_identity_cannot_be_reused() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let mut off = registration("A", "boot-a", uid, 1);
        off.mode = BalloonMode::Off;
        assert_eq!(store.register(off, 0), Err(CoordError::NotAuto));
        let id = identity("A", "boot-a", uid, 1);
        store
            .register(
                Registration {
                    identity: id.clone(),
                    mode: BalloonMode::Auto,
                    reserve_override_mib: None,
                },
                0,
            )
            .unwrap();
        assert_eq!(
            store.register(registration("A", "boot-a", uid, 2), 1),
            Err(CoordError::DuplicateParticipant("A".to_owned()))
        );
        // A new launch reusing the same VMM identity while the first is live is
        // refused.
        let mut reused = registration("B", "boot-a", uid, 1);
        reused.identity.helper_pid = 99;
        assert_eq!(
            store.register(reused, 2),
            Err(CoordError::ProcessAlreadyBound)
        );
        // Wrong boot/uid rejected.
        assert_eq!(
            store.register(registration("C", "boot-b", uid, 3), 3),
            Err(CoordError::BootMismatch)
        );
        assert_eq!(
            store.register(registration("C", "boot-a", uid + 1, 3), 3),
            Err(CoordError::UidMismatch)
        );
    }

    #[test]
    fn observation_baseline_duplicate_ordering_gap_and_counter_reset() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 64 * MIB);
        store.record_cache_reply("A", 0).unwrap();

        // First reading establishes a baseline only.
        match publish(&store, "A", "boot-a", 1000, 1000, 100, 928) {
            ObservationOutcome::BaselineEstablished { interval_start_ms } => {
                assert_eq!(interval_start_ms, 1000)
            }
            other => panic!("expected baseline, got {other:?}"),
        }
        // Duplicate interval ignored, older outdated.
        assert_eq!(
            publish(&store, "A", "boot-a", 1000, 1100, 100, 928),
            ObservationOutcome::DuplicateIgnored {
                interval_start_ms: 1000
            }
        );
        assert_eq!(
            publish(&store, "A", "boot-a", 0, 100, 100, 928),
            ObservationOutcome::Outdated {
                interval_start_ms: 0
            }
        );
        // Late for its interval rejected.
        assert!(matches!(
            store.publish_observation(
                "A",
                HostSample {
                    host_boot_id: "boot-a".to_owned(),
                    interval_start_ms: 2000,
                    host_page_size: 4096,
                    mem_total_bytes: HOST_TOTAL,
                    mem_available_bytes: 928 * MIB,
                    pswpout_pages: 200,
                    pswpin_pages: 0,
                    psi_full_avg10_hundredths: 0,
                },
                3000,
            ),
            Err(CoordError::InvalidSample(_))
        ));

        // Valid pressure intervals increment the per-guest streak to 3.
        let base = (40 * MIB) / 4096;
        let _ = publish(&store, "A", "boot-a", 2000, 2000, 100 + base, 928);
        let _ = publish(&store, "A", "boot-a", 3000, 3000, 100 + 2 * base, 928);
        publish(&store, "A", "boot-a", 4000, 4000, 100 + 3 * base, 928);
        let snap = store.snapshot(4100).unwrap();
        assert_eq!(snap.participants[0].pressure_streak, 3);
        assert!(snap.pressure_qualified);
        assert_eq!(snap.ceiling_bytes, 96 * MIB);

        // A gap reestablishes a baseline and resets streaks, but the genuine
        // cache reply remains valid for later full intervals.
        match publish(&store, "A", "boot-a", 6000, 6000, 100 + 4 * base, 928) {
            ObservationOutcome::ContinuityGapBaseline { interval_start_ms } => {
                assert_eq!(interval_start_ms, 6000)
            }
            other => panic!("expected gap baseline, got {other:?}"),
        }
        let snap = store.snapshot(6100).unwrap();
        assert!(snap.participants[0].cache_reply_active);
        assert_eq!(snap.participants[0].pressure_streak, 0);

        // Counter reset is also a baseline, not a negative/overflow delta.
        store.record_cache_reply("A", 6100).unwrap();
        publish(&store, "A", "boot-a", 7000, 7000, 50, 928);
        match publish(&store, "A", "boot-a", 8000, 8000, 10, 928) {
            ObservationOutcome::CounterResetBaseline { interval_start_ms } => {
                assert_eq!(interval_start_ms, 8000)
            }
            other => panic!("expected counter reset baseline, got {other:?}"),
        }
        let snap = store.snapshot(8100).unwrap();
        assert!(!snap.participants[0].cache_reply_active);
        assert_eq!(snap.participants[0].pressure_streak, 0);
    }

    #[test]
    fn replay_96_mib_shared_budget_example_and_round_robin_turn() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        let b = identity("B", "boot-a", uid, 2);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        store
            .register(registration("B", "boot-a", uid, 2), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 256 * MIB);
        refresh_for(&store, &b, 0, 256 * MIB);
        store.record_cache_reply("A", 0).unwrap();
        store.record_cache_reply("B", 0).unwrap();
        // Baseline + 3 pressure intervals; B samples the intervals, A must
        // still receive the first turn.
        let base = (40 * MIB) / 4096;
        let mut pages = 100;
        publish(&store, "B", "boot-a", 1000, 1000, pages, 928);
        for sec in 2..=4u64 {
            pages += base;
            publish(&store, "B", "boot-a", sec * 1000, sec * 1000, pages, 928);
            refresh_for(&store, &a, sec * 1000 + 100, 256 * MIB);
            refresh_for(&store, &b, sec * 1000 + 100, 256 * MIB);
        }
        let now = 4100;
        let decision = store.try_reserve_increase("A", now).unwrap();
        let grant = match decision {
            GrantDecision::Granted(grant) => grant,
            other => panic!("A should receive first turn, got {other:?}"),
        };
        assert_eq!(grant.increment_bytes, 64 * MIB);
        assert_eq!(grant.absolute_target_bytes, 64 * MIB);
        assert_eq!(grant.completion_deadline_ms, now + 15_000);
        assert_eq!(grant.hold_deadline_ms, now + 180_000);
        let snap = store.snapshot(now).unwrap();
        assert_eq!(snap.total_charged_bytes, 64 * MIB);
        assert_eq!(snap.room_bytes, 32 * MIB);
        assert_eq!(snap.retired_bytes, 0);
        assert_eq!(snap.ceiling_bytes, 96 * MIB);

        // Deliver A's target and accept partial progress only.
        let delivered = match store.deliver_grant("A", grant.grant_id, now + 100).unwrap() {
            DeliverOutcome::Delivered(d) => d,
            other => panic!("expected delivery, got {other:?}"),
        };
        assert_eq!(delivered.target_pages, (64 * MIB) / 4096);
        store.record_actual("A", 16 * MIB, now + 200).unwrap();
        // B waits: one group pending, full charge retained.
        assert!(matches!(
            store.try_reserve_increase("B", now + 300),
            Ok(GrantDecision::Waiting { .. })
        ));
        // Partial progress does not reduce the charge.
        let snap = store.snapshot(now + 300).unwrap();
        assert_eq!(snap.total_charged_bytes, 64 * MIB);
        assert_eq!(snap.room_bytes, 32 * MIB);

        // Full completion moves pending to held without adding charge again.
        let completed = store
            .complete_grant("A", grant.grant_id, 64 * MIB, now + 400)
            .unwrap();
        assert!(matches!(completed, CompletionOutcome::Completed { .. }));
        let snap = store.snapshot(now + 400).unwrap();
        assert_eq!(snap.total_charged_bytes, 64 * MIB);
        assert_eq!(snap.participants[0].held_bytes, 64 * MIB);
        // Same interval cannot grant again; fresh interval after settlement.
        assert!(matches!(
            store.try_reserve_increase("B", now + 500),
            Ok(GrantDecision::Waiting { .. })
        ));

        // Fresh observation with same 96 MiB ceiling allows B at most 32 MiB.
        pages += base;
        publish(&store, "A", "boot-a", 5000, 5000, pages, 928);
        refresh_for(&store, &a, 5100, 256 * MIB);
        refresh_for(&store, &b, 5100, 256 * MIB);
        let b_grant = match store.try_reserve_increase("B", 5100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("B should get second turn, got {other:?}"),
        };
        assert_eq!(b_grant.increment_bytes, 32 * MIB);
        assert_eq!(b_grant.absolute_target_bytes, 32 * MIB);
        let snap = store.snapshot(5100).unwrap();
        assert_eq!(snap.total_charged_bytes, 96 * MIB);
        assert_eq!(snap.room_bytes, 0);
    }

    #[test]
    fn distress_retires_share_never_passed_to_peer_and_lockout_survives_reset() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        let b = identity("B", "boot-a", uid, 2);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        store
            .register(registration("B", "boot-a", uid, 2), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 256 * MIB);
        refresh_for(&store, &b, 0, 256 * MIB);
        store.record_cache_reply("A", 0).unwrap();
        store.record_cache_reply("B", 0).unwrap();
        let base = (40 * MIB) / 4096;
        let mut pages = 100;
        publish(&store, "B", "boot-a", 1000, 1000, pages, 928);
        for sec in 2..=4u64 {
            pages += base;
            publish(&store, "B", "boot-a", sec * 1000, sec * 1000, pages, 928);
        }
        refresh_for(&store, &a, 4100, 256 * MIB);
        refresh_for(&store, &b, 4100, 256 * MIB);
        let grant = match store.try_reserve_increase("A", 4100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("expected grant, got {other:?}"),
        };
        store.deliver_grant("A", grant.grant_id, 4200).unwrap();
        store.record_actual("A", 16 * MIB, 4300).unwrap();

        // Guest distress clears A, locks it out and keeps its full charge.
        let directive = store
            .clear_participant("A", ClearCause::GuestDistress, 4500)
            .unwrap();
        assert!(directive.locked_out);
        assert!(directive.clearing);
        let snap = store.snapshot(4600).unwrap();
        assert_eq!(snap.total_charged_bytes, 64 * MIB);
        assert_eq!(snap.retired_bytes, 0);
        assert_eq!(snap.room_bytes, 32 * MIB);
        let a_view = snap
            .participants
            .iter()
            .find(|p| p.launch_id == "A")
            .unwrap();
        assert_eq!(a_view.target_bytes, 0);
        assert_eq!(
            a_view.effective_fallback,
            Some(FallbackReason::SafetyLockout)
        );
        assert!(a_view.locked_out);

        // A zero report alone does not release the reservation; full recovery
        // evidence moves the entire canceled share to retired bytes.
        let recovered = RecoveryEvidence {
            target_pages: 0,
            actual_pages: 0,
            outstanding_pages: 0,
            guest_nr_balloon_pages: 0,
            device_outstanding_pages: 0,
            device_inflate_completed_pages: 64 * MIB / 4096,
            guest_inflate_pages: 64 * MIB / 4096,
            device_deflate_completed_pages: 64 * MIB / 4096,
            guest_deflate_pages: 64 * MIB / 4096,
            device_migration_pages: 0,
            guest_migration_pages: 0,
            fresh_health: true,
            workload_progress_counter: 2,
            previous_workload_progress_counter: 1,
            clear_at_ms: 4500,
            now_ms: 5000,
        };
        assert!(matches!(
            store.reconcile_recovered("A", &recovered, 5000).unwrap(),
            ReconciliationOutcome::Retired { bytes } if bytes == 64 * MIB
        ));
        let snap = store.snapshot(5000).unwrap();
        assert_eq!(snap.total_charged_bytes, 0);
        assert_eq!(snap.retired_bytes, 64 * MIB);
        assert_eq!(snap.room_bytes, 32 * MIB);

        // Fresh pressure interval: A is skipped (locked out); only B gets 32.
        pages += base;
        publish(&store, "B", "boot-a", 5000, 5000, pages, 928);
        refresh_for(&store, &a, 5100, 256 * MIB);
        refresh_for(&store, &b, 5100, 256 * MIB);
        assert!(matches!(
            store.try_reserve_increase("A", 5100),
            Ok(GrantDecision::NotTurn { .. }) | Ok(GrantDecision::Blocked { .. })
        ));
        let b_grant = match store.try_reserve_increase("B", 5100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("B should get remaining 32 MiB, got {other:?}"),
        };
        assert_eq!(b_grant.increment_bytes, 32 * MIB);
        store.deliver_grant("B", b_grant.grant_id, 5200).unwrap();
        store
            .complete_grant("B", b_grant.grant_id, 32 * MIB, 5300)
            .unwrap();
        let snap = store.snapshot(5300).unwrap();
        assert_eq!(snap.total_charged_bytes, 32 * MIB);
        assert_eq!(snap.retired_bytes, 64 * MIB);
        assert_eq!(snap.room_bytes, 0);

        // Ten quiet seconds clear B in one step (normal relief, not lockout).
        let quiet_base_pages = pages;
        for quiet in 0..10u64 {
            let interval = 6000 + quiet * 1000;
            publish(
                &store,
                "B",
                "boot-a",
                interval,
                interval,
                quiet_base_pages,
                1500,
            );
            refresh_for(&store, &a, interval + 100, 256 * MIB);
            refresh_for(&store, &b, interval + 100, 256 * MIB);
        }
        let snap = store.snapshot(16_000).unwrap();
        let b_view = snap
            .participants
            .iter()
            .find(|p| p.launch_id == "B")
            .unwrap();
        assert_eq!(b_view.target_bytes, 0);
        assert!(b_view.clearing);
        assert!(!b_view.locked_out);
        assert_eq!(snap.total_charged_bytes, 32 * MIB);

        // Reconcile B: normal relief releases its charge without retiring.
        let b_recovered = RecoveryEvidence {
            target_pages: 0,
            actual_pages: 0,
            outstanding_pages: 0,
            guest_nr_balloon_pages: 0,
            device_outstanding_pages: 0,
            device_inflate_completed_pages: 64 * MIB / 4096,
            guest_inflate_pages: 64 * MIB / 4096,
            device_deflate_completed_pages: 64 * MIB / 4096,
            guest_deflate_pages: 64 * MIB / 4096,
            device_migration_pages: 0,
            guest_migration_pages: 0,
            fresh_health: true,
            workload_progress_counter: 3,
            previous_workload_progress_counter: 2,
            clear_at_ms: 15_000,
            now_ms: 16_500,
        };
        assert!(matches!(
            store.reconcile_recovered("B", &b_recovered, 16_500).unwrap(),
            ReconciliationOutcome::Released { bytes } if bytes == 32 * MIB
        ));
        let outcome = store.try_end_shortage(16_600).unwrap();
        assert_eq!(outcome, ShortageEndOutcome::Ended);
        let snap = store.snapshot(16_700).unwrap();
        assert!(!snap.shortage_active);
        assert_eq!(snap.retired_bytes, 0);
        assert_eq!(snap.total_charged_bytes, 0);
        // Lockout survives reset; cache replies are invalidated.
        let a_view = snap
            .participants
            .iter()
            .find(|p| p.launch_id == "A")
            .unwrap();
        assert!(a_view.locked_out);
        assert!(!a_view.cache_reply_active);
        let b_view = snap
            .participants
            .iter()
            .find(|p| p.launch_id == "B")
            .unwrap();
        assert!(!b_view.cache_reply_active);

        // New shortage requires a new cache exchange, fresh health/pressure
        // streak, and A remains locked out while B gets 64 MiB.
        refresh_for(&store, &a, 16_100, 256 * MIB);
        refresh_for(&store, &b, 16_100, 256 * MIB);
        // Re-establish the observation baseline after the idle gap.
        let new_base = 5000;
        let mut new_pages = new_base;
        publish(&store, "B", "boot-a", 17_000, 17_000, new_pages, 928);
        store.record_cache_reply("A", 17_100).unwrap();
        store.record_cache_reply("B", 17_100).unwrap();
        for sec in 18..=21u64 {
            new_pages += base;
            publish(
                &store,
                "B",
                "boot-a",
                sec * 1000,
                sec * 1000,
                new_pages,
                928,
            );
            refresh_for(&store, &a, sec * 1000 + 100, 256 * MIB);
            refresh_for(&store, &b, sec * 1000 + 100, 256 * MIB);
        }
        let decision = store.try_reserve_increase("A", 21_100).unwrap();
        assert!(matches!(
            decision,
            GrantDecision::Blocked {
                reason: FallbackReason::SafetyLockout
            } | GrantDecision::NotTurn { .. }
        ));
        let b_new = match store.try_reserve_increase("B", 21_100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("B should receive new shortage first grant, got {other:?}"),
        };
        assert_eq!(b_new.increment_bytes, 64 * MIB);
        let snap = store.snapshot(21_100).unwrap();
        assert_eq!(snap.retired_bytes, 0);
        assert_eq!(snap.room_bytes, 32 * MIB);
    }

    #[test]
    fn reserve_override_deficit_fall_and_settings_conflict() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        let b = identity("B", "boot-a", uid, 2);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        store
            .register(registration("B", "boot-a", uid, 2), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 256 * MIB);
        refresh_for(&store, &b, 0, 256 * MIB);
        store.record_cache_reply("A", 0).unwrap();
        store.record_cache_reply("B", 0).unwrap();
        let base = (40 * MIB) / 4096;
        let mut pages = 100;
        publish(&store, "A", "boot-a", 1000, 1000, pages, 928);
        for sec in 2..=4u64 {
            pages += base;
            publish(&store, "A", "boot-a", sec * 1000, sec * 1000, pages, 928);
        }
        refresh_for(&store, &a, 4100, 256 * MIB);
        refresh_for(&store, &b, 4100, 256 * MIB);
        let grant = match store.try_reserve_increase("A", 4100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("expected grant, got {other:?}"),
        };
        store.deliver_grant("A", grant.grant_id, 4200).unwrap();

        // pair: host MemTotal falls from 20 to 15 GiB, reserve to 768 MiB;
        // available 752 and 8 MiB swap-out gives a 16 MiB ceiling; existing
        // charges stay 96 MiB and there is no grant or automatic clear.
        let pair_base_pages = pages;
        let low_pages = pair_base_pages + (8 * MIB) / 4096;
        let outcome = store
            .publish_observation(
                "A",
                HostSample {
                    host_boot_id: "boot-a".to_owned(),
                    interval_start_ms: 5000,
                    host_page_size: 4096,
                    mem_total_bytes: 15360 * MIB,
                    mem_available_bytes: 752 * MIB,
                    pswpout_pages: low_pages,
                    pswpin_pages: 0,
                    psi_full_avg10_hundredths: 0,
                },
                5000,
            )
            .unwrap();
        match outcome {
            ObservationOutcome::Updated {
                reserve_bytes,
                deficit_bytes,
                ceiling_bytes,
                quiet,
                ..
            } => {
                assert_eq!(reserve_bytes, 768 * MIB);
                assert_eq!(deficit_bytes, 16 * MIB);
                assert_eq!(ceiling_bytes, 16 * MIB);
                assert!(!quiet);
            }
            other => panic!("expected updated observation, got {other:?}"),
        }
        refresh_for(&store, &a, 5100, 256 * MIB);
        refresh_for(&store, &b, 5100, 256 * MIB);
        let snap = store.snapshot(5100).unwrap();
        assert_eq!(snap.total_charged_bytes, 64 * MIB);
        assert_eq!(snap.ceiling_bytes, 16 * MIB);
        assert_eq!(snap.room_bytes, 0);
        assert!(!snap.participants.iter().any(|p| p.clearing));

        // Conflicting reserve settings clear existing targets and stop grants.
        let c = identity("C", "boot-a", uid, 3);
        store
            .register(
                Registration {
                    identity: c.clone(),
                    mode: BalloonMode::Auto,
                    reserve_override_mib: Some(2048),
                },
                5200,
            )
            .unwrap();
        let snap = store.snapshot(5200).unwrap();
        assert!(snap.settings_conflict);
        let a_view = snap
            .participants
            .iter()
            .find(|p| p.launch_id == "A")
            .unwrap();
        assert_eq!(a_view.target_bytes, 0, "conflict clears existing targets");
        assert!(a_view.clearing);
        assert_eq!(
            a_view.effective_fallback,
            Some(FallbackReason::IncompatibleSettings)
        );
        assert!(matches!(
            store.try_reserve_increase("B", 5300),
            Ok(GrantDecision::Blocked {
                reason: FallbackReason::IncompatibleSettings
            })
        ));
    }

    #[test]
    fn worker_fallback_distinguishes_low_from_unreadable() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        store.record_cache_reply("A", 0).unwrap();
        // Below threshold valid reading.
        store
            .refresh(
                "A",
                ParticipantRefresh {
                    identity: a.clone(),
                    eligible: true,
                    fallback: None,
                    safe_headroom_bytes: 256 * MIB,
                    remaining_cap_bytes: 256 * MIB,
                    health_fresh: true,
                    health_ready: true,
                    worker: WorkerEvidenceSample {
                        vmm_pid: a.vmm_pid,
                        vmm_start_time: a.vmm_start_time,
                        readable: true,
                        net_swap_growth_bytes_per_sec: Some(MIB / 2),
                        cgroup_psi_full_avg10_hundredths: Some(50),
                        cgroup_verified_dedicated: true,
                    },
                },
                0,
            )
            .unwrap();
        let view = store.member_snapshot("A", 0).unwrap();
        assert_eq!(view.worker_pressure, WorkerPressure::BelowThreshold);
        assert_eq!(
            view.effective_fallback,
            Some(FallbackReason::LowWorkerPressure)
        );

        // Unreadable/misattributed reading.
        store
            .refresh(
                "A",
                ParticipantRefresh {
                    identity: a.clone(),
                    eligible: true,
                    fallback: None,
                    safe_headroom_bytes: 256 * MIB,
                    remaining_cap_bytes: 256 * MIB,
                    health_fresh: true,
                    health_ready: true,
                    worker: WorkerEvidenceSample {
                        vmm_pid: a.vmm_pid + 9,
                        vmm_start_time: a.vmm_start_time,
                        readable: true,
                        net_swap_growth_bytes_per_sec: Some(2 * MIB),
                        cgroup_psi_full_avg10_hundredths: None,
                        cgroup_verified_dedicated: false,
                    },
                },
                1000,
            )
            .unwrap();
        let view = store.member_snapshot("A", 1000).unwrap();
        assert_eq!(view.worker_pressure, WorkerPressure::Unreadable);
        assert_eq!(
            view.effective_fallback,
            Some(FallbackReason::UnreadableWorkerPressure)
        );

        // Below-threshold worker evidence does not clear an existing target.
        let b = identity("B", "boot-a", uid, 2);
        store
            .register(registration("B", "boot-a", uid, 2), 1000)
            .unwrap();
        refresh_for(&store, &b, 1100, 256 * MIB);
        store.record_cache_reply("B", 1100).unwrap();
        // prime pressure
        let base = (40 * MIB) / 4096;
        publish(&store, "B", "boot-a", 2000, 2000, 100, 928);
        let mut pages = 100;
        for sec in 3..=5u64 {
            pages += base;
            publish(&store, "B", "boot-a", sec * 1000, sec * 1000, pages, 928);
            refresh_for(&store, &b, sec * 1000 + 100, 256 * MIB);
            // keep A fresh enough not to trigger group coordination loss,
            // but without qualifying worker evidence so B keeps the turn
            store
                .refresh(
                    "A",
                    ParticipantRefresh {
                        identity: a.clone(),
                        eligible: true,
                        fallback: None,
                        safe_headroom_bytes: 256 * MIB,
                        remaining_cap_bytes: 256 * MIB,
                        health_fresh: true,
                        health_ready: true,
                        worker: WorkerEvidenceSample {
                            vmm_pid: a.vmm_pid,
                            vmm_start_time: a.vmm_start_time,
                            readable: true,
                            net_swap_growth_bytes_per_sec: Some(MIB / 2),
                            cgroup_psi_full_avg10_hundredths: Some(10),
                            cgroup_verified_dedicated: true,
                        },
                    },
                    sec * 1000 + 100,
                )
                .unwrap();
        }
        let grant = match store.try_reserve_increase("B", 5100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("expected grant, got {other:?}"),
        };
        store.deliver_grant("B", grant.grant_id, 5200).unwrap();
        // B's worker falls below threshold: no increase, no clear.
        store
            .refresh(
                "B",
                ParticipantRefresh {
                    identity: b.clone(),
                    eligible: true,
                    fallback: None,
                    safe_headroom_bytes: 256 * MIB,
                    remaining_cap_bytes: 192 * MIB,
                    health_fresh: true,
                    health_ready: true,
                    worker: WorkerEvidenceSample {
                        vmm_pid: b.vmm_pid,
                        vmm_start_time: b.vmm_start_time,
                        readable: true,
                        net_swap_growth_bytes_per_sec: Some(MIB / 2),
                        cgroup_psi_full_avg10_hundredths: Some(10),
                        cgroup_verified_dedicated: true,
                    },
                },
                5300,
            )
            .unwrap();
        refresh_for(&store, &a, 5300, 256 * MIB);
        let view = store.member_snapshot("B", 5300).unwrap();
        assert_eq!(view.target_bytes, 64 * MIB);
        assert!(!view.clearing);
        assert!(!view.locked_out);
    }

    #[test]
    fn missing_helper_freezes_then_clears_and_verified_exit_resolves_without_recovery_claim() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        let b = identity("B", "boot-a", uid, 2);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        store
            .register(registration("B", "boot-a", uid, 2), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 256 * MIB);
        refresh_for(&store, &b, 0, 256 * MIB);
        store.record_cache_reply("A", 0).unwrap();
        store.record_cache_reply("B", 0).unwrap();
        let base = (40 * MIB) / 4096;
        let mut pages = 100;
        publish(&store, "B", "boot-a", 1000, 1000, pages, 928);
        for sec in 2..=4u64 {
            pages += base;
            publish(&store, "B", "boot-a", sec * 1000, sec * 1000, pages, 928);
        }
        refresh_for(&store, &a, 4100, 256 * MIB);
        refresh_for(&store, &b, 4100, 256 * MIB);
        let grant = match store.try_reserve_increase("A", 4100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("expected grant, got {other:?}"),
        };
        assert_eq!(grant.increment_bytes, 64 * MIB);
        // A never delivers; its helper disappears (B keeps refreshing).
        for sec in 5..=6u64 {
            pages += base;
            publish(&store, "B", "boot-a", sec * 1000, sec * 1000, pages, 928);
            refresh_for(&store, &b, sec * 1000 + 100, 256 * MIB);
        }
        // At 6.1s A last refreshed at 4.1s -> clear requested, charge retained.
        // The timeout may have fired during B's refresh at 6.1s; either way the
        // record must show A cleared and its charge retained.
        let events = store.tick(6110).unwrap();
        assert!(
            events.is_empty()
                || events
                    .iter()
                    .any(|e| matches!(e, CoordEvent::CoordinationUnavailable))
        );
        let snap = store.snapshot(6200).unwrap();
        let a_view = snap
            .participants
            .iter()
            .find(|p| p.launch_id == "A")
            .unwrap();
        assert!(a_view.clearing);
        assert_eq!(a_view.charged_bytes, 64 * MIB);
        assert_eq!(snap.total_charged_bytes, 64 * MIB);
        assert_eq!(snap.retired_bytes, 0);
        // Group frozen/blocking grants while A unresolved.
        assert!(matches!(
            store.try_reserve_increase("B", 6200),
            Ok(GrantDecision::Blocked { .. })
        ));

        // Verified exit of A resolves its abandoned reservation and releases
        // the charge (not a recovery credit, not retired).
        assert_eq!(
            store.record_verified_exit("A", &a, false, 6300),
            Err(CoordError::IdentityMismatch)
        );
        let exit = store.record_verified_exit("A", &a, true, 6300).unwrap();
        assert_eq!(exit, ExitOutcome::Released { bytes: 64 * MIB });
        let snap = store.snapshot(6300).unwrap();
        assert_eq!(snap.total_charged_bytes, 0);
        assert_eq!(snap.retired_bytes, 0);
        assert!(!snap.participants.iter().any(|p| p.launch_id == "A"));
        // B can receive a fresh grant once a fresh observation arrives.
        pages += base;
        publish(&store, "B", "boot-a", 7000, 7000, pages, 928);
        refresh_for(&store, &b, 7100, 256 * MIB);
        let b_grant = match store.try_reserve_increase("B", 7100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("B should receive fresh grant after exit, got {other:?}"),
        };
        assert_eq!(b_grant.increment_bytes, 64 * MIB);
    }

    #[test]
    fn deadlines_completion_timeout_and_15_second_remaining_cutoff() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 256 * MIB);
        store.record_cache_reply("A", 0).unwrap();
        let base = (40 * MIB) / 4096;
        let mut pages = 100;
        publish(&store, "A", "boot-a", 1000, 1000, pages, 928);
        for sec in 2..=4u64 {
            pages += base;
            publish(&store, "A", "boot-a", sec * 1000, sec * 1000, pages, 928);
            refresh_for(&store, &a, sec * 1000 + 100, 256 * MIB);
        }
        let grant = match store.try_reserve_increase("A", 4100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("expected grant, got {other:?}"),
        };
        store.deliver_grant("A", grant.grant_id, 4200).unwrap();
        // 15 seconds after acceptance the target times out, clears and locks
        // out; a retry cannot renew the deadline.
        let timeout = grant.accepted_at_ms + 15_000;
        let events = store.tick(timeout).unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            CoordEvent::CompletionTimeout { launch_id } if launch_id == "A"
        )));
        let view = store.member_snapshot("A", timeout).unwrap();
        assert_eq!(view.target_bytes, 0);
        assert!(view.locked_out);
        assert!(view.clearing);
        assert_eq!(view.charged_bytes, 64 * MIB);
        assert_eq!(
            store.complete_grant("A", grant.grant_id, 64 * MIB, timeout),
            Ok(CompletionOutcome::RejectedStale)
        );

        // A later grant near the 180-second group cutoff is refused when under
        // 15 seconds remain, and at cutoff clears all targets first.
        let dir2 = make_dir();
        let store2 = CoordStore::open(dir2.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let b = identity("B", "boot-a", uid, 2);
        store2
            .register(registration("B", "boot-a", uid, 2), 0)
            .unwrap();
        refresh_for(&store2, &b, 0, 256 * MIB);
        store2.record_cache_reply("B", 0).unwrap();
        let mut pages = 100;
        publish(&store2, "B", "boot-a", 1000, 1000, pages, 928);
        for sec in 2..=4u64 {
            pages += base;
            publish(&store2, "B", "boot-a", sec * 1000, sec * 1000, pages, 928);
            refresh_for(&store2, &b, sec * 1000 + 100, 256 * MIB);
        }
        let first = match store2.try_reserve_increase("B", 4100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("expected grant, got {other:?}"),
        };
        assert_eq!(first.hold_deadline_ms, 4100 + 180_000);
        store2.deliver_grant("B", first.grant_id, 4200).unwrap();
        store2
            .complete_grant("B", first.grant_id, 64 * MIB, 4300)
            .unwrap();
        // Keep health/worker/observation fresh with pressure until near cutoff.
        let cutoff = first.hold_deadline_ms;
        let mut sec = 5u64;
        let mut pages_now = pages;
        while sec * 1000 + 100 < cutoff - 5000 {
            pages_now += base;
            publish(
                &store2,
                "B",
                "boot-a",
                sec * 1000,
                sec * 1000,
                pages_now,
                928,
            );
            refresh_for(&store2, &b, sec * 1000 + 100, 256 * MIB);
            sec += 1;
        }
        // At 15 seconds remaining exactly, a new increase is still allowed
        // only if no pending and fresh; we test less-than-15s refusal by using
        // the time cutoff - 15_001 for a fresh observation? Instead check the
        // cutoff itself clears.
        let events = store2.tick(cutoff).unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, CoordEvent::MaximumHoldCutoff))
        );
        let view = store2.member_snapshot("B", cutoff).unwrap();
        assert_eq!(view.target_bytes, 0);
        assert!(view.clearing);
        assert!(view.effective_fallback == Some(FallbackReason::MaximumHold) || view.locked_out);
    }
    #[test]
    fn unanimous_override_is_used_and_less_than_15s_before_cutoff_blocks() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        let b = identity("B", "boot-a", uid, 2);
        for (launch, pid) in [("A", 1), ("B", 2)] {
            let mut reg = registration(launch, "boot-a", uid, pid);
            reg.reserve_override_mib = Some(2048);
            store.register(reg, 0).unwrap();
        }
        refresh_for(&store, &a, 0, 256 * MIB);
        refresh_for(&store, &b, 0, 256 * MIB);
        store.record_cache_reply("A", 0).unwrap();
        store.record_cache_reply("B", 0).unwrap();
        let base = (40 * MIB) / 4096;
        let mut pages = 100;
        publish(&store, "B", "boot-a", 1000, 1000, pages, 928);
        for sec in 2..=4u64 {
            pages += base;
            publish(&store, "B", "boot-a", sec * 1000, sec * 1000, pages, 928);
            refresh_for(&store, &a, sec * 1000 + 100, 256 * MIB);
            refresh_for(&store, &b, sec * 1000 + 100, 256 * MIB);
        }
        let outcome = publish(&store, "B", "boot-a", 5000, 5000, pages + base, 928);
        match outcome {
            ObservationOutcome::Updated { reserve_bytes, .. } => {
                assert_eq!(reserve_bytes, 2048 * MIB);
            }
            other => panic!("expected updated observation, got {other:?}"),
        }
        refresh_for(&store, &a, 5100, 256 * MIB);
        refresh_for(&store, &b, 5100, 256 * MIB);
        // Exactly 15 seconds remaining is allowed to reserve.
        store
            .with_record_locked(|record| {
                record.shortage.deadline_ms = Some(5100 + GROUP_CUTOFF_MIN_REMAINING_MS);
                record.bump();
                Ok(())
            })
            .unwrap();
        let first = match store.try_reserve_increase("A", 5100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("expected grant at exactly 15s remaining, got {other:?}"),
        };
        assert_eq!(first.hold_deadline_ms, 5100 + GROUP_CUTOFF_MIN_REMAINING_MS);
        // With one millisecond less than 15 seconds remaining, a new grant is
        // refused even with fresh evidence.
        store.deliver_grant("A", first.grant_id, 5100).unwrap();
        store
            .complete_grant("A", first.grant_id, 64 * MIB, 5200)
            .unwrap();
        publish(&store, "B", "boot-a", 6000, 6000, pages + 2 * base, 928);
        refresh_for(&store, &a, 6100, 256 * MIB);
        refresh_for(&store, &b, 6100, 256 * MIB);
        store
            .with_record_locked(|record| {
                record.shortage.deadline_ms = Some(6100 + GROUP_CUTOFF_MIN_REMAINING_MS - 1);
                record.bump();
                Ok(())
            })
            .unwrap();
        assert_eq!(
            store.try_reserve_increase("B", 6100).unwrap(),
            GrantDecision::Blocked {
                reason: FallbackReason::MaximumHold
            }
        );
    }

    #[test]
    fn cache_reply_invalidation_and_zero_reply_qualification() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 256 * MIB);
        store.record_cache_reply("A", 0).unwrap();
        let view = store.member_snapshot("A", 10).unwrap();
        assert!(view.cache_reply_active);
        assert_eq!(view.pressure_streak, 0);
        store.invalidate_cache_reply("A", 100).unwrap();
        let view = store.member_snapshot("A", 110).unwrap();
        assert!(!view.cache_reply_active);
        assert_eq!(view.pressure_streak, 0);
        store.record_cache_reply("A", 200).unwrap();
        let end = prime_pressure(&store, "A", "boot-a", 3, 1, 100, None);
        refresh_for(&store, &a, end * 1000 + 100, 256 * MIB);
        let view = store.member_snapshot("A", end * 1000 + 100).unwrap();
        assert!(view.cache_reply_active);
        assert_eq!(view.pressure_streak, 3);
    }

    #[test]
    fn pressure_boundaries_swap_out_and_psi_deficit() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 256 * MIB);
        store.record_cache_reply("A", 0).unwrap();
        publish(&store, "A", "boot-a", 1000, 1000, 100, 4096);
        let below = publish(&store, "A", "boot-a", 2000, 2000, 163, 4096);
        assert!(matches!(
            below,
            ObservationOutcome::Updated {
                pressure_qualified: false,
                ..
            }
        ));
        let at = publish(&store, "A", "boot-a", 3000, 3000, 227, 4096);
        assert!(matches!(
            at,
            ObservationOutcome::Updated {
                pressure_qualified: true,
                ..
            }
        ));

        let dir2 = make_dir();
        let store2 = CoordStore::open(dir2.path().join("cang-balloon"), uid, "boot-a").unwrap();
        store2
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        refresh_for(&store2, &a, 0, 256 * MIB);
        store2.record_cache_reply("A", 0).unwrap();
        let sample = |interval: u64, avail_mib: u64| HostSample {
            host_boot_id: "boot-a".to_owned(),
            interval_start_ms: interval,
            host_page_size: 4096,
            mem_total_bytes: HOST_TOTAL,
            mem_available_bytes: avail_mib * MIB,
            pswpout_pages: 100,
            pswpin_pages: 0,
            psi_full_avg10_hundredths: 100,
        };
        store2
            .publish_observation("A", sample(1000, 928), 1000)
            .unwrap();
        let deficit63 = store2
            .publish_observation("A", sample(2000, 961), 2000)
            .unwrap();
        assert!(matches!(
            deficit63,
            ObservationOutcome::Updated {
                pressure_qualified: false,
                ..
            }
        ));
        let deficit64 = store2
            .publish_observation("A", sample(3000, 960), 3000)
            .unwrap();
        assert!(matches!(
            deficit64,
            ObservationOutcome::Updated {
                pressure_qualified: true,
                ..
            }
        ));
    }

    #[test]
    fn turn_order_skips_ineligible_peer_and_lone_guest_proceeds() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        let b = identity("B", "boot-a", uid, 2);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        store
            .register(registration("B", "boot-a", uid, 2), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 256 * MIB);
        // B is registered but unsupported, with no pressure evidence.
        store
            .refresh(
                "B",
                ParticipantRefresh {
                    identity: b.clone(),
                    eligible: false,
                    fallback: Some(FallbackReason::UnsupportedRam),
                    safe_headroom_bytes: 0,
                    remaining_cap_bytes: 0,
                    health_fresh: false,
                    health_ready: false,
                    worker: WorkerEvidenceSample {
                        vmm_pid: b.vmm_pid,
                        vmm_start_time: b.vmm_start_time,
                        readable: false,
                        net_swap_growth_bytes_per_sec: None,
                        cgroup_psi_full_avg10_hundredths: None,
                        cgroup_verified_dedicated: false,
                    },
                },
                0,
            )
            .unwrap();
        store.record_cache_reply("A", 0).unwrap();
        store.record_cache_reply("B", 0).unwrap();
        let end = prime_pressure(&store, "B", "boot-a", 3, 1, 100, None);
        let now = (end - 1) * 1000 + 100;
        refresh_for(&store, &a, now, 256 * MIB);
        store
            .refresh(
                "B",
                ParticipantRefresh {
                    identity: b.clone(),
                    eligible: false,
                    fallback: Some(FallbackReason::UnsupportedRam),
                    safe_headroom_bytes: 0,
                    remaining_cap_bytes: 0,
                    health_fresh: false,
                    health_ready: false,
                    worker: WorkerEvidenceSample {
                        vmm_pid: b.vmm_pid,
                        vmm_start_time: b.vmm_start_time,
                        readable: false,
                        net_swap_growth_bytes_per_sec: None,
                        cgroup_psi_full_avg10_hundredths: None,
                        cgroup_verified_dedicated: false,
                    },
                },
                now,
            )
            .unwrap();
        let grant = match store.try_reserve_increase("A", now).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("eligible lone guest should proceed, got {other:?}"),
        };
        assert_eq!(grant.increment_bytes, 64 * MIB);
    }

    #[test]
    fn distress_cancels_pending_and_retires_the_canceled_share() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 256 * MIB);
        store.record_cache_reply("A", 0).unwrap();
        let end = prime_pressure(&store, "A", "boot-a", 3, 1, 100, None);
        let now = (end - 1) * 1000 + 100;
        refresh_for(&store, &a, now, 256 * MIB);
        let grant = match store.try_reserve_increase("A", now).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("expected grant, got {other:?}"),
        };
        store.deliver_grant("A", grant.grant_id, now + 100).unwrap();
        let directive = store
            .clear_participant("A", ClearCause::GuestDistress, now + 200)
            .unwrap();
        assert!(directive.locked_out);
        let recovered = RecoveryEvidence {
            target_pages: 0,
            actual_pages: 0,
            outstanding_pages: 0,
            guest_nr_balloon_pages: 0,
            device_outstanding_pages: 0,
            device_inflate_completed_pages: 16,
            guest_inflate_pages: 16,
            device_deflate_completed_pages: 16,
            guest_deflate_pages: 16,
            device_migration_pages: 0,
            guest_migration_pages: 0,
            fresh_health: true,
            workload_progress_counter: 2,
            previous_workload_progress_counter: 1,
            clear_at_ms: now + 200,
            now_ms: now + 500,
        };
        assert!(matches!(
            store.reconcile_recovered("A", &recovered, now + 500).unwrap(),
            ReconciliationOutcome::Retired { bytes } if bytes == 64 * MIB
        ));
        let snap = store.snapshot(now + 600).unwrap();
        assert_eq!(snap.retired_bytes, 64 * MIB);
        assert_eq!(snap.total_charged_bytes, 0);
    }

    #[test]
    fn normal_relief_ten_quiet_intervals_reconciles_and_rearms_cleanly() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 256 * MIB);
        store.record_cache_reply("A", 0).unwrap();
        let base = (40 * MIB) / 4096;
        let mut pages = 100;
        publish(&store, "A", "boot-a", 1000, 1000, pages, 928);
        for sec in 2..=4u64 {
            pages += base;
            publish(&store, "A", "boot-a", sec * 1000, sec * 1000, pages, 928);
            refresh_for(&store, &a, sec * 1000 + 100, 256 * MIB);
        }
        let grant = match store.try_reserve_increase("A", 4100).unwrap() {
            GrantDecision::Granted(g) => g,
            other => panic!("expected grant, got {other:?}"),
        };
        store.deliver_grant("A", grant.grant_id, 4200).unwrap();
        store
            .complete_grant("A", grant.grant_id, 64 * MIB, 4300)
            .unwrap();
        let quiet_base = pages;
        let mut last_interval = 0u64;
        for quiet in 0..9u64 {
            let interval = 5000 + quiet * 1000;
            last_interval = interval;
            let out = publish(&store, "A", "boot-a", interval, interval, quiet_base, 1500);
            assert!(matches!(out, ObservationOutcome::Updated { .. }));
            refresh_for(&store, &a, interval + 100, 256 * MIB);
        }
        let snap = store.snapshot(last_interval + 200).unwrap();
        assert_eq!(snap.participants[0].target_bytes, 64 * MIB);
        let interval = 5000 + 9 * 1000;
        let out = publish(&store, "A", "boot-a", interval, interval, quiet_base, 1500);
        assert!(matches!(
            out,
            ObservationOutcome::Updated {
                quiet_streak: 10,
                relief_clear_issued: true,
                ..
            }
        ));
        refresh_for(&store, &a, interval + 100, 256 * MIB);
        let snap = store.snapshot(interval + 200).unwrap();
        assert_eq!(snap.participants[0].target_bytes, 0);
        assert!(snap.participants[0].clearing);
        assert!(!snap.participants[0].locked_out);
        let recovered = RecoveryEvidence {
            target_pages: 0,
            actual_pages: 0,
            outstanding_pages: 0,
            guest_nr_balloon_pages: 0,
            device_outstanding_pages: 0,
            device_inflate_completed_pages: 64 * MIB / 4096,
            guest_inflate_pages: 64 * MIB / 4096,
            device_deflate_completed_pages: 64 * MIB / 4096,
            guest_deflate_pages: 64 * MIB / 4096,
            device_migration_pages: 0,
            guest_migration_pages: 0,
            fresh_health: true,
            workload_progress_counter: 2,
            previous_workload_progress_counter: 1,
            clear_at_ms: interval,
            now_ms: interval + 300,
        };
        assert!(matches!(
            store
                .reconcile_recovered("A", &recovered, interval + 300)
                .unwrap(),
            ReconciliationOutcome::Released { bytes } if bytes == 64 * MIB
        ));
        assert_eq!(
            store.try_end_shortage(interval + 400).unwrap(),
            ShortageEndOutcome::Ended
        );
        let snap = store.snapshot(interval + 500).unwrap();
        assert!(!snap.shortage_active);
        assert_eq!(snap.total_charged_bytes, 0);
        assert_eq!(snap.retired_bytes, 0);
        assert!(!snap.participants[0].cache_reply_active);
    }
    #[test]
    fn cache_reply_excludes_a_straddling_interval() {
        let dir = make_dir();
        let uid = current_euid();
        let store = CoordStore::open(dir.path().join("cang-balloon"), uid, "boot-a").unwrap();
        let a = identity("A", "boot-a", uid, 1);
        store
            .register(registration("A", "boot-a", uid, 1), 0)
            .unwrap();
        refresh_for(&store, &a, 0, 256 * MIB);
        publish(&store, "A", "boot-a", 0, 0, 100, 928);
        store.record_cache_reply("A", 900).unwrap();
        let base = (40 * MIB) / 4096;
        publish(&store, "A", "boot-a", 1000, 1000, 100 + base, 928);
        assert_eq!(store.member_snapshot("A", 1000).unwrap().pressure_streak, 0);
        publish(&store, "A", "boot-a", 2000, 2000, 100 + 2 * base, 928);
        assert_eq!(store.member_snapshot("A", 2000).unwrap().pressure_streak, 1);
    }
}
