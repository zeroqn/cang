#![allow(dead_code)]
//! Host-side balloon policy domain: mode/status, guest health, same-user
//! coordination, worker control, test-only diagnostic control and evidence
//! scoring.
//!
//! Every module here is VM-free and clock-injected where timing matters. The
//! boundary adapters (launcher, watcher, VM worker) own file descriptors and
//! process lifetimes; this module owns the typed decisions and their state.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub(crate) mod coord;
pub(crate) mod evidence;
pub(crate) mod health;
pub(crate) mod runtime;
pub(crate) mod worker;

#[cfg(feature = "balloon-diagnostic")]
pub(crate) mod diagnostic;

// ---------------------------------------------------------------------------
// Fixed policy constants (issues 05..09). Bytes are exact; page-sized values
// are in 4 KiB pages.
// ---------------------------------------------------------------------------

pub(crate) const PAGE_SIZE_BYTES: u64 = 4 * 1024;
pub(crate) const MIB_BYTES: u64 = 1024 * 1024;
pub(crate) const GIB_BYTES: u64 = 1024 * MIB_BYTES;

pub(crate) const GROUP_CAP_BYTES: u64 = 256 * MIB_BYTES;
pub(crate) const MAX_TURN_BYTES: u64 = 64 * MIB_BYTES;
pub(crate) const GROUP_MAX_HOLD_SECS: u64 = 180;
pub(crate) const GROUP_MAX_HOLD_MS: u64 = GROUP_MAX_HOLD_SECS * 1000;
pub(crate) const GROUP_CUTOFF_MIN_REMAINING_MS: u64 = 15 * 1000;
pub(crate) const COMPLETION_DEADLINE_MS: u64 = 15 * 1000;
pub(crate) const RELIEF_QUIET_INTERVALS: u32 = 10;
pub(crate) const HEALTH_REPLY_EXPIRY_MS: u64 = 2 * 1000;
pub(crate) const COORD_UPDATE_FREEZE_MS: u64 = 1000;
pub(crate) const COORD_UPDATE_CLEAR_MS: u64 = 2 * 1000;
pub(crate) const WORKER_PERMISSION_WINDOW_MS: u64 = 2 * 1000;
pub(crate) const DIAGNOSTIC_LIVENESS_WINDOW_MS: u64 = 3 * 1000;

pub(crate) const DIAGNOSTIC_TARGET_BYTES: u64 = 256 * MIB_BYTES;
pub(crate) const DIAGNOSTIC_TARGET_PAGES: u64 = DIAGNOSTIC_TARGET_BYTES / PAGE_SIZE_BYTES;
pub(crate) const DIAGNOSTIC_HOLD_SECS: u64 = 10;
pub(crate) const DIAGNOSTIC_HOLD_MS: u64 = DIAGNOSTIC_HOLD_SECS * 1000;
pub(crate) const DIAGNOSTIC_WORKER_CLEAR_SECS: u64 = 30;
pub(crate) const DIAGNOSTIC_WORKER_CLEAR_MS: u64 = DIAGNOSTIC_WORKER_CLEAR_SECS * 1000;
pub(crate) const DIAGNOSTIC_LIVENESS_SECS: u64 = 3;
pub(crate) const DIAGNOSTIC_RECOVERY_MS: u64 = 60 * 1000;
pub(crate) const DIAGNOSTIC_MIN_EXTRA_RECOVERY_BYTES: u64 = 128 * MIB_BYTES;
pub(crate) const DIAGNOSTIC_PAIRS: usize = 3;
pub(crate) const DIAGNOSTIC_HOLDOFF_SECS: u64 = 10;
pub(crate) const DIAGNOSTIC_PROBE_MAX_BYTES: u64 = 64 * MIB_BYTES;

pub(crate) const GUEST_PSI_FULL_DISTRESS_HUNDREDTHS: u32 = 100;
pub(crate) const ZRAM_USED_LIMIT_DISTRESS_PERCENT: u64 = 80;
pub(crate) const SWAP_SLOTS_DISTRESS_PERCENT: u64 = 80;

pub(crate) const HOST_REQUIRED_LAYOUTS: usize = 2;
pub(crate) const COMPARISON_ROUNDS: usize = 6;

