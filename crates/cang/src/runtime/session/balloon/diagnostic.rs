//! Test-only diagnostic target protocol and recovery checks, compiled only
//! with `--features balloon-diagnostic`. Production builds expose no manual
//! option, endpoint or environment switch and no reuse-buffer logic.

use std::collections::BTreeSet;
use std::fmt;
use std::os::fd::RawFd;

use serde::{Deserialize, Serialize};

use super::health::{ClearReason, RecoveryError, RecoveryEvidence};
use super::{
    COMPLETION_DEADLINE_MS, DIAGNOSTIC_HOLD_MS, DIAGNOSTIC_LIVENESS_WINDOW_MS, DIAGNOSTIC_PAIRS,
    DIAGNOSTIC_PROBE_MAX_BYTES, DIAGNOSTIC_RECOVERY_MS, DIAGNOSTIC_TARGET_PAGES,
    DIAGNOSTIC_WORKER_CLEAR_MS, GrantId, PAGE_SIZE_BYTES,
};

pub(crate) const DIAGNOSTIC_FRAME_MAGIC: [u8; 4] = *b"CBAD";
pub(crate) const DIAGNOSTIC_FRAME_VERSION: u16 = 1;
pub(crate) const DIAGNOSTIC_HEADER_LEN: usize = 4 + 2 + 4;
pub(crate) const DIAGNOSTIC_MAX_PAYLOAD: usize = 768;
pub(crate) const DIAGNOSTIC_MAX_FRAME: usize = DIAGNOSTIC_HEADER_LEN + DIAGNOSTIC_MAX_PAYLOAD;

/// Only exact 0 and 256 MiB targets are valid; other sizes are rejected
/// without rounding.
pub(crate) fn validate_diagnostic_target_pages(pages: u64) -> Result<u64, DiagnosticError> {
    if pages == 0 || pages == DIAGNOSTIC_TARGET_PAGES {
        Ok(pages)
    } else {
        Err(DiagnosticError::InvalidTarget(pages))
    }
}