pub(crate) const BALLOON_STATUS_FILE_NAME: &str = "balloon.status";
pub(crate) const STATUS_RECORD_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// Mode and user-facing reason taxonomy
// ---------------------------------------------------------------------------

/// `--balloon=MODE`. Automatic control is the launch default; `--balloon=off`
/// is the explicit opt-out. There is no environment alias and attach/exec cannot change it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BalloonMode {
    #[default]
    Off,
    Auto,
}

impl BalloonMode {
    pub(crate) const fn as_config_value(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
        }
    }

    /// Strict parse: only `auto` and `off`, case-insensitive and trimmed. No
    /// legacy boolean aliases (`on`, `1`, `yes`) are accepted.
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            Ok(Self::Auto)
        } else if trimmed.eq_ignore_ascii_case("off") {
            Ok(Self::Off)
        } else {
            Err(format!(
                "invalid balloon mode '{}'; allowed values are auto and off",
                value
            ))
        }
    }

    pub(crate) const fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }
}

impl fmt::Display for BalloonMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_config_value())
    }
}

impl FromStr for BalloonMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Why automatic inflation is not active for this launch (or, for the waiting
/// code, why it has no grant yet). Every code is distinct and stable in the
/// host-only status file. `Waiting` is deliberately NOT an unsupported state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FallbackReason {
    GlobalOptOut,
    UnsupportedRam,
    UnsupportedDevice,
    MissingGuestProtection,
    MissingCacheReply,
    LowWorkerPressure,
    UnreadableWorkerPressure,
    IncompatibleSettings,
    UnavailableCoordination,
    UnreconciledGrant,
    SafetyLockout,
    MaximumHold,
    Waiting,
}

impl FallbackReason {
    pub(crate) const ALL: [Self; 13] = [
        Self::GlobalOptOut,
        Self::UnsupportedRam,
        Self::UnsupportedDevice,
        Self::MissingGuestProtection,
        Self::MissingCacheReply,
        Self::LowWorkerPressure,
        Self::UnreadableWorkerPressure,
        Self::IncompatibleSettings,
        Self::UnavailableCoordination,
        Self::UnreconciledGrant,
        Self::SafetyLockout,
        Self::MaximumHold,
        Self::Waiting,
    ];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::GlobalOptOut => "global_opt_out",
            Self::UnsupportedRam => "unsupported_ram",
            Self::UnsupportedDevice => "unsupported_device",
            Self::MissingGuestProtection => "missing_guest_protection",
            Self::MissingCacheReply => "missing_cache_reply",
            Self::LowWorkerPressure => "low_worker_pressure",
            Self::UnreadableWorkerPressure => "unreadable_worker_pressure",
            Self::IncompatibleSettings => "incompatible_settings",
            Self::UnavailableCoordination => "unavailable_coordination",
            Self::UnreconciledGrant => "unreconciled_grant",
            Self::SafetyLockout => "safety_lockout",
            Self::MaximumHold => "maximum_hold",
            Self::Waiting => "waiting",
        }
    }

    /// A waiting launch is eligible later; it is not an unsupported launch.
    pub(crate) const fn is_unsupported(self) -> bool {
        !matches!(self, Self::Waiting)
    }
}

impl fmt::Display for FallbackReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BalloonState {
    Off,
    Waiting,
    Active,
    Clearing,
    Fallback,
    LockedOut,
}

/// Host-only status document written atomically to `<task-dir>/balloon.status`.
/// It is a report, never authority consumed by a controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BalloonStatus {
    pub(crate) version: u32,
    pub(crate) launch_id: String,
    pub(crate) mode: BalloonMode,
    pub(crate) state: BalloonState,
    pub(crate) reason: Option<FallbackReason>,
    pub(crate) target_bytes: u64,
    pub(crate) actual_bytes: u64,
    pub(crate) retired_bytes: u64,
    pub(crate) updated_unix_ms: u64,
    #[serde(default)]
    pub(crate) probe_verdict: Option<String>,
    #[serde(default)]
    pub(crate) probe_matched_pages: u64,
    #[serde(default)]
    pub(crate) probe_allocation_bytes: u64,
}

impl BalloonStatus {
    pub(crate) fn new(launch_id: impl Into<String>, mode: BalloonMode) -> Self {
        Self {
            version: STATUS_RECORD_VERSION,
            launch_id: launch_id.into(),
            mode,
            state: if mode.is_auto() {
                BalloonState::Waiting
            } else {
                BalloonState::Off
            },
            reason: None,
            target_bytes: 0,
            actual_bytes: 0,
            retired_bytes: 0,
            updated_unix_ms: 0,
            probe_verdict: None,
            probe_matched_pages: 0,
            probe_allocation_bytes: 0,
        }
    }

    pub(crate) fn with_state(mut self, state: BalloonState) -> Self {
        self.state = state;
        self
    }

    pub(crate) fn with_reason(mut self, reason: Option<FallbackReason>) -> Self {
        self.reason = reason;
        self
    }

    pub(crate) fn with_counters(
        mut self,
        target_bytes: u64,
        actual_bytes: u64,
        retired_bytes: u64,
    ) -> Self {
        self.target_bytes = target_bytes;
        self.actual_bytes = actual_bytes;
        self.retired_bytes = retired_bytes;
        self
    }
}

/// The one launcher notice printed on host stderr before attach when the user
/// explicitly requested `--balloon=auto`. `None` for `off`: no notice, no guest
/// terminal output, never repeated per second.
pub(crate) fn launcher_notice(
    mode: BalloonMode,
    status_path: &Path,
    known_fallback: Option<FallbackReason>,
) -> Option<String> {
    if !mode.is_auto() {
        return None;
    }
    let status = status_path.display();
    Some(match known_fallback {
        Some(reason) => format!(
            "cang: automatic balloon inflation unavailable ({}); status: {}",
            reason.as_str(),
            status
        ),
        None => format!(
            "cang: automatic balloon inflation enabled; status: {}",
            status
        ),
    })
}

// ---------------------------------------------------------------------------
// Shared IDs and clock helper
// ---------------------------------------------------------------------------

/// Unique grant identity bound to one record nonce and a monotonically
/// increasing sequence within that record. A reset advances the record
/// generation/epoch, so an old grant can never revive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct GrantId {
    pub(crate) record_nonce: u64,
    pub(crate) sequence: u64,
}

impl fmt::Display for GrantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.record_nonce, self.sequence)
    }
}

impl FromStr for GrantId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (nonce, seq) = value
            .split_once(':')
            .ok_or_else(|| "grant id must be NONCE:SEQUENCE".to_owned())?;
        Ok(Self {
            record_nonce: nonce
                .parse()
                .map_err(|_| "grant id nonce is not a number".to_owned())?,
            sequence: seq
                .parse()
                .map_err(|_| "grant id sequence is not a number".to_owned())?,
        })
    }
}

// ---------------------------------------------------------------------------
// Status file publication in a verified private directory
// ---------------------------------------------------------------------------

static TRANSACTION_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_unique_counter() -> u64 {
    TRANSACTION_COUNTER.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn current_euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn c_path(path: &Path) -> io::Result<Vec<u8>> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL byte",
        ));
    }
    let mut out = bytes.to_vec();
    out.push(0);
    Ok(out)
}

fn c_name(name: &str) -> io::Result<Vec<u8>> {
    if name.is_empty() || name.contains('/') || name.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe relative file name",
        ));
    }
    let mut out = name.as_bytes().to_vec();
    out.push(0);
    Ok(out)
}

fn stat_fd(fd: RawFd) -> io::Result<libc::stat> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is valid and stat is a writable buffer.
    let rc = unsafe { libc::fstat(fd, &mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stat)
}

fn stat_at(dirfd: RawFd, name: &str) -> io::Result<Option<libc::stat>> {
    let name = c_name(name)?;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dirfd/name are valid and stat is writable.
    let rc = unsafe {
        libc::fstatat(
            dirfd,
            name.as_ptr() as *const libc::c_char,
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(None);
        }
        return Err(err);
    }
    Ok(Some(stat))
}

fn is_regular(stat: &libc::stat) -> bool {
    (stat.st_mode & libc::S_IFMT) == libc::S_IFREG
}