pub(crate) fn validate_diagnostic_target_bytes(bytes: u64) -> Result<u64, DiagnosticError> {
    if !bytes.is_multiple_of(PAGE_SIZE_BYTES) {
        return Err(DiagnosticError::InvalidTargetBytes(bytes));
    }
    let pages = bytes / PAGE_SIZE_BYTES;
    validate_diagnostic_target_pages(pages)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiagnosticError {
    InvalidTarget(u64),
    InvalidTargetBytes(u64),
    WrongLaunch,
    WrongBoot,
    WrongGeneration,
    WrongAuthority,
    ReplayedMessage,
    LateMessage,
    Lockout,
    StaleClear,
    RecoveryError(RecoveryError),
    FrameTooLarge,
    Truncated,
    MagicMismatch,
    VersionMismatch(u16),
    InvalidPayload(String),
    ReuseInconclusive(ProbeInconclusive),
    ReuseFailed(ProbeFailure),
}

impl fmt::Display for DiagnosticError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DiagnosticError {}

/// Fresh authority is bound to one launch, guest boot and device generation.
/// A new launch must obtain a new authority; an old one never authorizes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DiagnosticAuthority {
    pub(crate) authority_id: u64,
    pub(crate) launch_id: String,
    pub(crate) guest_boot_id: String,
    pub(crate) device_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum DiagnosticMessage {
    DriverHeartbeat {
        sequence: u64,
        authority_id: u64,
        launch_id: String,
        guest_boot_id: String,
        device_generation: u64,
        now_ms: u64,
    },
    HelperHeartbeat {
        sequence: u64,
        authority_id: u64,
        launch_id: String,
        guest_boot_id: String,
        device_generation: u64,
        now_ms: u64,
    },
    SetTarget {
        sequence: u64,
        request_id: u64,
        authority_id: u64,
        launch_id: String,
        guest_boot_id: String,
        device_generation: u64,
        target_pages: u64,
        permission_expires_at_ms: u64,
    },
    Clear {
        sequence: u64,
        request_id: u64,
        authority_id: u64,
        launch_id: String,
        guest_boot_id: String,
        device_generation: u64,
        grant_id: Option<GrantId>,
        reason: DiagnosticClearReason,
    },
    Disconnect {
        sequence: u64,
        request_id: u64,
        authority_id: u64,
        launch_id: String,
        guest_boot_id: String,
        device_generation: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DiagnosticClearReason {
    HelperClear,
    DriverDisconnect,
    HelperLost,
    DriverLost,
    CompletionTimeout,
    HoldComplete,
    WorkerClear,
    GuestDistress,
    DeviceError,
    ProtocolError,
}

impl From<&DiagnosticClearReason> for ClearReason {
    fn from(reason: &DiagnosticClearReason) -> Self {
        match reason {
            DiagnosticClearReason::HelperClear | DiagnosticClearReason::HoldComplete => {
                ClearReason::FailedTarget
            }
            DiagnosticClearReason::DriverDisconnect
            | DiagnosticClearReason::HelperLost
            | DiagnosticClearReason::DriverLost => ClearReason::LostEvidence,
            DiagnosticClearReason::CompletionTimeout | DiagnosticClearReason::WorkerClear => {
                ClearReason::FailedTarget
            }
            DiagnosticClearReason::GuestDistress => ClearReason::LostEvidence,
            DiagnosticClearReason::DeviceError | DiagnosticClearReason::ProtocolError => {
                ClearReason::InvalidHealth
            }
        }
    }
}

pub(crate) fn encode_diagnostic_message(
    message: &DiagnosticMessage,
) -> Result<Vec<u8>, DiagnosticError> {
    let payload = serde_json::to_vec(message)
        .map_err(|err| DiagnosticError::InvalidPayload(err.to_string()))?;
    if payload.len() > DIAGNOSTIC_MAX_PAYLOAD {
        return Err(DiagnosticError::FrameTooLarge);
    }
    let mut out = Vec::with_capacity(DIAGNOSTIC_HEADER_LEN + payload.len());
    out.extend_from_slice(&DIAGNOSTIC_FRAME_MAGIC);
    out.extend_from_slice(&DIAGNOSTIC_FRAME_VERSION.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub(crate) fn decode_diagnostic_message(
    bytes: &[u8],
) -> Result<DiagnosticMessage, DiagnosticError> {
    if bytes.len() < DIAGNOSTIC_HEADER_LEN {
        return Err(DiagnosticError::Truncated);
    }
    if bytes[..4] != DIAGNOSTIC_FRAME_MAGIC {
        return Err(DiagnosticError::MagicMismatch);
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != DIAGNOSTIC_FRAME_VERSION {
        return Err(DiagnosticError::VersionMismatch(version));
    }
    let len = u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]) as usize;
    if len > DIAGNOSTIC_MAX_PAYLOAD {
        return Err(DiagnosticError::FrameTooLarge);
    }
    if bytes.len() != DIAGNOSTIC_HEADER_LEN + len {
        return Err(DiagnosticError::Truncated);
    }
    serde_json::from_slice(&bytes[DIAGNOSTIC_HEADER_LEN..])
        .map_err(|err| DiagnosticError::InvalidPayload(err.to_string()))
}

/// Bounded nonblocking frame I/O helper for the inherited socketpair. The
/// descriptors are inherited only by the driver/helper/worker boundary and
/// remain close-on-exec elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiagnosticReadOutcome {
    Message(DiagnosticMessage),
    WouldBlock,
    Closed,
}

#[derive(Debug)]
pub(crate) struct DiagnosticSocketIo {
    fd: RawFd,
    read_buffer: Vec<u8>,
    write_buffer: Vec<u8>,
    write_offset: usize,
    closed: bool,
}

impl DiagnosticSocketIo {
    pub(crate) fn new(fd: RawFd) -> Self {
        Self {
            fd,
            read_buffer: Vec::new(),
            write_buffer: Vec::new(),
            write_offset: 0,
            closed: false,
        }
    }

    pub(crate) fn queue(&mut self, message: &DiagnosticMessage) -> Result<(), DiagnosticError> {
        let frame = encode_diagnostic_message(message)?;
        if self.write_buffer.len() - self.write_offset + frame.len() > DIAGNOSTIC_MAX_FRAME * 4 {
            return Err(DiagnosticError::FrameTooLarge);
        }
        self.write_buffer.extend_from_slice(&frame);
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> Result<bool, DiagnosticError> {
        while self.write_offset < self.write_buffer.len() {
            let remaining = &self.write_buffer[self.write_offset..];
            // SAFETY: fd is a valid socket descriptor and the slice is valid.
            let rc = unsafe {
                libc::write(
                    self.fd,
                    remaining.as_ptr() as *const libc::c_void,
                    remaining.len(),
                )
            };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::EAGAIN) => return Ok(false),
                    Some(libc::EINTR) => continue,
                    _ => return Err(DiagnosticError::InvalidPayload(err.to_string())),
                }
            }
            if rc == 0 {
                return Ok(false);
            }
            self.write_offset += rc as usize;
        }
        self.write_buffer.clear();
        self.write_offset = 0;
        Ok(true)
    }

    pub(crate) fn poll(&mut self) -> Result<DiagnosticReadOutcome, DiagnosticError> {
        loop {
            if self.read_buffer.len() >= DIAGNOSTIC_HEADER_LEN {
                let len = u32::from_le_bytes([
                    self.read_buffer[6],
                    self.read_buffer[7],
                    self.read_buffer[8],
                    self.read_buffer[9],
                ]) as usize;
                if len > DIAGNOSTIC_MAX_PAYLOAD {
                    return Err(DiagnosticError::FrameTooLarge);
                }
                let total = DIAGNOSTIC_HEADER_LEN + len;
                if self.read_buffer.len() >= total {
                    let frame = self.read_buffer[..total].to_vec();
                    self.read_buffer.drain(..total);
                    return decode_diagnostic_message(&frame).map(DiagnosticReadOutcome::Message);
                }
            }
            if self.closed {
                return Ok(DiagnosticReadOutcome::Closed);
            }
            let mut buf = [0u8; 256];
            // SAFETY: fd is a valid socket descriptor and buf is writable.
            let rc =
                unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::EAGAIN) => return Ok(DiagnosticReadOutcome::WouldBlock),
                    Some(libc::EINTR) => continue,
                    Some(libc::ECONNRESET) => {
                        self.closed = true;
                        return Ok(DiagnosticReadOutcome::Closed);
                    }
                    _ => return Err(DiagnosticError::InvalidPayload(err.to_string())),
                }
            }
            if rc == 0 {
                self.closed = true;
                if !self.read_buffer.is_empty() {
                    return Err(DiagnosticError::Truncated);
                }
                return Ok(DiagnosticReadOutcome::Closed);
            }
            if self.read_buffer.len() + rc as usize > DIAGNOSTIC_MAX_FRAME * 4 {
                return Err(DiagnosticError::FrameTooLarge);
            }
            self.read_buffer.extend_from_slice(&buf[..rc as usize]);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticTick {
    pub(crate) clear_requested: bool,
    pub(crate) clear_reason: Option<DiagnosticClearReason>,
    pub(crate) target_pages: u64,
    pub(crate) actual_pages: u64,
    pub(crate) outstanding_pages: u64,
    pub(crate) lockout: bool,
    pub(crate) in_hold: bool,
    pub(crate) recovery_open: bool,
}

/// Fixed-deadline diagnostic state for one launch/device generation. No
/// production code path constructs this; the feature gate keeps the manual
/// endpoint and reuse checks out of normal binaries.
#[derive(Debug, Clone)]
pub(crate) struct DiagnosticSession {
    authority: DiagnosticAuthority,
    last_sequence: u64,
    seen_requests: BTreeSet<u64>,
    driver_live_until_ms: u64,
    helper_live_until_ms: u64,
    last_driver_live_ms: Option<u64>,
    last_helper_live_ms: Option<u64>,
    target_pages: u64,
    active_grant: Option<GrantId>,
    accepted_at_ms: Option<u64>,
    completion_deadline_ms: Option<u64>,
    hold_deadline_ms: Option<u64>,
    worker_clear_deadline_ms: Option<u64>,
    actual_pages: u64,
    outstanding_pages: u64,
    inflate_completed_pages: u64,
    completion_confirmed: bool,
    cleared_at_ms: Option<u64>,
    clearing: bool,
    recovery_verified: bool,
    lockout: bool,
    liveness_failed: bool,
    pending_clear: Option<DiagnosticClearReason>,
    errors: u64,
    target_completed_once: bool,
}

impl DiagnosticSession {
    pub(crate) fn new(authority: DiagnosticAuthority) -> Result<Self, DiagnosticError> {
        if authority.launch_id.is_empty() || authority.guest_boot_id.is_empty() {
            return Err(DiagnosticError::InvalidPayload(
                "diagnostic authority needs launch and boot identity".to_owned(),
            ));
        }
        Ok(Self {
            authority,
            last_sequence: 0,
            seen_requests: BTreeSet::new(),
            driver_live_until_ms: 0,
            helper_live_until_ms: 0,
            last_driver_live_ms: None,
            last_helper_live_ms: None,
            target_pages: 0,
            active_grant: None,
            accepted_at_ms: None,
            completion_deadline_ms: None,
            hold_deadline_ms: None,
            worker_clear_deadline_ms: None,
            actual_pages: 0,
            outstanding_pages: 0,
            inflate_completed_pages: 0,
            completion_confirmed: false,
            cleared_at_ms: None,
            clearing: false,
            recovery_verified: false,
            lockout: false,
            liveness_failed: false,
            pending_clear: None,
            errors: 0,
            target_completed_once: false,
        })
    }

    pub(crate) fn authority(&self) -> &DiagnosticAuthority {
        &self.authority
    }

    pub(crate) fn target_pages(&self) -> u64 {
        self.target_pages
    }

    pub(crate) fn actual_pages(&self) -> u64 {
        self.actual_pages
    }

    pub(crate) fn lockout(&self) -> bool {
        self.lockout
    }

    pub(crate) fn errors(&self) -> u64 {
        self.errors
    }

    pub(crate) fn recovery_verified(&self) -> bool {
        self.recovery_verified
    }

    pub(crate) fn clearing(&self) -> bool {
        self.clearing
    }

    pub(crate) fn take_clear_request(&mut self) -> Option<DiagnosticClearReason> {
        self.pending_clear.take()
    }

    pub(crate) fn last_sequence(&self) -> u64 {
        self.last_sequence
    }

    pub(crate) fn active_grant(&self) -> Option<GrantId> {
        self.active_grant
    }

    pub(crate) fn cleared_at_ms(&self) -> Option<u64> {
        self.cleared_at_ms
    }

    fn fail(&mut self, err: DiagnosticError) -> DiagnosticError {
        self.errors = self.errors.saturating_add(1);
        err
    }

    fn validate_identity(
        &self,
        authority_id: u64,
        launch_id: &str,
        guest_boot_id: &str,
        device_generation: u64,
    ) -> Result<(), DiagnosticError> {
        if authority_id != self.authority.authority_id {
            return Err(DiagnosticError::WrongAuthority);
        }
        if launch_id != self.authority.launch_id {
            return Err(DiagnosticError::WrongLaunch);
        }
        if guest_boot_id != self.authority.guest_boot_id {
            return Err(DiagnosticError::WrongBoot);
        }
        if device_generation != self.authority.device_generation {
            return Err(DiagnosticError::WrongGeneration);
        }
        Ok(())
    }

    fn clear_target(&mut self, reason: DiagnosticClearReason, now_ms: u64) {
        if self.target_pages != 0 {
            self.record_clear(reason, now_ms);
        }
    }

    fn record_clear(&mut self, reason: DiagnosticClearReason, now_ms: u64) {
        self.target_pages = 0;
        self.completion_confirmed = false;
        self.completion_deadline_ms = None;
        self.hold_deadline_ms = None;
        self.worker_clear_deadline_ms = None;
        // Keep the first clear clock and reason: a repeated clear request must
        // not extend the 60-second recovery deadline or erase an earlier cause.
        if self.cleared_at_ms.is_none() {
            self.cleared_at_ms = Some(now_ms);
        }
        self.recovery_verified = false;
        self.clearing = true;
        if self.pending_clear.is_none() {
            self.pending_clear = Some(reason);
        }
    }

    fn expire(&mut self, now_ms: u64) -> bool {
        let mut changed = false;
        // Liveness: three seconds without fresh driver or helper liveness is a
        // failure; a disconnect is handled immediately by its own message.
        if self.target_pages != 0 || self.clearing {
            let driver_ok = self
                .last_driver_live_ms
                .is_some_and(|at| now_ms.saturating_sub(at) < DIAGNOSTIC_LIVENESS_WINDOW_MS);
            let helper_ok = self
                .last_helper_live_ms
                .is_some_and(|at| now_ms.saturating_sub(at) < DIAGNOSTIC_LIVENESS_WINDOW_MS);
            if (!driver_ok || !helper_ok) && !self.liveness_failed {
                self.liveness_failed = true;
                self.lockout = true;
                let reason = if !driver_ok {
                    DiagnosticClearReason::DriverLost
                } else {
                    DiagnosticClearReason::HelperLost
                };
                if self.target_pages != 0 || !self.clearing {
                    self.record_clear(reason, now_ms);
                } else if self.pending_clear.is_none() {
                    self.pending_clear = Some(reason);
                }
                changed = true;
            }
        }
        if self.target_pages != 0 {
            if let Some(deadline) = self.completion_deadline_ms
                && now_ms >= deadline
                && !self.completion_confirmed
            {
                self.clear_target(DiagnosticClearReason::CompletionTimeout, now_ms);
                self.lockout = true;
                changed = true;
            } else if let Some(deadline) = self.hold_deadline_ms
                && now_ms >= deadline
            {
                // Hold has elapsed: clear normally, no lockout.
                self.clear_target(DiagnosticClearReason::HoldComplete, now_ms);
                changed = true;
            } else if let Some(deadline) = self.worker_clear_deadline_ms
                && now_ms >= deadline
            {
                self.clear_target(DiagnosticClearReason::WorkerClear, now_ms);
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn tick(&mut self, now_ms: u64) -> DiagnosticTick {
        let _ = self.expire(now_ms);
        self.check_completion(now_ms);
        DiagnosticTick {
            clear_requested: self.pending_clear.is_some(),
            clear_reason: self.pending_clear,
            target_pages: self.target_pages,
            actual_pages: self.actual_pages,
            outstanding_pages: self.outstanding_pages,
            lockout: self.lockout,
            in_hold: self.target_pages != 0 && self.completion_confirmed,
            recovery_open: self.clearing,
        }
    }

    pub(crate) fn apply_message(
        &mut self,
        message: &DiagnosticMessage,
        now_ms: u64,
    ) -> Result<DiagnosticTick, DiagnosticError> {
        let _ = self.expire(now_ms);
        let sequence = match message {
            DiagnosticMessage::DriverHeartbeat { sequence, .. }
            | DiagnosticMessage::HelperHeartbeat { sequence, .. }
            | DiagnosticMessage::SetTarget { sequence, .. }
            | DiagnosticMessage::Clear { sequence, .. }
            | DiagnosticMessage::Disconnect { sequence, .. } => *sequence,
        };
        if sequence <= self.last_sequence {
            return Err(self.fail(DiagnosticError::ReplayedMessage));
        }
        match message {
            DiagnosticMessage::DriverHeartbeat {
                authority_id,
                launch_id,
                guest_boot_id,
                device_generation,
                now_ms: message_now_ms,
                ..
            } => {
                self.validate_identity(
                    *authority_id,
                    launch_id,
                    guest_boot_id,
                    *device_generation,
                )?;
                if now_ms.saturating_sub(*message_now_ms) >= DIAGNOSTIC_LIVENESS_WINDOW_MS {
                    return Err(self.fail(DiagnosticError::LateMessage));
                }
                self.last_sequence = sequence;
                self.last_driver_live_ms = Some(now_ms);
                self.driver_live_until_ms = now_ms.saturating_add(DIAGNOSTIC_LIVENESS_WINDOW_MS);
            }
            DiagnosticMessage::HelperHeartbeat {
                authority_id,
                launch_id,
                guest_boot_id,
                device_generation,
                now_ms: message_now_ms,
                ..
            } => {
                self.validate_identity(
                    *authority_id,
                    launch_id,
                    guest_boot_id,
                    *device_generation,
                )?;
                if now_ms.saturating_sub(*message_now_ms) >= DIAGNOSTIC_LIVENESS_WINDOW_MS {
                    return Err(self.fail(DiagnosticError::LateMessage));
                }
                self.last_sequence = sequence;
                self.last_helper_live_ms = Some(now_ms);
                self.helper_live_until_ms = now_ms.saturating_add(DIAGNOSTIC_LIVENESS_WINDOW_MS);
            }
            DiagnosticMessage::SetTarget {
                request_id,
                authority_id,
                launch_id,
                guest_boot_id,
                device_generation,
                target_pages,
                permission_expires_at_ms,
                ..
            } => {
                self.validate_identity(
                    *authority_id,
                    launch_id,
                    guest_boot_id,
                    *device_generation,
                )?;
                if self.seen_requests.contains(request_id) {
                    return Err(self.fail(DiagnosticError::ReplayedMessage));
                }
                validate_diagnostic_target_pages(*target_pages).map_err(|err| self.fail(err))?;
                if *target_pages == 0 {
                    // Zero is a valid clear and takes priority over clearing
                    // and lockout state; it must not discard a pending clear
                    // or leave recovery inactive.
                    self.last_sequence = sequence;
                    self.seen_requests.insert(*request_id);
                    self.record_clear(DiagnosticClearReason::HelperClear, now_ms);
                    self.active_grant = None;
                } else {
                    if self.lockout {
                        return Err(self.fail(DiagnosticError::Lockout));
                    }
                    if self.clearing && !self.recovery_verified {
                        return Err(self.fail(DiagnosticError::StaleClear));
                    }
                    if *permission_expires_at_ms <= now_ms
                        || *permission_expires_at_ms > now_ms + DIAGNOSTIC_LIVENESS_WINDOW_MS
                    {
                        return Err(self.fail(DiagnosticError::LateMessage));
                    }
                    self.last_sequence = sequence;
                    self.seen_requests.insert(*request_id);
                    if self.target_pages != 0 {
                        return Err(self.fail(DiagnosticError::InvalidPayload(
                            "diagnostic target already active".to_owned(),
                        )));
                    }
                    if self.actual_pages != 0 || self.outstanding_pages != 0 {
                        return Err(self.fail(DiagnosticError::StaleClear));
                    }
                    self.target_pages = *target_pages;
                    self.active_grant = Some(GrantId {
                        record_nonce: self.authority.authority_id,
                        sequence: *request_id,
                    });
                    self.accepted_at_ms = Some(now_ms);
                    self.completion_deadline_ms = Some(now_ms + COMPLETION_DEADLINE_MS);
                    // Hold starts when the full target is achieved; before
                    // that the 15 s completion deadline is the safety clock.
                    self.hold_deadline_ms = None;
                    self.worker_clear_deadline_ms = Some(now_ms + DIAGNOSTIC_WORKER_CLEAR_MS);
                    self.clearing = false;
                    self.cleared_at_ms = None;
                    self.recovery_verified = false;
                    self.completion_confirmed = false;
                    self.inflate_completed_pages = 0;
                    self.pending_clear = None;
                    self.target_completed_once = false;
                }
            }
            DiagnosticMessage::Clear {
                authority_id,
                launch_id,
                guest_boot_id,
                device_generation,
                reason,
                ..
            } => {
                self.validate_identity(
                    *authority_id,
                    launch_id,
                    guest_boot_id,
                    *device_generation,
                )?;
                self.last_sequence = sequence;
                self.record_clear(*reason, now_ms);
                if matches!(reason, DiagnosticClearReason::GuestDistress) {
                    self.lockout = true;
                }
            }
            DiagnosticMessage::Disconnect {
                authority_id,
                launch_id,
                guest_boot_id,
                device_generation,
                ..
            } => {
                self.validate_identity(
                    *authority_id,
                    launch_id,
                    guest_boot_id,
                    *device_generation,
                )?;
                self.last_sequence = sequence;
                self.last_driver_live_ms = None;
                self.liveness_failed = true;
                self.lockout = true;
                self.record_clear(DiagnosticClearReason::DriverDisconnect, now_ms);
            }
        }
        Ok(self.tick(now_ms))
    }

    fn check_completion(&mut self, now_ms: u64) {
        if self.target_pages == 0
            || self.completion_confirmed
            || self.actual_pages != self.target_pages
            || self.inflate_completed_pages < self.target_pages
            || self.outstanding_pages < self.target_pages
        {
            return;
        }
        self.completion_confirmed = true;
        self.target_completed_once = true;
        self.hold_deadline_ms = Some(now_ms.saturating_add(DIAGNOSTIC_HOLD_MS));
    }

    pub(crate) fn note_inflate_complete(
        &mut self,
        pages: u64,
        now_ms: u64,
    ) -> Result<(), DiagnosticError> {
        if self.lockout {
            return Err(self.fail(DiagnosticError::Lockout));
        }
        if self.target_pages == 0 || pages > self.target_pages {
            return Err(self.fail(DiagnosticError::InvalidTarget(pages)));
        }
        // Accumulate device inflate completions for this target. Outstanding
        // pages are tracked independently through note_outstanding and guest
        // actual through note_actual; completion needs all three.
        self.inflate_completed_pages = self.inflate_completed_pages.saturating_add(pages);
        self.check_completion(now_ms);
        Ok(())
    }

    pub(crate) fn note_actual(
        &mut self,
        actual_pages: u64,
        now_ms: u64,
    ) -> Result<(), DiagnosticError> {
        if self.target_pages == 0 {
            if actual_pages > self.actual_pages {
                return Err(self.fail(DiagnosticError::StaleClear));
            }
            self.actual_pages = actual_pages;
            return Ok(());
        }
        if actual_pages > self.target_pages || actual_pages < self.actual_pages {
            return Err(self.fail(DiagnosticError::StaleClear));
        }
        self.actual_pages = actual_pages;
        self.check_completion(now_ms);
        Ok(())
    }

    pub(crate) fn note_outstanding(&mut self, pages: u64) {
        self.outstanding_pages = pages;
    }

    /// Verify recovery within 60 seconds of clear. A clear request alone does
    /// not prove zero target/actual/outstanding or restored capacity.
    pub(crate) fn verify_recovery(
        &mut self,
        evidence: &RecoveryEvidence,
    ) -> Result<(), DiagnosticError> {
        let clear_at = self.cleared_at_ms.ok_or(DiagnosticError::StaleClear)?;
        let now = evidence.now_ms;
        if now < clear_at || now.saturating_sub(clear_at) > DIAGNOSTIC_RECOVERY_MS {
            return Err(self.fail(DiagnosticError::LateMessage));
        }
        evidence
            .verify()
            .map_err(|err| self.fail(DiagnosticError::RecoveryError(err)))?;
        if self.target_pages != 0 || self.actual_pages != 0 || self.outstanding_pages != 0 {
            return Err(self.fail(DiagnosticError::StaleClear));
        }
        self.recovery_verified = true;
        self.clearing = false;
        Ok(())
    }
}

// Add RecoveryError variant via a tiny wrapper? Keep DiagnosticError enum
// exhaustive; we referenced RecoveryError above, add it through the Display
// implementation below.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReuseProbePassReason {
    ReturnedFrameReused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeInconclusive {
    AccessMissing,
    NoMatchingReturnedFrame,
    AmbiguousOwnership,
    GenerationMismatch,
    ProbeNotAttempted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeFailure {
    AllocationTooLarge,
    DataMismatch,
    SafetyBreach,
    CapacityNotRestored,
    ExcludedPageCredited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReuseProbeVerdict {
    Pass(ReuseProbePassReason),
    Inconclusive(ProbeInconclusive),
    Fail(ProbeFailure),
}

/// Test-only probe metadata, not buffer logic. A match proves reuse of at
/// least one returned page, never whole-byte or physical host recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReuseProbeObservation {
    pub(crate) allocation_bytes: u64,
    pub(crate) capacity_restored_within_60s: bool,
    pub(crate) safe_headroom_present: bool,
    pub(crate) safety_breach: bool,
    pub(crate) data_mismatch: bool,
    pub(crate) access_missing: bool,
    pub(crate) generation_matches: bool,
    pub(crate) ambiguous_ownership: bool,
    pub(crate) excluded_pages_only: bool,
    pub(crate) stable_returned_frame_matched: bool,
    pub(crate) write_readback_matched: bool,
    pub(crate) target_completed: bool,
    pub(crate) recovery_verified: bool,
}

pub(crate) fn evaluate_reuse_probe(observation: &ReuseProbeObservation) -> ReuseProbeVerdict {
    if observation.allocation_bytes > DIAGNOSTIC_PROBE_MAX_BYTES {
        return ReuseProbeVerdict::Fail(ProbeFailure::AllocationTooLarge);
    }
    if observation.safety_breach || !observation.safe_headroom_present {
        return ReuseProbeVerdict::Fail(ProbeFailure::SafetyBreach);
    }
    if observation.data_mismatch || !observation.write_readback_matched {
        return ReuseProbeVerdict::Fail(ProbeFailure::DataMismatch);
    }
    if !observation.capacity_restored_within_60s {
        return ReuseProbeVerdict::Fail(ProbeFailure::CapacityNotRestored);
    }
    if observation.excluded_pages_only {
        return ReuseProbeVerdict::Fail(ProbeFailure::ExcludedPageCredited);
    }
    if observation.access_missing {
        return ReuseProbeVerdict::Inconclusive(ProbeInconclusive::AccessMissing);
    }
    if !observation.generation_matches {
        return ReuseProbeVerdict::Inconclusive(ProbeInconclusive::GenerationMismatch);
    }
    if observation.ambiguous_ownership {
        return ReuseProbeVerdict::Inconclusive(ProbeInconclusive::AmbiguousOwnership);
    }
    if !observation.target_completed || !observation.recovery_verified {
        return ReuseProbeVerdict::Inconclusive(ProbeInconclusive::ProbeNotAttempted);
    }
    if !observation.stable_returned_frame_matched {
        return ReuseProbeVerdict::Inconclusive(ProbeInconclusive::NoMatchingReturnedFrame);
    }
    ReuseProbeVerdict::Pass(ReuseProbePassReason::ReturnedFrameReused)
}

pub(crate) const fn diagnostic_pair_count() -> usize {
    DIAGNOSTIC_PAIRS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::session::balloon::DIAGNOSTIC_TARGET_BYTES;
    use crate::runtime::session::balloon::MIB_BYTES;

    fn authority(id: u64, launch: &str) -> DiagnosticAuthority {
        DiagnosticAuthority {
            authority_id: id,
            launch_id: launch.to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
        }
    }

    fn set(sequence: u64, request_id: u64, target: u64, now: u64) -> DiagnosticMessage {
        DiagnosticMessage::SetTarget {
            sequence,
            request_id,
            authority_id: 1,
            launch_id: "launch-a".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            target_pages: target,
            permission_expires_at_ms: now + 3000,
        }
    }

    #[test]
    fn only_zero_and_256_mib_targets_are_valid() {
        assert_eq!(validate_diagnostic_target_pages(0), Ok(0));
        assert_eq!(
            validate_diagnostic_target_pages(DIAGNOSTIC_TARGET_PAGES),
            Ok(DIAGNOSTIC_TARGET_PAGES)
        );
        assert_eq!(
            validate_diagnostic_target_bytes(DIAGNOSTIC_TARGET_BYTES),
            Ok(DIAGNOSTIC_TARGET_PAGES)
        );
        for bad in [
            1,
            4096,
            DIAGNOSTIC_TARGET_PAGES - 1,
            DIAGNOSTIC_TARGET_PAGES + 1,
        ] {
            assert!(validate_diagnostic_target_pages(bad).is_err());
        }
        assert!(validate_diagnostic_target_bytes(256 * MIB_BYTES + 1).is_err());
    }

    #[test]
    fn diagnostic_frames_round_trip_and_bound_payloads() {
        let message = set(1, 1, DIAGNOSTIC_TARGET_PAGES, 1000);
        let frame = encode_diagnostic_message(&message).unwrap();
        assert_eq!(decode_diagnostic_message(&frame).unwrap(), message);
        let mut bad = frame.clone();
        bad[0] = b'X';
        assert_eq!(
            decode_diagnostic_message(&bad).unwrap_err(),
            DiagnosticError::MagicMismatch
        );
        assert_eq!(
            decode_diagnostic_message(&frame[..5]).unwrap_err(),
            DiagnosticError::Truncated
        );
    }

    #[test]
    fn diagnostic_session_enforces_fixed_deadlines_liveness_and_fresh_authority() {
        let mut session = DiagnosticSession::new(authority(1, "launch-a")).unwrap();
        // Initial heartbeats for both sides.
        let driver_hb = DiagnosticMessage::DriverHeartbeat {
            sequence: 1,
            authority_id: 1,
            launch_id: "launch-a".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            now_ms: 1000,
        };
        let helper_hb = DiagnosticMessage::HelperHeartbeat {
            sequence: 2,
            authority_id: 1,
            launch_id: "launch-a".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            now_ms: 1000,
        };
        session.apply_message(&driver_hb, 1000).unwrap();
        session.apply_message(&helper_hb, 1000).unwrap();
        // Invalid target rejected.
        assert_eq!(
            session.apply_message(&set(3, 1, 1, 1000), 1000),
            Err(DiagnosticError::InvalidTarget(1))
        );
        // 256 MiB accepted; completion must be within 15s and hold is 10s
        // after the target is achieved.
        let tick = session
            .apply_message(&set(4, 1, DIAGNOSTIC_TARGET_PAGES, 1000), 1000)
            .unwrap();
        assert_eq!(tick.target_pages, DIAGNOSTIC_TARGET_PAGES);
        session.note_actual(DIAGNOSTIC_TARGET_PAGES, 1000).unwrap();
        session.note_outstanding(DIAGNOSTIC_TARGET_PAGES);
        session
            .note_inflate_complete(DIAGNOSTIC_TARGET_PAGES, 1000)
            .unwrap();
        // Fresh liveness every second keeps the session open; hold completes
        // and clears at 10 seconds without lockout.
        for step in 1..=10u64 {
            let now = 1000 + step * 1000;
            let d = DiagnosticMessage::DriverHeartbeat {
                sequence: 4 + step * 2,
                authority_id: 1,
                launch_id: "launch-a".to_owned(),
                guest_boot_id: "boot-a".to_owned(),
                device_generation: 1,
                now_ms: now,
            };
            let h = DiagnosticMessage::HelperHeartbeat {
                sequence: 5 + step * 2,
                authority_id: 1,
                launch_id: "launch-a".to_owned(),
                guest_boot_id: "boot-a".to_owned(),
                device_generation: 1,
                now_ms: now,
            };
            session.apply_message(&d, now).unwrap();
            session.apply_message(&h, now).unwrap();
            let tick = session.tick(now);
            if step == 10 {
                assert_eq!(tick.clear_reason, Some(DiagnosticClearReason::HoldComplete));
                assert_eq!(tick.target_pages, 0);
                assert!(!tick.lockout);
            }
        }

        // Lost driver liveness (helper heartbeats cannot mask it) clears and
        // locks out within 3 seconds.
        let mut lost = DiagnosticSession::new(authority(2, "launch-b")).unwrap();
        let d = DiagnosticMessage::DriverHeartbeat {
            sequence: 1,
            authority_id: 2,
            launch_id: "launch-b".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            now_ms: 0,
        };
        let h = DiagnosticMessage::HelperHeartbeat {
            sequence: 2,
            authority_id: 2,
            launch_id: "launch-b".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            now_ms: 0,
        };
        lost.apply_message(&d, 0).unwrap();
        lost.apply_message(&h, 0).unwrap();
        let target = DiagnosticMessage::SetTarget {
            sequence: 3,
            request_id: 1,
            authority_id: 2,
            launch_id: "launch-b".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            target_pages: DIAGNOSTIC_TARGET_PAGES,
            permission_expires_at_ms: 3000,
        };
        lost.apply_message(&target, 0).unwrap();
        // Helper heartbeats continue; driver stops at 0. At 3000 ms (3s) clear.
        for step in 1..=3u64 {
            let now = step * 1000;
            let hb = DiagnosticMessage::HelperHeartbeat {
                sequence: 3 + step,
                authority_id: 2,
                launch_id: "launch-b".to_owned(),
                guest_boot_id: "boot-a".to_owned(),
                device_generation: 1,
                now_ms: now,
            };
            lost.apply_message(&hb, now).unwrap();
        }
        let tick = lost.tick(3000);
        assert!(tick.clear_requested);
        assert_eq!(tick.clear_reason, Some(DiagnosticClearReason::DriverLost));
        assert!(tick.lockout);
        assert_eq!(tick.target_pages, 0);
        // Locked out session rejects fresh authority reuse.
        assert_eq!(
            lost.apply_message(
                &DiagnosticMessage::SetTarget {
                    sequence: 100,
                    request_id: 2,
                    authority_id: 2,
                    launch_id: "launch-b".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    target_pages: DIAGNOSTIC_TARGET_PAGES,
                    permission_expires_at_ms: 6000,
                },
                3100,
            ),
            Err(DiagnosticError::Lockout)
        );
        // A new launch needs a fresh authority; an old authority cannot act.
        let mut fresh = DiagnosticSession::new(authority(3, "launch-c")).unwrap();
        assert_eq!(
            fresh.apply_message(
                &DiagnosticMessage::Disconnect {
                    sequence: 1,
                    request_id: 1,
                    authority_id: 2,
                    launch_id: "launch-b".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                },
                1000,
            ),
            Err(DiagnosticError::WrongAuthority)
        );
    }

    #[test]
    fn diagnostic_disconnect_clear_priority_and_completion_timeout_lockout() {
        let mut session = DiagnosticSession::new(authority(1, "launch-a")).unwrap();
        let hb = DiagnosticMessage::HelperHeartbeat {
            sequence: 1,
            authority_id: 1,
            launch_id: "launch-a".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            now_ms: 0,
        };
        session.apply_message(&hb, 0).unwrap();
        let d = DiagnosticMessage::DriverHeartbeat {
            sequence: 2,
            authority_id: 1,
            launch_id: "launch-a".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            now_ms: 0,
        };
        session.apply_message(&d, 0).unwrap();
        session
            .apply_message(&set(3, 1, DIAGNOSTIC_TARGET_PAGES, 0), 0)
            .unwrap();
        // Completion timeout at 15s clears and locks out.
        for step in 1..=15u64 {
            let now = step * 1000;
            let d = DiagnosticMessage::DriverHeartbeat {
                sequence: 3 + step * 2,
                authority_id: 1,
                launch_id: "launch-a".to_owned(),
                guest_boot_id: "boot-a".to_owned(),
                device_generation: 1,
                now_ms: now,
            };
            let h = DiagnosticMessage::HelperHeartbeat {
                sequence: 4 + step * 2,
                authority_id: 1,
                launch_id: "launch-a".to_owned(),
                guest_boot_id: "boot-a".to_owned(),
                device_generation: 1,
                now_ms: now,
            };
            session.apply_message(&d, now).unwrap();
            session.apply_message(&h, now).unwrap();
        }
        let tick = session.tick(15_000);
        assert_eq!(
            tick.clear_reason,
            Some(DiagnosticClearReason::CompletionTimeout)
        );
        assert!(tick.lockout);

        // Disconnect message clears immediately.
        let mut conn = DiagnosticSession::new(authority(5, "launch-d")).unwrap();
        let hb = DiagnosticMessage::HelperHeartbeat {
            sequence: 1,
            authority_id: 5,
            launch_id: "launch-d".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            now_ms: 0,
        };
        conn.apply_message(&hb, 0).unwrap();
        let d = DiagnosticMessage::DriverHeartbeat {
            sequence: 2,
            authority_id: 5,
            launch_id: "launch-d".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            now_ms: 0,
        };
        conn.apply_message(&d, 0).unwrap();
        conn.apply_message(
            &DiagnosticMessage::SetTarget {
                sequence: 3,
                request_id: 1,
                authority_id: 5,
                launch_id: "launch-d".to_owned(),
                guest_boot_id: "boot-a".to_owned(),
                device_generation: 1,
                target_pages: DIAGNOSTIC_TARGET_PAGES,
                permission_expires_at_ms: 3000,
            },
            0,
        )
        .unwrap();
        let tick = conn
            .apply_message(
                &DiagnosticMessage::Disconnect {
                    sequence: 4,
                    request_id: 1,
                    authority_id: 5,
                    launch_id: "launch-d".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                },
                500,
            )
            .unwrap();
        assert_eq!(
            tick.clear_reason,
            Some(DiagnosticClearReason::DriverDisconnect)
        );
        assert_eq!(tick.target_pages, 0);
        assert!(tick.lockout);

        // Clear message priority while active.
        let mut prio = DiagnosticSession::new(authority(7, "launch-e")).unwrap();
        prio.apply_message(
            &DiagnosticMessage::HelperHeartbeat {
                sequence: 1,
                authority_id: 7,
                launch_id: "launch-e".to_owned(),
                guest_boot_id: "boot-a".to_owned(),
                device_generation: 1,
                now_ms: 0,
            },
            0,
        )
        .unwrap();
        prio.apply_message(
            &DiagnosticMessage::DriverHeartbeat {
                sequence: 2,
                authority_id: 7,
                launch_id: "launch-e".to_owned(),
                guest_boot_id: "boot-a".to_owned(),
                device_generation: 1,
                now_ms: 0,
            },
            0,
        )
        .unwrap();
        prio.apply_message(
            &DiagnosticMessage::SetTarget {
                sequence: 3,
                request_id: 1,
                authority_id: 7,
                launch_id: "launch-e".to_owned(),
                guest_boot_id: "boot-a".to_owned(),
                device_generation: 1,
                target_pages: DIAGNOSTIC_TARGET_PAGES,
                permission_expires_at_ms: 3000,
            },
            0,
        )
        .unwrap();
        let tick = prio
            .apply_message(
                &DiagnosticMessage::Clear {
                    sequence: 4,
                    request_id: 1,
                    authority_id: 7,
                    launch_id: "launch-e".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    grant_id: None,
                    reason: DiagnosticClearReason::HelperClear,
                },
                1000,
            )
            .unwrap();
        assert_eq!(tick.target_pages, 0);
        assert_eq!(tick.clear_reason, Some(DiagnosticClearReason::HelperClear));
    }

    fn recovery_evidence(clear_at_ms: u64, now_ms: u64) -> RecoveryEvidence {
        RecoveryEvidence {
            target_pages: 0,
            actual_pages: 0,
            outstanding_pages: 0,
            guest_nr_balloon_pages: 0,
            device_outstanding_pages: 0,
            device_inflate_completed_pages: DIAGNOSTIC_TARGET_PAGES,
            guest_inflate_pages: DIAGNOSTIC_TARGET_PAGES,
            device_deflate_completed_pages: DIAGNOSTIC_TARGET_PAGES,
            guest_deflate_pages: DIAGNOSTIC_TARGET_PAGES,
            device_migration_pages: 0,
            guest_migration_pages: 0,
            fresh_health: true,
            workload_progress_counter: 2,
            previous_workload_progress_counter: 1,
            clear_at_ms,
            now_ms,
        }
    }

    #[test]
    fn completion_requires_device_completions_actual_and_outstanding() {
        let mut session = DiagnosticSession::new(authority(1, "launch-a")).unwrap();
        let hb = |sequence, now| {
            vec![
                DiagnosticMessage::DriverHeartbeat {
                    sequence,
                    authority_id: 1,
                    launch_id: "launch-a".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    now_ms: now,
                },
                DiagnosticMessage::HelperHeartbeat {
                    sequence: sequence + 1,
                    authority_id: 1,
                    launch_id: "launch-a".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    now_ms: now,
                },
            ]
        };
        for message in hb(1, 0) {
            session.apply_message(&message, 0).unwrap();
        }
        session
            .apply_message(&set(3, 1, DIAGNOSTIC_TARGET_PAGES, 0), 0)
            .unwrap();

        // Guest actual alone does not confirm completion.
        session.note_actual(DIAGNOSTIC_TARGET_PAGES, 100).unwrap();
        assert!(!session.tick(100).in_hold);

        // Device inflate completions plus actual still need outstanding pages.
        session
            .note_inflate_complete(DIAGNOSTIC_TARGET_PAGES, 200)
            .unwrap();
        let tick = session.tick(200);
        assert!(!tick.in_hold);
        assert!(tick.clear_reason.is_none());

        // No completion confirmation can arrive from device completions alone
        // when actual is still short.
        let mut actual_short = DiagnosticSession::new(authority(2, "launch-b")).unwrap();
        actual_short
            .apply_message(
                &DiagnosticMessage::DriverHeartbeat {
                    sequence: 1,
                    authority_id: 2,
                    launch_id: "launch-b".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    now_ms: 0,
                },
                0,
            )
            .unwrap();
        actual_short
            .apply_message(
                &DiagnosticMessage::HelperHeartbeat {
                    sequence: 2,
                    authority_id: 2,
                    launch_id: "launch-b".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    now_ms: 0,
                },
                0,
            )
            .unwrap();
        actual_short
            .apply_message(
                &DiagnosticMessage::SetTarget {
                    sequence: 3,
                    request_id: 1,
                    authority_id: 2,
                    launch_id: "launch-b".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    target_pages: DIAGNOSTIC_TARGET_PAGES,
                    permission_expires_at_ms: 3000,
                },
                0,
            )
            .unwrap();
        actual_short.note_outstanding(DIAGNOSTIC_TARGET_PAGES);
        actual_short
            .note_inflate_complete(DIAGNOSTIC_TARGET_PAGES, 100)
            .unwrap();
        assert!(!actual_short.tick(100).in_hold);

        // All three confirm; hold starts at that point.
        session.note_outstanding(DIAGNOSTIC_TARGET_PAGES);
        session.note_actual(DIAGNOSTIC_TARGET_PAGES, 300).unwrap();
        assert!(session.tick(300).in_hold);
    }

    #[test]
    fn set_target_zero_keeps_clear_priority_and_opens_recovery() {
        let mut session = DiagnosticSession::new(authority(1, "launch-a")).unwrap();
        let driver = DiagnosticMessage::DriverHeartbeat {
            sequence: 1,
            authority_id: 1,
            launch_id: "launch-a".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            now_ms: 0,
        };
        let helper = DiagnosticMessage::HelperHeartbeat {
            sequence: 2,
            authority_id: 1,
            launch_id: "launch-a".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            device_generation: 1,
            now_ms: 0,
        };
        session.apply_message(&driver, 0).unwrap();
        session.apply_message(&helper, 0).unwrap();
        session
            .apply_message(&set(3, 1, DIAGNOSTIC_TARGET_PAGES, 0), 0)
            .unwrap();
        session.note_actual(DIAGNOSTIC_TARGET_PAGES, 100).unwrap();
        session.note_outstanding(DIAGNOSTIC_TARGET_PAGES);
        session
            .note_inflate_complete(DIAGNOSTIC_TARGET_PAGES, 100)
            .unwrap();
        assert!(session.tick(100).in_hold);

        let tick = session.apply_message(&set(4, 2, 0, 1000), 1000).unwrap();
        assert!(tick.clear_requested);
        assert_eq!(tick.clear_reason, Some(DiagnosticClearReason::HelperClear));
        assert_eq!(tick.target_pages, 0);
        assert!(tick.recovery_open);
        assert_eq!(tick.actual_pages, DIAGNOSTIC_TARGET_PAGES);
        assert_eq!(tick.outstanding_pages, DIAGNOSTIC_TARGET_PAGES);
        assert!(!session.recovery_verified());

        // A clear request alone does not verify recovery while pages remain.
        assert_eq!(
            session.verify_recovery(&recovery_evidence(1000, 2000)),
            Err(DiagnosticError::StaleClear)
        );
        assert!(session.tick(2000).recovery_open);

        session.note_actual(0, 2100).unwrap();
        session.note_outstanding(0);
        session
            .verify_recovery(&recovery_evidence(1000, 2200))
            .unwrap();
        assert!(session.recovery_verified());
        let tick = session.tick(2200);
        assert!(!tick.recovery_open);
        assert_eq!(tick.clear_reason, Some(DiagnosticClearReason::HelperClear));

        // A valid zero clear is still accepted after distress/lockout and
        // does not erase the earlier clear reason.
        let mut distressed = DiagnosticSession::new(authority(2, "launch-b")).unwrap();
        distressed
            .apply_message(
                &DiagnosticMessage::DriverHeartbeat {
                    sequence: 1,
                    authority_id: 2,
                    launch_id: "launch-b".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    now_ms: 0,
                },
                0,
            )
            .unwrap();
        distressed
            .apply_message(
                &DiagnosticMessage::HelperHeartbeat {
                    sequence: 2,
                    authority_id: 2,
                    launch_id: "launch-b".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    now_ms: 0,
                },
                0,
            )
            .unwrap();
        distressed
            .apply_message(
                &DiagnosticMessage::SetTarget {
                    sequence: 3,
                    request_id: 1,
                    authority_id: 2,
                    launch_id: "launch-b".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    target_pages: DIAGNOSTIC_TARGET_PAGES,
                    permission_expires_at_ms: 3000,
                },
                0,
            )
            .unwrap();
        let tick = distressed
            .apply_message(
                &DiagnosticMessage::Clear {
                    sequence: 4,
                    request_id: 1,
                    authority_id: 2,
                    launch_id: "launch-b".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    grant_id: None,
                    reason: DiagnosticClearReason::GuestDistress,
                },
                500,
            )
            .unwrap();
        assert_eq!(
            tick.clear_reason,
            Some(DiagnosticClearReason::GuestDistress)
        );
        assert!(tick.lockout);
        let tick = distressed
            .apply_message(
                &DiagnosticMessage::SetTarget {
                    sequence: 5,
                    request_id: 2,
                    authority_id: 2,
                    launch_id: "launch-b".to_owned(),
                    guest_boot_id: "boot-a".to_owned(),
                    device_generation: 1,
                    target_pages: 0,
                    permission_expires_at_ms: 3500,
                },
                700,
            )
            .unwrap();
        assert!(tick.clear_requested);
        assert_eq!(
            tick.clear_reason,
            Some(DiagnosticClearReason::GuestDistress)
        );
        assert!(tick.lockout);
        assert!(tick.recovery_open);
        assert_eq!(tick.target_pages, 0);
    }

    #[test]
    fn socket_poll_distinguishes_would_block_from_eof_disconnect() {
        let mut fds = [0i32; 2];
        // SAFETY: fds is a valid array for socketpair.
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK,
                0,
                fds.as_mut_ptr(),
            )
        };
        assert_eq!(rc, 0);
        let mut local = DiagnosticSocketIo::new(fds[0]);
        assert_eq!(local.poll().unwrap(), DiagnosticReadOutcome::WouldBlock);

        let mut peer = DiagnosticSocketIo::new(fds[1]);
        let message = set(1, 1, DIAGNOSTIC_TARGET_PAGES, 1000);
        peer.queue(&message).unwrap();
        assert!(peer.flush().unwrap());
        assert_eq!(
            local.poll().unwrap(),
            DiagnosticReadOutcome::Message(message)
        );

        // Closing the peer yields a distinct Closed outcome, not "no message".
        // SAFETY: fds[1] is open and closed exactly once here.
        assert_eq!(unsafe { libc::close(fds[1]) }, 0);
        assert_eq!(local.poll().unwrap(), DiagnosticReadOutcome::Closed);
        assert_eq!(local.poll().unwrap(), DiagnosticReadOutcome::Closed);
        // SAFETY: fds[0] is open and closed exactly once here.
        assert_eq!(unsafe { libc::close(fds[0]) }, 0);
    }

    #[test]
    fn reuse_probe_metadata_checks_fail_and_inconclusive_cases() {
        let base = ReuseProbeObservation {
            allocation_bytes: 64 * MIB_BYTES,
            capacity_restored_within_60s: true,
            safe_headroom_present: true,
            safety_breach: false,
            data_mismatch: false,
            access_missing: false,
            generation_matches: true,
            ambiguous_ownership: false,
            excluded_pages_only: false,
            stable_returned_frame_matched: true,
            write_readback_matched: true,
            target_completed: true,
            recovery_verified: true,
        };
        assert_eq!(
            evaluate_reuse_probe(&base),
            ReuseProbeVerdict::Pass(ReuseProbePassReason::ReturnedFrameReused)
        );
        let mut oversized = base.clone();
        oversized.allocation_bytes = 64 * MIB_BYTES + 1;
        assert_eq!(
            evaluate_reuse_probe(&oversized),
            ReuseProbeVerdict::Fail(ProbeFailure::AllocationTooLarge)
        );
        let mut missing = base.clone();
        missing.access_missing = true;
        assert_eq!(
            evaluate_reuse_probe(&missing),
            ReuseProbeVerdict::Inconclusive(ProbeInconclusive::AccessMissing)
        );
        let mut no_match = base.clone();
        no_match.stable_returned_frame_matched = false;
        assert_eq!(
            evaluate_reuse_probe(&no_match),
            ReuseProbeVerdict::Inconclusive(ProbeInconclusive::NoMatchingReturnedFrame)
        );
        let mut mismatch = base.clone();
        mismatch.data_mismatch = true;
        assert_eq!(
            evaluate_reuse_probe(&mismatch),
            ReuseProbeVerdict::Fail(ProbeFailure::DataMismatch)
        );
        let mut breach = base.clone();
        breach.safety_breach = true;
        assert_eq!(
            evaluate_reuse_probe(&breach),
            ReuseProbeVerdict::Fail(ProbeFailure::SafetyBreach)
        );
        let mut excluded = base.clone();
        excluded.excluded_pages_only = true;
        assert_eq!(
            evaluate_reuse_probe(&excluded),
            ReuseProbeVerdict::Fail(ProbeFailure::ExcludedPageCredited)
        );
        let mut ambiguous = base.clone();
        ambiguous.ambiguous_ownership = true;
        assert_eq!(
            evaluate_reuse_probe(&ambiguous),
            ReuseProbeVerdict::Inconclusive(ProbeInconclusive::AmbiguousOwnership)
        );
    }
}