fn is_directory(stat: &libc::stat) -> bool {
    (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR
}

fn file_mode(stat: &libc::stat) -> u32 {
    stat.st_mode & 0o7777
}

/// Open a directory and verify it is an ordinary directory owned by
/// `expected_uid`, mode exactly 0700. Symlinks are refused (O_NOFOLLOW). With
/// `create`, a missing leaf is created with 0700 first.
pub(crate) fn open_verified_private_dir(
    path: &Path,
    expected_uid: u32,
    create: bool,
) -> Result<OwnedFd> {
    if create {
        let bytes = c_path(path).with_context(|| format!("invalid path '{}'", path.display()))?;
        // SAFETY: bytes is a NUL-terminated path that outlives the call.
        let rc = unsafe { libc::mkdir(bytes.as_ptr() as *const libc::c_char, 0o700) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return Err(err).with_context(|| {
                    format!(
                        "failed to create private balloon directory '{}'",
                        path.display()
                    )
                });
            }
        }
    }
    let bytes = c_path(path).with_context(|| format!("invalid path '{}'", path.display()))?;
    // SAFETY: bytes is a NUL-terminated path; the returned fd is owned.
    let fd = unsafe {
        libc::open(
            bytes.as_ptr() as *const libc::c_char,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("failed to open private directory '{}'", path.display()));
    }
    // SAFETY: fd is a fresh descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    verify_private_dir_fd(owned.as_raw_fd(), expected_uid)
        .with_context(|| format!("unsafe balloon directory '{}'", path.display()))?;
    Ok(owned)
}

pub(crate) fn verify_private_dir_fd(dirfd: RawFd, expected_uid: u32) -> io::Result<()> {
    let stat = stat_fd(dirfd)?;
    if !is_directory(&stat) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "balloon directory is not a directory",
        ));
    }
    if stat.st_uid != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "balloon directory owner {} does not match expected uid {}",
                stat.st_uid, expected_uid
            ),
        ));
    }
    if file_mode(&stat) != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("balloon directory mode {:o} is not 0700", file_mode(&stat)),
        ));
    }
    Ok(())
}

fn verify_regular_owned(stat: &libc::stat, expected_uid: u32, mode: u32) -> io::Result<()> {
    if !is_regular(stat) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "balloon file is not a regular file",
        ));
    }
    if stat.st_uid != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "balloon file has an unexpected owner",
        ));
    }
    if file_mode(stat) != mode {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "balloon file mode is {:o}, expected {:o}",
                file_mode(stat),
                mode
            ),
        ));
    }
    if stat.st_nlink != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "balloon file has multiple links",
        ));
    }
    Ok(())
}

/// Open a regular file beneath `dirfd`, checking ownership, 0600 mode, single
/// link and refusing symlinks. Returns the open file and its stat.
pub(crate) fn open_regular_at(
    dirfd: RawFd,
    name: &str,
    flags: i32,
    expected_uid: u32,
) -> io::Result<(OwnedFd, libc::stat)> {
    let cname = c_name(name)?;
    // SAFETY: dirfd and cname are valid.
    let fd = unsafe {
        libc::openat(
            dirfd,
            cname.as_ptr() as *const libc::c_char,
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o600 as libc::mode_t,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is fresh.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let stat = stat_fd(owned.as_raw_fd())?;
    verify_regular_owned(&stat, expected_uid, 0o600)?;
    Ok((owned, stat))
}

pub(crate) fn verify_path_matches_fd(
    dirfd: RawFd,
    name: &str,
    fd: RawFd,
    expected_uid: u32,
) -> io::Result<()> {
    let by_fd = stat_fd(fd)?;
    verify_regular_owned(&by_fd, expected_uid, 0o600)?;
    let by_path = stat_at(dirfd, name)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("balloon file '{name}' is missing"),
        )
    })?;
    if by_fd.st_dev != by_path.st_dev || by_fd.st_ino != by_path.st_ino {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("balloon file '{name}' was replaced"),
        ));
    }
    Ok(())
}

pub(crate) fn read_all_file(mut file: File) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    file.read_to_end(&mut out)?;
    Ok(out)
}

pub(crate) fn write_all_fd(fd: RawFd, bytes: &[u8]) -> io::Result<()> {
    let mut written = 0;
    while written < bytes.len() {
        // SAFETY: fd is valid and the slice is readable for its length.
        let rc = unsafe {
            libc::write(
                fd,
                bytes[written..].as_ptr() as *const libc::c_void,
                bytes.len() - written,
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
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short write to balloon file",
            ));
        }
        written += rc as usize;
    }
    Ok(())
}

pub(crate) fn unlink_at_if_exists(dirfd: RawFd, name: &str) {
    if let Ok(cname) = c_name(name) {
        // SAFETY: dirfd/cname valid; ignore failure during cleanup.
        unsafe {
            libc::unlinkat(dirfd, cname.as_ptr() as *const libc::c_char, 0);
        }
    }
}

fn sync_dir_fd(dirfd: RawFd) -> io::Result<()> {
    // SAFETY: dirfd is an open directory descriptor; fsync on it is valid.
    let rc = unsafe { libc::fsync(dirfd) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::EROFS)) {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

/// Atomically publish `bytes` as `name` beneath `dirfd`. Existing destination
/// must be a single-link 0600 regular file owned by `expected_uid`; symlinks
/// and other objects are refused. Temp file + fsync + renameat, unique temp
/// name created O_EXCL|O_NOFOLLOW, mode 0600. No lock object is ever replaced
/// by callers of this helper except a record/status name they own.
pub(crate) fn atomic_write_at(
    dirfd: RawFd,
    name: &str,
    bytes: &[u8],
    expected_uid: u32,
) -> io::Result<()> {
    if bytes.len() > 16 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "balloon file payload exceeds bound",
        ));
    }
    if let Some(existing) = stat_at(dirfd, name)? {
        verify_regular_owned(&existing, expected_uid, 0o600)?;
    }
    let temp_name = format!(
        ".{}.tmp.{}.{}",
        name,
        std::process::id(),
        next_unique_counter()
    );
    let cname = c_name(&temp_name)?;
    // SAFETY: dirfd and cname valid.
    let fd = unsafe {
        libc::openat(
            dirfd,
            cname.as_ptr() as *const libc::c_char,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::mode_t,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is fresh.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let result = (|| -> io::Result<()> {
        // SAFETY: fd valid; fchmod 0600 cannot add umask bits.
        let rc = unsafe { libc::fchmod(owned.as_raw_fd(), 0o600) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        write_all_fd(owned.as_raw_fd(), bytes)?;
        // SAFETY: fd valid; fsync flushes file data.
        let rc = unsafe { libc::fsync(owned.as_raw_fd()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        drop(owned);
        let from_tmp = c_name(&temp_name)?;
        let to_name = c_name(name)?;
        // SAFETY: both names and dirfd valid; renameat atomically replaces.
        let rc = unsafe {
            libc::renameat(
                dirfd,
                from_tmp.as_ptr() as *const libc::c_char,
                dirfd,
                to_name.as_ptr() as *const libc::c_char,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        sync_dir_fd(dirfd)?;
        Ok(())
    })();
    if result.is_err() {
        unlink_at_if_exists(dirfd, &temp_name);
    }
    result
}

/// Publish the caller-readable host-only status document into a verified
/// private directory (owner euid, mode 0700). Atomic temp+rename, 0600 regular
/// file, no symlink traversal and no replacement of an unsafe object.
pub(crate) fn write_status(dir: &Path, status: &BalloonStatus) -> Result<PathBuf> {
    write_status_for_uid(dir, status, current_euid())
}

/// Publish using the host UID seen through the caller's filesystem mapping.
/// A keep-id helper has euid 0 inside its user namespace while its fsuid is
/// the host UID that owns the task directory.
pub(crate) fn write_status_for_uid(
    dir: &Path,
    status: &BalloonStatus,
    expected_uid: u32,
) -> Result<PathBuf> {
    let dir_fd = open_verified_private_dir(dir, expected_uid, false)?;
    let mut payload = serde_json::to_vec(status).context("serialize balloon status")?;
    payload.push(b'\n');
    atomic_write_at(
        dir_fd.as_raw_fd(),
        BALLOON_STATUS_FILE_NAME,
        &payload,
        expected_uid,
    )
    .with_context(|| format!("failed to publish balloon status in '{}'", dir.display()))?;
    Ok(dir.join(BALLOON_STATUS_FILE_NAME))
}

pub(crate) fn read_status(dir: &Path) -> Result<BalloonStatus> {
    let uid = current_euid();
    let dir_fd = open_verified_private_dir(dir, uid, false)?;
    let (fd, _) = open_regular_at(
        dir_fd.as_raw_fd(),
        BALLOON_STATUS_FILE_NAME,
        libc::O_RDONLY,
        uid,
    )
    .with_context(|| format!("failed to open balloon status in '{}'", dir.display()))?;
    verify_path_matches_fd(
        dir_fd.as_raw_fd(),
        BALLOON_STATUS_FILE_NAME,
        fd.as_raw_fd(),
        uid,
    )?;
    let file = File::from(fd);
    let bytes = read_all_file(file)?;
    serde_json::from_slice(&bytes).context("parse balloon status")
}

/// Convenience for callers that want a directory under a host task directory
/// to hold host-only status: create/verify a 0700 child without following
/// links.
pub(crate) fn ensure_private_subdir(parent: &Path, name: &str) -> Result<PathBuf> {
    if name.is_empty() || name.contains('/') || name.contains('\0') {
        bail!("unsafe private directory name");
    }
    let uid = current_euid();
    let parent_fd = open_verified_private_dir(parent, uid, false).with_context(|| {
        format!(
            "parent '{}' is not a verified private host directory",
            parent.display()
        )
    })?;
    let _ = parent_fd;
    let path = parent.join(name);
    let _ = open_verified_private_dir(&path, uid, true)?;
    Ok(path)
}

/// Read a bounded JSON file through the verified-dir helpers (used by coord).
pub(crate) fn read_at_bounded(
    dirfd: RawFd,
    name: &str,
    expected_uid: u32,
    max_bytes: usize,
) -> io::Result<Option<Vec<u8>>> {
    let cname = c_name(name)?;
    // SAFETY: dirfd/cname valid.
    let fd = unsafe {
        libc::openat(
            dirfd,
            cname.as_ptr() as *const libc::c_char,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(None);
        }
        return Err(err);
    }
    // SAFETY: fd fresh.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    verify_path_matches_fd(dirfd, name, owned.as_raw_fd(), expected_uid)?;
    let stat = stat_fd(owned.as_raw_fd())?;
    if !is_regular(&stat) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "balloon record is not a regular file",
        ));
    }
    if stat.st_size < 0 || stat.st_size as usize > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "balloon record exceeds size bound",
        ));
    }
    let mut file = File::from(owned);
    let mut out = Vec::new();
    let mut limited = (&mut file).take((max_bytes + 1) as u64);
    limited.read_to_end(&mut out)?;
    if out.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "balloon record exceeds size bound",
        ));
    }
    Ok(Some(out))
}

/// Test-only utility for checking the private-status path rules.
pub(crate) fn status_file_path(dir: &Path) -> PathBuf {
    dir.join(BALLOON_STATUS_FILE_NAME)
}

// fs is imported for tests / callers that want metadata.
#[allow(dead_code)]
fn _metadata_len(path: &Path) -> io::Result<u64> {
    fs::metadata(path).map(|m| m.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_dir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        // The writer deliberately requires an existing 0700 private directory.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let mode = fs::metadata(dir.path()).expect("metadata").permissions();
        assert_eq!(mode.mode() & 0o777, 0o700);
        dir
    }

    #[test]
    fn mode_parses_only_auto_and_off_case_insensitive_trimmed() {
        assert_eq!(BalloonMode::default(), BalloonMode::Off);
        assert_eq!(BalloonMode::parse("auto").unwrap(), BalloonMode::Auto);
        assert_eq!(BalloonMode::parse(" OFF ").unwrap(), BalloonMode::Off);
        assert_eq!(BalloonMode::parse("Auto\t").unwrap(), BalloonMode::Auto);
        for bad in ["", "on", "1", "yes", "enabled", "manual", "target"] {
            assert!(BalloonMode::parse(bad).is_err(), "{bad} must be rejected");
        }
        assert_eq!("AUTO".parse::<BalloonMode>().unwrap(), BalloonMode::Auto);
    }

    #[test]
    fn fallback_reasons_are_distinct_and_waiting_is_not_unsupported() {
        let mut codes = std::collections::BTreeSet::new();
        for reason in FallbackReason::ALL {
            assert!(codes.insert(reason.as_str()), "duplicate code");
            let json = serde_json::to_string(&reason).unwrap();
            assert_eq!(json, format!("\"{}\"", reason.as_str()));
        }
        assert_eq!(codes.len(), FallbackReason::ALL.len());
        assert!(!FallbackReason::Waiting.is_unsupported());
        assert!(FallbackReason::UnsupportedRam.is_unsupported());
        assert!(FallbackReason::MissingCacheReply.is_unsupported());
        assert_ne!(
            FallbackReason::LowWorkerPressure,
            FallbackReason::UnreadableWorkerPressure
        );
    }

    #[test]
    fn launcher_notice_is_one_line_only_for_auto() {
        let path = Path::new("/state/task-123/balloon.status");
        assert_eq!(launcher_notice(BalloonMode::Off, path, None), None);
        let notice = launcher_notice(BalloonMode::Auto, path, None).unwrap();
        assert!(notice.contains("/state/task-123/balloon.status"));
        assert!(!notice.contains('\n'));
        let fallback = launcher_notice(
            BalloonMode::Auto,
            path,
            Some(FallbackReason::UnsupportedRam),
        )
        .unwrap();
        assert!(fallback.contains(FallbackReason::UnsupportedRam.as_str()));
        assert!(fallback.contains(path.to_str().unwrap()));
        assert!(!fallback.contains('\n'));
    }

    #[test]
    fn status_is_published_atomically_0600_in_verified_private_dir() {
        let dir = private_dir();
        let status = BalloonStatus::new("launch-a", BalloonMode::Auto)
            .with_state(BalloonState::Active)
            .with_reason(None)
            .with_counters(64 * MIB_BYTES, 16 * MIB_BYTES, 0);
        let path = write_status(dir.path(), &status).expect("status writes");
        assert_eq!(path, dir.path().join("balloon.status"));
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(meta.nlink(), 1);
        assert_eq!(meta.uid(), current_euid());
        assert_eq!(read_status(dir.path()).unwrap(), status);
        // Replacing a verified status file is allowed; the temp is gone.
        let next = status.clone().with_state(BalloonState::Clearing);
        write_status(dir.path(), &next).unwrap();
        assert_eq!(read_status(dir.path()).unwrap(), next);
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn status_publication_rejects_world_readable_dir_and_symlink_target() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::symlink;
        let dir = private_dir();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let status = BalloonStatus::new("launch-a", BalloonMode::Auto);
        assert!(write_status(dir.path(), &status).is_err());

        // Symlink destination is refused rather than followed/replaced.
        let dir2 = private_dir();
        let elsewhere = dir2.path().join("elsewhere");
        fs::write(&elsewhere, b"{}").unwrap();
        symlink(&elsewhere, dir2.path().join("balloon.status")).unwrap();
        assert!(write_status(dir2.path(), &status).is_err());
        assert_eq!(fs::read(&elsewhere).unwrap(), b"{}");
    }

    #[test]
    fn status_writer_requires_the_host_uid_not_the_namespace_euid() {
        let dir = private_dir();
        let status = BalloonStatus::new("launch-a", BalloonMode::Auto);
        let wrong_uid = current_euid().wrapping_add(1);
        assert!(write_status_for_uid(dir.path(), &status, wrong_uid).is_err());
        assert!(write_status_for_uid(dir.path(), &status, current_euid()).is_ok());
    }

    #[test]
    fn status_publication_rejects_hardlinked_destination() {
        let dir = private_dir();
        let other = dir.path().join("other");
        fs::write(&other, b"{}").unwrap();
        let link = dir.path().join("balloon.status");
        fs::hard_link(&other, &link).unwrap();
        let status = BalloonStatus::new("launch-a", BalloonMode::Auto);
        assert!(write_status(dir.path(), &status).is_err());
        assert_eq!(fs::read(&other).unwrap(), b"{}");
    }
}
