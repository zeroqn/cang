//! Worker-side bounded control protocol and independent safety state
//! (issues 05, 06, 09). Pure state with injected host monotonic clocks.

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::os::fd::RawFd;

use serde::{Deserialize, Serialize};

use super::{
    COMPLETION_DEADLINE_MS, DIAGNOSTIC_LIVENESS_WINDOW_MS, GROUP_MAX_HOLD_MS, GrantId,
    PAGE_SIZE_BYTES, WORKER_PERMISSION_WINDOW_MS,
};

pub(crate) const FRAME_MAGIC: [u8; 4] = *b"CBAL";
pub(crate) const FRAME_VERSION: u16 = 1;
pub(crate) const FRAME_HEADER_LEN: usize = 4 + 2 + 4;
pub(crate) const MAX_FRAME_PAYLOAD: usize = 1024;
pub(crate) const MAX_FRAME_BYTES: usize = FRAME_HEADER_LEN + MAX_FRAME_PAYLOAD;
pub(crate) const MAX_DECODER_BUFFER_BYTES: usize = MAX_FRAME_BYTES * 4;
#[cfg(feature = "balloon-diagnostic")]
pub(crate) const MAX_QUEUED_WRITE_BYTES: usize = 1024 * 1024;
#[cfg(not(feature = "balloon-diagnostic"))]
pub(crate) const MAX_QUEUED_WRITE_BYTES: usize = MAX_FRAME_BYTES * 4;
pub(crate) const MAX_TARGET_PAGES: u64 = super::DIAGNOSTIC_TARGET_PAGES; // 256 MiB cap

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkerClearReason {
    HelperClear,
    HoldExpired,
    CompletionTimeout,
    PermissionExpired,
    DeviceError,
    GuestDistress,
    ProtocolError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ControlMessage {
    SetTarget {
        sequence: u64,
        launch_id: String,
        device_generation: u64,
        grant_id: GrantId,
        target_pages: u64,
        accepted_at_ms: u64,
        completion_deadline_ms: u64,
        hold_deadline_ms: u64,
        permission_expires_at_ms: u64,
    },
    UpdatePermission {
        sequence: u64,
        launch_id: String,
        device_generation: u64,
        permission_expires_at_ms: u64,
    },
    Clear {
        sequence: u64,
        launch_id: String,
        device_generation: u64,
        grant_id: Option<GrantId>,
        reason: WorkerClearReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProtocolError {
    FrameTooLarge,
    Truncated,
    MagicMismatch,
    VersionMismatch(u16),
    InvalidPayload(String),
    BufferOverflow,
    QueueFull,
    Io(String),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge => write!(f, "frame exceeds bound"),
            Self::Truncated => write!(f, "frame is truncated"),
            Self::MagicMismatch => write!(f, "frame magic mismatch"),
            Self::VersionMismatch(v) => write!(f, "unsupported frame version {v}"),
            Self::InvalidPayload(m) => write!(f, "invalid frame payload: {m}"),
            Self::BufferOverflow => write!(f, "frame decoder buffer overflow"),
            Self::QueueFull => write!(f, "frame write queue overflow"),
            Self::Io(m) => write!(f, "frame I/O error: {m}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkerError {
    Protocol(ProtocolError),
    WrongLaunch,
    WrongGeneration,
    WrongGrant,
    ReplayedSequence { sequence: u64, last: u64 },
    ReplayedGrant(GrantId),
    ConflictingGrant,
    PermissionExpired,
    InvalidPermissionWindow,
    LockedOut,
    TargetBusy,
    InvalidTarget(u64),
    InvalidDeadlines,
    InvalidCompletion(u64),
    StaleActual(u64),
    DeviceError(String),
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(err) => write!(f, "{err}"),
            Self::WrongLaunch => write!(f, "message belongs to another launch"),
            Self::WrongGeneration => write!(f, "message belongs to another device generation"),
            Self::WrongGrant => write!(f, "message does not match the active grant"),
            Self::ReplayedSequence { sequence, last } => {
                write!(f, "sequence {sequence} is not newer than {last}")
            }
            Self::ReplayedGrant(id) => write!(f, "grant {id} was already used"),
            Self::ConflictingGrant => write!(f, "grant repeats with different parameters"),
            Self::PermissionExpired => write!(f, "worker permission expired"),
            Self::InvalidPermissionWindow => {
                write!(f, "permission expiry is outside the allowed window")
            }
            Self::LockedOut => write!(f, "worker is locked out for this launch"),
            Self::TargetBusy => write!(f, "another target is still active or unreconciled"),
            Self::InvalidTarget(v) => write!(f, "invalid absolute target {v} pages"),
            Self::InvalidDeadlines => write!(f, "deadlines exceed the fixed limits"),
            Self::InvalidCompletion(v) => write!(f, "completion exceeds target: {v}"),
            Self::StaleActual(v) => write!(f, "stale or invalid actual report {v}"),
            Self::DeviceError(m) => write!(f, "device error: {m}"),
        }
    }
}

impl std::error::Error for WorkerError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkerOutcome {
    AcceptedTarget {
        target_pages: u64,
        grant_id: GrantId,
    },
    DuplicateIgnored {
        grant_id: GrantId,
    },
    PermissionUpdated {
        expires_at_ms: u64,
    },
    Cleared {
        reason: WorkerClearReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkerTick {
    pub(crate) clear_requested: bool,
    pub(crate) clear_reason: Option<WorkerClearReason>,
    pub(crate) target_pages: u64,
    pub(crate) actual_pages: u64,
    pub(crate) outstanding_pages: u64,
    pub(crate) lockout: bool,
    pub(crate) permission_live: bool,
    pub(crate) completion_confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkerState {
    launch_id: String,
    device_generation: u64,
    permission_window_ms: u64,
    max_hold_ms: u64,
    permission_expires_at_ms: Option<u64>,
    last_sequence: u64,
    last_grant_id: Option<GrantId>,
    seen_grants: BTreeSet<GrantId>,
    target_pages: u64,
    active_grant_id: Option<GrantId>,
    accepted_at_ms: Option<u64>,
    completion_deadline_ms: Option<u64>,
    hold_deadline_ms: Option<u64>,
    completion_confirmed: bool,
    completed_at_ms: Option<u64>,
    actual_pages: u64,
    outstanding_pages: u64,
    inflate_completed_pages: u64,
    inflate_target_base_pages: u64,
    deflate_completed_pages: u64,
    lockout: bool,
    pending_clear: Option<WorkerClearReason>,
    clear_count: u64,
    error_count: u64,
    last_error: Option<WorkerError>,
}

impl WorkerState {
    pub(crate) fn new_automatic(launch_id: impl Into<String>, device_generation: u64) -> Self {
        Self::with_limits(
            launch_id,
            device_generation,
            WORKER_PERMISSION_WINDOW_MS,
            GROUP_MAX_HOLD_MS,
        )
    }

    pub(crate) fn with_limits(
        launch_id: impl Into<String>,
        device_generation: u64,
        permission_window_ms: u64,
        max_hold_ms: u64,
    ) -> Self {
        Self {
            launch_id: launch_id.into(),
            device_generation,
            permission_window_ms,
            max_hold_ms,
            permission_expires_at_ms: None,
            last_sequence: 0,
            last_grant_id: None,
            seen_grants: BTreeSet::new(),
            target_pages: 0,
            active_grant_id: None,
            accepted_at_ms: None,
            completion_deadline_ms: None,
            hold_deadline_ms: None,
            completion_confirmed: false,
            completed_at_ms: None,
            actual_pages: 0,
            outstanding_pages: 0,
            inflate_completed_pages: 0,
            inflate_target_base_pages: 0,
            deflate_completed_pages: 0,
            lockout: false,
            pending_clear: None,
            clear_count: 0,
            error_count: 0,
            last_error: None,
        }
    }

    pub(crate) fn launch_id(&self) -> &str {
        &self.launch_id
    }

    pub(crate) fn device_generation(&self) -> u64 {
        self.device_generation
    }

    pub(crate) fn target_pages(&self) -> u64 {
        self.target_pages
    }

    pub(crate) fn actual_pages(&self) -> u64 {
        self.actual_pages
    }

    pub(crate) fn outstanding_pages(&self) -> u64 {
        self.outstanding_pages
    }

    pub(crate) fn lockout(&self) -> bool {
        self.lockout
    }

    pub(crate) fn errors(&self) -> u64 {
        self.error_count
    }

    pub(crate) fn last_error(&self) -> Option<&WorkerError> {
        self.last_error.as_ref()
    }

    pub(crate) fn clear_count(&self) -> u64 {
        self.clear_count
    }

    pub(crate) fn active_grant_id(&self) -> Option<GrantId> {
        self.active_grant_id
    }

    pub(crate) fn inflate_completed_pages(&self) -> u64 {
        self.inflate_completed_pages
    }

    pub(crate) fn deflate_completed_pages(&self) -> u64 {
        self.deflate_completed_pages
    }

    pub(crate) fn permission_live(&self, now_ms: u64) -> bool {
        self.permission_expires_at_ms
            .is_some_and(|expires| now_ms < expires)
    }

    pub(crate) fn pending_clear(&self) -> Option<WorkerClearReason> {
        self.pending_clear
    }

    pub(crate) fn take_clear_request(&mut self) -> Option<WorkerClearReason> {
        self.pending_clear.take()
    }

    fn fail(&mut self, err: WorkerError) -> WorkerError {
        self.error_count = self.error_count.saturating_add(1);
        self.last_error = Some(err.clone());
        err
    }

    fn clear_target(&mut self, reason: WorkerClearReason) {
        let had_target = self.target_pages != 0;
        self.target_pages = 0;
        self.completion_confirmed = false;
        self.completion_deadline_ms = None;
        // A clear ends the permission window. Keeping an old expiry would
        // turn a normal relief clear into a delayed permission lockout.
        self.permission_expires_at_ms = None;
        if had_target {
            self.clear_count = self.clear_count.saturating_add(1);
            self.pending_clear = Some(reason);
        }
        // active_grant_id stays as the last grant so late messages for it are
        // rejected; a new grant must have a new id.
        self.last_grant_id = self.active_grant_id;
    }

    fn expire_deadlines(&mut self, now_ms: u64) -> Option<WorkerClearReason> {
        let mut reason = None;
        if let Some(expires) = self.permission_expires_at_ms
            && now_ms >= expires
        {
            self.permission_expires_at_ms = None;
            if self.target_pages != 0 {
                // Permission loss during a held target is a safety failure; it
                // clears the target and locks out new inflation for this
                // worker session. With no active target there is nothing to
                // release and the next grant supplies fresh permission.
                self.lockout = true;
                self.clear_target(WorkerClearReason::PermissionExpired);
                reason = Some(WorkerClearReason::PermissionExpired);
            }
        }
        if self.target_pages != 0
            && !self.completion_confirmed
            && self
                .completion_deadline_ms
                .is_some_and(|deadline| now_ms >= deadline)
        {
            self.clear_target(WorkerClearReason::CompletionTimeout);
            self.lockout = true;
            reason = Some(WorkerClearReason::CompletionTimeout);
        } else if self.target_pages != 0
            && self
                .hold_deadline_ms
                .is_some_and(|deadline| now_ms >= deadline)
        {
            self.clear_target(WorkerClearReason::HoldExpired);
            reason = Some(WorkerClearReason::HoldExpired);
        }
        reason
    }

    pub(crate) fn tick(&mut self, now_ms: u64) -> WorkerTick {
        let _ = self.expire_deadlines(now_ms);
        WorkerTick {
            clear_requested: self.pending_clear.is_some(),
            clear_reason: self.pending_clear,
            target_pages: self.target_pages,
            actual_pages: self.actual_pages,
            outstanding_pages: self.outstanding_pages,
            lockout: self.lockout,
            permission_live: self.permission_live(now_ms),
            completion_confirmed: self.completion_confirmed,
        }
    }

    fn check_completion(&mut self, now_ms: u64) {
        if self.target_pages != 0
            && !self.completion_confirmed
            && self.actual_pages == self.target_pages
            && self
                .inflate_completed_pages
                .saturating_sub(self.inflate_target_base_pages)
                >= self.target_pages
        {
            self.completion_confirmed = true;
            self.completed_at_ms = Some(now_ms);
        }
    }

    fn validate_identity(
        &self,
        launch_id: &str,
        device_generation: u64,
    ) -> Result<(), WorkerError> {
        if launch_id != self.launch_id {
            return Err(WorkerError::WrongLaunch);
        }
        if device_generation != self.device_generation {
            return Err(WorkerError::WrongGeneration);
        }
        Ok(())
    }

    fn validate_permission_window(
        &self,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<(), WorkerError> {
        if expires_at_ms <= now_ms
            || expires_at_ms > now_ms.saturating_add(self.permission_window_ms)
        {
            return Err(WorkerError::InvalidPermissionWindow);
        }
        Ok(())
    }

    pub(crate) fn apply_message(
        &mut self,
        message: &ControlMessage,
        now_ms: u64,
    ) -> Result<WorkerOutcome, WorkerError> {
        let _ = self.expire_deadlines(now_ms);
        match message {
            ControlMessage::SetTarget {
                sequence,
                launch_id,
                device_generation,
                grant_id,
                target_pages,
                accepted_at_ms,
                completion_deadline_ms,
                hold_deadline_ms,
                permission_expires_at_ms,
            } => {
                if let Err(err) = self.validate_identity(launch_id, *device_generation) {
                    return Err(self.fail(err));
                }
                if Some(*grant_id) == self.active_grant_id
                    && self.target_pages != 0
                    && *target_pages == self.target_pages
                    && self.accepted_at_ms == Some(*accepted_at_ms)
                    && self.completion_deadline_ms == Some(*completion_deadline_ms)
                    && self.hold_deadline_ms == Some(*hold_deadline_ms)
                    && !self.completion_confirmed
                {
                    // Exact duplicate set: no extra pages, no timer restart.
                    if *sequence <= self.last_sequence {
                        return Err(self.fail(WorkerError::ReplayedSequence {
                            sequence: *sequence,
                            last: self.last_sequence,
                        }));
                    }
                    self.last_sequence = *sequence;
                    return Ok(WorkerOutcome::DuplicateIgnored {
                        grant_id: *grant_id,
                    });
                }
                if *sequence <= self.last_sequence {
                    return Err(self.fail(WorkerError::ReplayedSequence {
                        sequence: *sequence,
                        last: self.last_sequence,
                    }));
                }
                if self.lockout {
                    return Err(self.fail(WorkerError::LockedOut));
                }
                if self
                    .permission_expires_at_ms
                    .is_some_and(|expires| now_ms >= expires)
                {
                    return Err(self.fail(WorkerError::PermissionExpired));
                }
                if self.seen_grants.contains(grant_id) {
                    return Err(self.fail(WorkerError::ReplayedGrant(*grant_id)));
                }
                if self.last_grant_id == Some(*grant_id) {
                    return Err(self.fail(WorkerError::ConflictingGrant));
                }
                if *target_pages > MAX_TARGET_PAGES {
                    return Err(self.fail(WorkerError::InvalidTarget(*target_pages)));
                }
                if *target_pages == 0 {
                    // Zero is a clear, not an inflate request.
                    self.last_sequence = *sequence;
                    self.clear_target(WorkerClearReason::HelperClear);
                    self.last_grant_id = Some(*grant_id);
                    self.seen_grants.insert(*grant_id);
                    return Ok(WorkerOutcome::Cleared {
                        reason: WorkerClearReason::HelperClear,
                    });
                }
                if let Err(err) = self.validate_permission_window(*permission_expires_at_ms, now_ms)
                {
                    return Err(self.fail(err));
                }
                if *accepted_at_ms > now_ms {
                    return Err(self.fail(WorkerError::InvalidDeadlines));
                }
                let max_completion = accepted_at_ms.saturating_add(COMPLETION_DEADLINE_MS);
                let max_hold = accepted_at_ms.saturating_add(self.max_hold_ms);
                if *completion_deadline_ms <= *accepted_at_ms
                    || *completion_deadline_ms > max_completion
                    || *hold_deadline_ms <= *accepted_at_ms
                    || *hold_deadline_ms > max_hold
                {
                    return Err(self.fail(WorkerError::InvalidDeadlines));
                }
                // One increase at a time: previous absolute target must have
                // completed, and a new absolute target may only rise; a clear
                // must reach target 0/actual 0/outstanding 0 first.
                if self.target_pages != 0 {
                    if !self.completion_confirmed {
                        return Err(self.fail(WorkerError::TargetBusy));
                    }
                    if *target_pages <= self.target_pages {
                        return Err(self.fail(WorkerError::ConflictingGrant));
                    }
                } else if self.actual_pages != 0 || self.outstanding_pages != 0 {
                    return Err(self.fail(WorkerError::TargetBusy));
                }
                self.last_sequence = *sequence;
                self.seen_grants.insert(*grant_id);
                self.last_grant_id = Some(*grant_id);
                self.active_grant_id = Some(*grant_id);
                if self.target_pages == 0 {
                    self.inflate_target_base_pages = self.inflate_completed_pages;
                }
                self.target_pages = *target_pages;
                self.accepted_at_ms = Some(*accepted_at_ms);
                self.completion_deadline_ms = Some(*completion_deadline_ms);
                self.hold_deadline_ms = Some(*hold_deadline_ms);
                self.permission_expires_at_ms = Some(*permission_expires_at_ms);
                self.completion_confirmed = false;
                self.completed_at_ms = None;
                self.pending_clear = None;
                Ok(WorkerOutcome::AcceptedTarget {
                    target_pages: *target_pages,
                    grant_id: *grant_id,
                })
            }
            ControlMessage::UpdatePermission {
                sequence,
                launch_id,
                device_generation,
                permission_expires_at_ms,
            } => {
                if let Err(err) = self.validate_identity(launch_id, *device_generation) {
                    return Err(self.fail(err));
                }
                if *sequence <= self.last_sequence {
                    return Err(self.fail(WorkerError::ReplayedSequence {
                        sequence: *sequence,
                        last: self.last_sequence,
                    }));
                }
                if self.lockout {
                    return Err(self.fail(WorkerError::LockedOut));
                }
                if self
                    .permission_expires_at_ms
                    .is_some_and(|expires| now_ms >= expires)
                {
                    return Err(self.fail(WorkerError::PermissionExpired));
                }
                if let Err(err) = self.validate_permission_window(*permission_expires_at_ms, now_ms)
                {
                    return Err(self.fail(err));
                }
                self.last_sequence = *sequence;
                self.permission_expires_at_ms = Some(*permission_expires_at_ms);
                Ok(WorkerOutcome::PermissionUpdated {
                    expires_at_ms: *permission_expires_at_ms,
                })
            }
            ControlMessage::Clear {
                sequence,
                launch_id,
                device_generation,
                grant_id,
                reason,
            } => {
                if let Err(err) = self.validate_identity(launch_id, *device_generation) {
                    return Err(self.fail(err));
                }
                if *sequence <= self.last_sequence {
                    return Err(self.fail(WorkerError::ReplayedSequence {
                        sequence: *sequence,
                        last: self.last_sequence,
                    }));
                }
                if let Some(expected) = grant_id
                    && self.active_grant_id.is_some()
                    && self.active_grant_id != Some(*expected)
                {
                    return Err(self.fail(WorkerError::WrongGrant));
                }
                self.last_sequence = *sequence;
                self.clear_target(*reason);
                Ok(WorkerOutcome::Cleared { reason: *reason })
            }
        }
    }

    pub(crate) fn note_inflate_complete(
        &mut self,
        pages: u64,
        now_ms: u64,
    ) -> Result<(), WorkerError> {
        if self.lockout {
            return Err(self.fail(WorkerError::LockedOut));
        }
        let next = self.inflate_completed_pages.saturating_add(pages);
        if self.target_pages != 0
            && next.saturating_sub(self.inflate_target_base_pages) > self.target_pages
        {
            return Err(self.fail(WorkerError::InvalidCompletion(next)));
        }
        self.inflate_completed_pages = next;
        self.check_completion(now_ms);
        Ok(())
    }

    pub(crate) fn note_deflate_complete(&mut self, pages: u64) -> Result<(), WorkerError> {
        self.deflate_completed_pages = self.deflate_completed_pages.saturating_add(pages);
        Ok(())
    }

    pub(crate) fn note_actual(&mut self, pages: u64, now_ms: u64) -> Result<(), WorkerError> {
        if pages > MAX_TARGET_PAGES {
            return Err(self.fail(WorkerError::StaleActual(pages)));
        }
        if self.target_pages == 0 {
            self.actual_pages = pages;
            return Ok(());
        }
        if pages < self.actual_pages {
            // The guest deflated pages while a nonzero target remained: an
            // emergency or external guest deflation. Record the new actual,
            // request an immediate clear and lock out further inflation.
            self.actual_pages = pages;
            self.lockout = true;
            self.clear_target(WorkerClearReason::GuestDistress);
            return Ok(());
        }
        if pages > self.target_pages {
            return Err(self.fail(WorkerError::StaleActual(pages)));
        }
        self.actual_pages = pages;
        self.check_completion(now_ms);
        Ok(())
    }

    pub(crate) fn note_outstanding(&mut self, pages: u64) -> Result<(), WorkerError> {
        // A migration replacement can briefly leave one extra page outstanding
        // before the old page leaves; that is not an increase in the target.
        if self.target_pages != 0 && pages > self.target_pages.saturating_add(1) {
            return Err(self.fail(WorkerError::InvalidCompletion(pages)));
        }
        self.outstanding_pages = pages;
        Ok(())
    }

    /// Device reset invalidates the session, its outstanding requests and its
    /// accounting. The new generation must never replay an old target.
    pub(crate) fn note_device_reset(&mut self, generation: u64) {
        self.device_generation = generation;
        self.target_pages = 0;
        self.actual_pages = 0;
        self.outstanding_pages = 0;
        self.completion_confirmed = false;
        self.accepted_at_ms = None;
        self.completion_deadline_ms = None;
        self.hold_deadline_ms = None;
        self.permission_expires_at_ms = None;
        self.pending_clear = None;
        self.lockout = true;
        let err = self.fail(WorkerError::DeviceError(
            "device reset invalidated the balloon session".to_owned(),
        ));
        self.last_error = Some(err);
    }

    /// Broken control link from the helper: clear any held target immediately
    /// and lock out further inflation for this worker session.
    pub(crate) fn note_control_lost(&mut self) {
        self.lockout = true;
        self.permission_expires_at_ms = None;
        if self.target_pages != 0 {
            self.clear_target(WorkerClearReason::ProtocolError);
        } else {
            self.pending_clear = None;
        }
    }

    pub(crate) fn record_device_error(
        &mut self,
        message: impl Into<String>,
        _now_ms: u64,
    ) -> WorkerTick {
        let message = message.into();
        let err = self.fail(WorkerError::DeviceError(message));
        let _ = err;
        self.lockout = true;
        if self.target_pages != 0 {
            self.clear_target(WorkerClearReason::DeviceError);
        } else {
            self.pending_clear = Some(WorkerClearReason::DeviceError);
        }
        WorkerTick {
            clear_requested: true,
            clear_reason: self.pending_clear,
            target_pages: self.target_pages,
            actual_pages: self.actual_pages,
            outstanding_pages: self.outstanding_pages,
            lockout: self.lockout,
            permission_live: self.permission_expires_at_ms.is_some(),
            completion_confirmed: self.completion_confirmed,
        }
    }
}

// ---------------------------------------------------------------------------
// Bounded framed codec and nonblocking I/O helpers
// ---------------------------------------------------------------------------

pub(crate) fn encode_message(message: &ControlMessage) -> Result<Vec<u8>, ProtocolError> {
    let payload = serde_json::to_vec(message)
        .map_err(|err| ProtocolError::InvalidPayload(err.to_string()))?;
    if payload.len() > MAX_FRAME_PAYLOAD {
        return Err(ProtocolError::FrameTooLarge);
    }
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&FRAME_MAGIC);
    out.extend_from_slice(&FRAME_VERSION.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub(crate) fn decode_payload(payload: &[u8]) -> Result<ControlMessage, ProtocolError> {
    if payload.len() > MAX_FRAME_PAYLOAD {
        return Err(ProtocolError::FrameTooLarge);
    }
    serde_json::from_slice(payload).map_err(|err| ProtocolError::InvalidPayload(err.to_string()))
}

#[derive(Debug, Default)]
pub(crate) struct FrameDecoder {
    buffer: Vec<u8>,
}

impl FrameDecoder {
    pub(crate) fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    pub(crate) fn buffered_bytes(&self) -> usize {
        self.buffer.len()
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Result<Vec<ControlMessage>, ProtocolError> {
        if bytes.len() > MAX_DECODER_BUFFER_BYTES
            || self.buffer.len() + bytes.len() > MAX_DECODER_BUFFER_BYTES + MAX_FRAME_BYTES
        {
            return Err(ProtocolError::BufferOverflow);
        }
        self.buffer.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            if self.buffer.len() < FRAME_HEADER_LEN {
                break;
            }
            if self.buffer[..4] != FRAME_MAGIC {
                return Err(ProtocolError::MagicMismatch);
            }
            let version = u16::from_le_bytes([self.buffer[4], self.buffer[5]]);
            if version != FRAME_VERSION {
                return Err(ProtocolError::VersionMismatch(version));
            }
            let payload_len = u32::from_le_bytes([
                self.buffer[6],
                self.buffer[7],
                self.buffer[8],
                self.buffer[9],
            ]) as usize;
            if payload_len > MAX_FRAME_PAYLOAD {
                return Err(ProtocolError::FrameTooLarge);
            }
            let frame_len = FRAME_HEADER_LEN + payload_len;
            if self.buffer.len() < frame_len {
                if self.buffer.len() > MAX_FRAME_BYTES {
                    return Err(ProtocolError::BufferOverflow);
                }
                break;
            }
            let payload = self.buffer[FRAME_HEADER_LEN..frame_len].to_vec();
            self.buffer.drain(..frame_len);
            out.push(decode_payload(&payload)?);
            if out.len() >= 64 {
                break;
            }
        }
        if self.buffer.len() > MAX_FRAME_BYTES {
            return Err(ProtocolError::BufferOverflow);
        }
        Ok(out)
    }

    pub(crate) fn finish_eof(&self) -> Result<(), ProtocolError> {
        if self.buffer.is_empty() {
            Ok(())
        } else {
            Err(ProtocolError::Truncated)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FlushOutcome {
    Complete,
    Pending,
    Closed,
}

#[derive(Debug)]
pub(crate) struct NonblockingFrameWriter {
    fd: RawFd,
    pending: Vec<u8>,
    offset: usize,
}

impl NonblockingFrameWriter {
    pub(crate) fn new(fd: RawFd) -> Self {
        Self {
            fd,
            pending: Vec::new(),
            offset: 0,
        }
    }

    pub(crate) fn queued_bytes(&self) -> usize {
        self.pending.len() - self.offset
    }

    pub(crate) fn queue_message(&mut self, message: &ControlMessage) -> Result<(), ProtocolError> {
        let frame = encode_message(message)?;
        if self.queued_bytes() + frame.len() > MAX_QUEUED_WRITE_BYTES {
            return Err(ProtocolError::QueueFull);
        }
        if self.offset > 0 && self.offset == self.pending.len() {
            self.pending.clear();
            self.offset = 0;
        }
        self.pending.extend_from_slice(&frame);
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> Result<FlushOutcome, ProtocolError> {
        while self.offset < self.pending.len() {
            let remaining = &self.pending[self.offset..];
            // SAFETY: fd is a valid descriptor supplied by the caller; the
            // slice is readable for `remaining.len()` bytes.
            let rc = unsafe {
                libc::write(
                    self.fd,
                    remaining.as_ptr() as *const libc::c_void,
                    remaining.len(),
                )
            };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                return match err.raw_os_error() {
                    Some(libc::EAGAIN) => Ok(FlushOutcome::Pending),
                    Some(libc::EINTR) => continue,
                    Some(libc::EPIPE) | Some(libc::ECONNRESET) => Ok(FlushOutcome::Closed),
                    _ => Err(ProtocolError::Io(err.to_string())),
                };
            }
            if rc == 0 {
                return Ok(FlushOutcome::Closed);
            }
            self.offset += rc as usize;
        }
        self.pending.clear();
        self.offset = 0;
        Ok(FlushOutcome::Complete)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReadOutcome {
    Message(ControlMessage),
    WouldBlock,
    Closed,
}

#[derive(Debug)]
pub(crate) struct NonblockingFrameReader {
    fd: RawFd,
    decoder: FrameDecoder,
    ready: VecDeque<ControlMessage>,
    closed: bool,
}

impl NonblockingFrameReader {
    pub(crate) fn new(fd: RawFd) -> Self {
        Self {
            fd,
            decoder: FrameDecoder::new(),
            ready: VecDeque::new(),
            closed: false,
        }
    }

    pub(crate) fn poll(&mut self) -> Result<ReadOutcome, ProtocolError> {
        if let Some(message) = self.ready.pop_front() {
            return Ok(ReadOutcome::Message(message));
        }
        if self.closed {
            return Ok(ReadOutcome::Closed);
        }
        let mut buf = [0u8; 512];
        loop {
            // SAFETY: fd is valid and buf is writable for its length.
            let rc =
                unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                return match err.raw_os_error() {
                    Some(libc::EAGAIN) => Ok(ReadOutcome::WouldBlock),
                    Some(libc::EINTR) => continue,
                    Some(libc::ECONNRESET) => {
                        self.closed = true;
                        Ok(ReadOutcome::Closed)
                    }
                    _ => Err(ProtocolError::Io(err.to_string())),
                };
            }
            if rc == 0 {
                self.closed = true;
                self.decoder.finish_eof()?;
                return Ok(ReadOutcome::Closed);
            }
            let messages = self.decoder.feed(&buf[..rc as usize])?;
            if messages.is_empty() {
                continue;
            }
            self.ready.extend(messages);
            if let Some(message) = self.ready.pop_front() {
                return Ok(ReadOutcome::Message(message));
            }
        }
    }
}

#[allow(dead_code)]
fn _unused_constants() -> (u64, u64) {
    (DIAGNOSTIC_LIVENESS_WINDOW_MS, PAGE_SIZE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::session::balloon::DIAGNOSTIC_TARGET_PAGES;

    const LAUNCH: &str = "launch-a";
    const GEN: u64 = 7;

    fn grant(sequence: u64) -> GrantId {
        GrantId {
            record_nonce: 99,
            sequence,
        }
    }

    fn set_target(
        sequence: u64,
        grant_seq: u64,
        pages: u64,
        accepted_at_ms: u64,
        hold_ms: u64,
        permission_expires_at_ms: u64,
    ) -> ControlMessage {
        ControlMessage::SetTarget {
            sequence,
            launch_id: LAUNCH.to_owned(),
            device_generation: GEN,
            grant_id: grant(grant_seq),
            target_pages: pages,
            accepted_at_ms,
            completion_deadline_ms: accepted_at_ms + COMPLETION_DEADLINE_MS,
            hold_deadline_ms: accepted_at_ms + hold_ms,
            permission_expires_at_ms,
        }
    }

    #[test]
    fn frame_codec_round_trips_and_rejects_malformed_frames() {
        let message = set_target(1, 1, 16384, 1000, 180_000, 3000);
        let frame = encode_message(&message).unwrap();
        assert!(frame.len() <= MAX_FRAME_BYTES);
        assert_eq!(&frame[..4], &FRAME_MAGIC);
        let decoder = FrameDecoder::new();
        let mut decoder = decoder;
        let messages = decoder.feed(&frame).unwrap();
        assert_eq!(messages, vec![message.clone()]);

        // Split delivery across reads works.
        let mut split = FrameDecoder::new();
        let first = split.feed(&frame[..3]).unwrap();
        assert!(first.is_empty());
        let second = split.feed(&frame[3..]).unwrap();
        assert_eq!(second, vec![message]);

        // Wrong magic, wrong version, oversized length and truncated EOF.
        let mut bad = frame.clone();
        bad[0] = b'X';
        assert_eq!(
            FrameDecoder::new().feed(&bad).unwrap_err(),
            ProtocolError::MagicMismatch
        );
        let mut bad_version = frame.clone();
        bad_version[4..6].copy_from_slice(&99u16.to_le_bytes());
        assert_eq!(
            FrameDecoder::new().feed(&bad_version).unwrap_err(),
            ProtocolError::VersionMismatch(99)
        );
        let mut huge_len = frame.clone();
        huge_len[6..10].copy_from_slice(&((MAX_FRAME_PAYLOAD + 1) as u32).to_le_bytes());
        assert_eq!(
            FrameDecoder::new().feed(&huge_len).unwrap_err(),
            ProtocolError::FrameTooLarge
        );
        let mut partial = FrameDecoder::new();
        partial.feed(&frame[..5]).unwrap();
        assert_eq!(partial.finish_eof(), Err(ProtocolError::Truncated));
    }

    #[test]
    fn nonblocking_writer_and_reader_round_trip_with_bounds() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;

        let (a, b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        b.set_nonblocking(true).unwrap();
        let message = set_target(1, 1, 1024, 1000, 180_000, 3000);
        let mut writer = NonblockingFrameWriter::new(a.as_raw_fd());
        writer.queue_message(&message).unwrap();
        // The tiny queue can be filled and refuses overflow.
        let mut huge = NonblockingFrameWriter::new(a.as_raw_fd());
        for _ in 0..(MAX_QUEUED_WRITE_BYTES / 64 + 100) {
            match huge.queue_message(&message) {
                Ok(()) => {}
                Err(ProtocolError::QueueFull) => break,
                Err(err) => panic!("unexpected {err:?}"),
            }
        }
        assert!(huge.queue_message(&message) == Err(ProtocolError::QueueFull));
        assert_eq!(writer.flush().unwrap(), FlushOutcome::Complete);
        let mut reader = NonblockingFrameReader::new(b.as_raw_fd());
        // Write arrived; read it.
        let mut got = None;
        for _ in 0..4 {
            match reader.poll().unwrap() {
                ReadOutcome::Message(m) => {
                    got = Some(m);
                    break;
                }
                ReadOutcome::WouldBlock => {
                    std::thread::yield_now();
                }
                ReadOutcome::Closed => panic!("unexpected close"),
            }
        }
        assert_eq!(got, Some(message));
    }

    #[test]
    fn worker_accepts_absolute_target_rejects_late_replay_and_tracks_deadlines() {
        let mut worker = WorkerState::new_automatic(LAUNCH, GEN);
        // Wrong launch/generation rejected and counted.
        let mut wrong = set_target(1, 1, 16384, 1000, 180_000, 3000);
        if let ControlMessage::SetTarget { launch_id, .. } = &mut wrong {
            *launch_id = "other".to_owned();
        }
        assert_eq!(
            worker.apply_message(&wrong, 1000),
            Err(WorkerError::WrongLaunch)
        );
        if let ControlMessage::SetTarget {
            device_generation, ..
        } = &mut wrong
        {
            *device_generation = GEN + 1;
        }
        assert_eq!(
            worker.apply_message(&wrong, 1000),
            Err(WorkerError::WrongLaunch)
        );
        let mut wrong_gen = set_target(1, 1, 16384, 1000, 180_000, 3000);
        if let ControlMessage::SetTarget {
            device_generation, ..
        } = &mut wrong_gen
        {
            *device_generation = GEN + 1;
        }
        assert!(matches!(
            worker.apply_message(&wrong_gen, 1000),
            Err(WorkerError::WrongGeneration)
        ));
        assert!(worker.errors() >= 2);

        // Invalid target sizes and deadlines are rejected without rounding.
        for bad in [MAX_TARGET_PAGES + 1, u64::MAX] {
            let msg = set_target(1, 1, bad, 1000, 180_000, 3000);
            assert_eq!(
                worker.apply_message(&msg, 1000),
                Err(WorkerError::InvalidTarget(bad))
            );
        }
        // Deadlines cannot exceed fixed limits.
        let mut bad_deadline = set_target(1, 1, 16384, 1000, 180_000, 3000);
        if let ControlMessage::SetTarget {
            completion_deadline_ms,
            ..
        } = &mut bad_deadline
        {
            *completion_deadline_ms = 1000 + COMPLETION_DEADLINE_MS + 1;
        }
        assert_eq!(
            worker.apply_message(&bad_deadline, 1000),
            Err(WorkerError::InvalidDeadlines)
        );
        // Permission expiry must be in the future and within 2s.
        let bad_perm = set_target(1, 1, 16384, 1000, 180_000, 3001);
        assert_eq!(
            worker.apply_message(&bad_perm, 1000),
            Err(WorkerError::InvalidPermissionWindow)
        );

        let message = set_target(1, 1, 16384, 1000, 180_000, 3000);
        assert_eq!(
            worker.apply_message(&message, 1000).unwrap(),
            WorkerOutcome::AcceptedTarget {
                target_pages: 16384,
                grant_id: grant(1)
            }
        );
        assert_eq!(worker.target_pages(), 16384);
        assert!(worker.permission_live(2999));
        assert!(!worker.permission_live(3000));

        // Exact repeat of the same set does not add pages or restart timers;
        // sequence must advance, and deadlines stay identical.
        let mut repeat = message.clone();
        if let ControlMessage::SetTarget { sequence, .. } = &mut repeat {
            *sequence = 2;
        }
        assert!(matches!(
            worker.apply_message(&repeat, 1500).unwrap(),
            WorkerOutcome::DuplicateIgnored { .. }
        ));
        assert!(worker.tick(1500).clear_reason.is_none());
        // Replayed sequence rejected.
        assert!(matches!(
            worker.apply_message(&message, 1500),
            Err(WorkerError::ReplayedSequence { .. })
        ));

        // Complete target requires both device completion and guest actual.
        assert_eq!(worker.note_inflate_complete(8192, 1600), Ok(()));
        assert_eq!(worker.note_actual(8192, 1600), Ok(()));
        assert!(!worker.tick(1600).completion_confirmed);
        assert_eq!(worker.note_inflate_complete(8192, 1700), Ok(()));
        assert_eq!(worker.note_actual(16384, 1700), Ok(()));
        assert!(worker.tick(1700).completion_confirmed);

        // A second absolute target can only raise after completion; a lower
        // absolute target is conflicting, and a replay of grant 1 rejected.
        let lower = set_target(3, 2, 8192, 1800, 180_000, 3800);
        assert_eq!(
            worker.apply_message(&lower, 1800),
            Err(WorkerError::ConflictingGrant)
        );
        let mut replay_grant = set_target(3, 1, 16384, 1800, 180_000, 3800);
        if let ControlMessage::SetTarget { sequence, .. } = &mut replay_grant {
            *sequence = 3;
        }
        assert_eq!(
            worker.apply_message(&replay_grant, 1800),
            Err(WorkerError::ReplayedGrant(grant(1)))
        );
        let next = set_target(3, 2, 24576, 1800, 180_000, 3800);
        assert!(matches!(
            worker.apply_message(&next, 1800).unwrap(),
            WorkerOutcome::AcceptedTarget { .. }
        ));
        let _ = lower;
    }

    #[test]
    fn permission_expiry_clears_within_two_seconds_and_blocks_late_increase() {
        let mut worker = WorkerState::new_automatic(LAUNCH, GEN);
        let message = set_target(1, 1, 16384, 1000, 180_000, 3000);
        worker.apply_message(&message, 1000).unwrap();
        let tick = worker.tick(2999);
        assert!(!tick.clear_requested);
        assert!(tick.permission_live);
        let tick = worker.tick(3000);
        assert!(tick.clear_requested);
        assert_eq!(
            tick.clear_reason,
            Some(WorkerClearReason::PermissionExpired)
        );
        assert_eq!(tick.target_pages, 0);
        assert!(tick.lockout);
        assert!(!tick.permission_live);
        // A late SetTarget after permission loss is rejected even if a new
        // sequence and later expiry arrive.
        let late = set_target(2, 2, 16384, 3000, 180_000, 5000);
        assert_eq!(
            worker.apply_message(&late, 3000),
            Err(WorkerError::LockedOut)
        );

        // Continuous updates every second keep permission live but cannot
        // extend the completion deadline.
        let mut kept = WorkerState::new_automatic(LAUNCH, GEN);
        kept.apply_message(&set_target(1, 1, 16384, 1000, 180_000, 3000), 1000)
            .unwrap();
        for step in 1..=14u64 {
            let now = 1000 + step * 1000;
            let update = ControlMessage::UpdatePermission {
                sequence: step + 1,
                launch_id: LAUNCH.to_owned(),
                device_generation: GEN,
                permission_expires_at_ms: now + 2000,
            };
            kept.apply_message(&update, now).unwrap();
            assert!(!kept.tick(now).clear_requested || step == 14);
        }
        // At 15s from acceptance, completion timeout clears despite updates.
        let tick = kept.tick(16_000);
        assert!(tick.clear_requested);
        assert_eq!(
            tick.clear_reason,
            Some(WorkerClearReason::CompletionTimeout)
        );
        assert!(tick.lockout);
    }

    #[test]
    fn clear_priority_hold_expiry_and_late_grant_rejection() {
        let mut worker = WorkerState::new_automatic(LAUNCH, GEN);
        let accepted = set_target(1, 1, 16384, 1000, 180_000, 3000);
        worker.apply_message(&accepted, 1000).unwrap();
        worker.note_inflate_complete(8192, 1100).unwrap();
        worker.note_actual(8192, 1100).unwrap();

        // Clear takes priority over an in-flight completion and zeroes target.
        let clear = ControlMessage::Clear {
            sequence: 2,
            launch_id: LAUNCH.to_owned(),
            device_generation: GEN,
            grant_id: Some(grant(1)),
            reason: WorkerClearReason::HelperClear,
        };
        assert_eq!(
            worker.apply_message(&clear, 1200).unwrap(),
            WorkerOutcome::Cleared {
                reason: WorkerClearReason::HelperClear
            }
        );
        assert_eq!(worker.target_pages(), 0);
        // A late set for the cleared grant cannot revive it.
        let late = set_target(3, 1, 16384, 1300, 180_000, 3300);
        assert_eq!(
            worker.apply_message(&late, 1300),
            Err(WorkerError::ReplayedGrant(grant(1)))
        );
        // Clear with wrong grant id rejected.
        let wrong = ControlMessage::Clear {
            sequence: 3,
            launch_id: LAUNCH.to_owned(),
            device_generation: GEN,
            grant_id: Some(grant(2)),
            reason: WorkerClearReason::HelperClear,
        };
        // active_grant_id is grant 1; grant 2 is wrong.
        assert_eq!(
            worker.apply_message(&wrong, 1300),
            Err(WorkerError::WrongGrant)
        );
        // Deflation reaches actual 0/outstanding 0; a fresh grant is allowed.
        worker.note_actual(0, 1400).unwrap();
        worker.note_outstanding(0).unwrap();
        let fresh = set_target(4, 2, 8192, 1500, 180_000, 3500);
        assert!(matches!(
            worker.apply_message(&fresh, 1500).unwrap(),
            WorkerOutcome::AcceptedTarget { .. }
        ));

        // Non-renewable max hold clears without locking out, and a replay
        // cannot extend it. Complete the target before 15 s and keep liveness
        // updates fresh until the 20 s hold deadline.
        let mut hold = WorkerState::new_automatic(LAUNCH, GEN);
        let accepted = set_target(1, 1, 16384, 1000, 20_000, 3000);
        hold.apply_message(&accepted, 1000).unwrap();
        hold.note_inflate_complete(16384, 1100).unwrap();
        hold.note_actual(16384, 1100).unwrap();
        for step in 1..=20u64 {
            let now = 1000 + step * 1000;
            hold.apply_message(
                &ControlMessage::UpdatePermission {
                    sequence: step + 1,
                    launch_id: LAUNCH.to_owned(),
                    device_generation: GEN,
                    permission_expires_at_ms: now + 2000,
                },
                now,
            )
            .unwrap();
        }
        let tick = hold.tick(21_000);
        assert!(tick.clear_requested);
        assert_eq!(tick.clear_reason, Some(WorkerClearReason::HoldExpired));
        assert_eq!(tick.target_pages, 0);
        assert!(!tick.lockout);
        assert_eq!(hold.errors(), 0);
    }

    #[test]
    fn diagnostic_window_is_three_seconds_and_max_hold_bound_is_configurable() {
        let mut worker = WorkerState::with_limits(LAUNCH, GEN, 3000, 30_000);
        let message = set_target(1, 1, DIAGNOSTIC_TARGET_PAGES, 1000, 30_000, 4000);
        worker.apply_message(&message, 1000).unwrap();
        assert!(!worker.tick(3999).clear_requested);
        let tick = worker.tick(4000);
        assert_eq!(
            tick.clear_reason,
            Some(WorkerClearReason::PermissionExpired)
        );
        assert!(tick.lockout);

        let mut hold = WorkerState::with_limits(LAUNCH, GEN, 3000, 30_000);
        hold.apply_message(
            &set_target(1, 1, DIAGNOSTIC_TARGET_PAGES, 1000, 30_000, 4000),
            1000,
        )
        .unwrap();
        hold.note_inflate_complete(DIAGNOSTIC_TARGET_PAGES, 1100)
            .unwrap();
        hold.note_actual(DIAGNOSTIC_TARGET_PAGES, 1100).unwrap();
        for step in 1..=29 {
            let now = 1000 + step * 1000;
            hold.apply_message(
                &ControlMessage::UpdatePermission {
                    sequence: step + 1,
                    launch_id: LAUNCH.to_owned(),
                    device_generation: GEN,
                    permission_expires_at_ms: now + 3000,
                },
                now,
            )
            .unwrap();
        }
        // 30s from acceptance: worker clears nonzero target.
        let tick = hold.tick(31_000);
        assert!(tick.clear_requested);
        assert_eq!(tick.clear_reason, Some(WorkerClearReason::HoldExpired));
    }

    #[test]
    fn device_error_and_out_of_range_completion_track_errors_and_clear() {
        let mut worker = WorkerState::new_automatic(LAUNCH, GEN);
        worker
            .apply_message(&set_target(1, 1, 16384, 1000, 180_000, 3000), 1000)
            .unwrap();
        assert_eq!(
            worker.note_inflate_complete(16385, 1100),
            Err(WorkerError::InvalidCompletion(16385))
        );
        assert_eq!(worker.errors(), 1);
        assert_eq!(
            worker.note_outstanding(20000),
            Err(WorkerError::InvalidCompletion(20000))
        );
        assert_eq!(worker.errors(), 2);
        let tick = worker.record_device_error("discard failed", 1200);
        assert!(tick.clear_requested);
        assert_eq!(tick.clear_reason, Some(WorkerClearReason::DeviceError));
        assert_eq!(tick.target_pages, 0);
        assert!(tick.lockout);
        assert_eq!(worker.errors(), 3);
    }
    #[test]
    fn device_reset_invalidates_session_and_never_replays_target() {
        let mut worker = WorkerState::new_automatic(LAUNCH, GEN);
        worker
            .apply_message(&set_target(1, 1, 16384, 1000, 180_000, 3000), 1000)
            .unwrap();
        worker.note_device_reset(GEN + 1);
        assert_eq!(worker.device_generation(), GEN + 1);
        assert_eq!(worker.target_pages(), 0);
        assert!(worker.lockout());
        assert!(worker.last_error().is_some());
        let mut next = set_target(2, 2, 8192, 1200, 180_000, 3200);
        if let ControlMessage::SetTarget {
            device_generation, ..
        } = &mut next
        {
            *device_generation = GEN + 1;
        }
        assert_eq!(
            worker.apply_message(&next, 1200),
            Err(WorkerError::LockedOut)
        );
    }

    #[test]
    fn actual_decrease_while_inflated_clears_and_locks_out() {
        let mut worker = WorkerState::new_automatic(LAUNCH, GEN);
        worker
            .apply_message(&set_target(1, 1, 16384, 1000, 180_000, 3000), 1000)
            .unwrap();
        worker.note_inflate_complete(16384, 1100).unwrap();
        worker.note_actual(16384, 1100).unwrap();
        assert_eq!(worker.note_actual(16383, 1200), Ok(()));
        assert_eq!(worker.target_pages(), 0);
        assert!(worker.lockout());
        assert_eq!(
            worker.take_clear_request(),
            Some(WorkerClearReason::GuestDistress)
        );
    }

    #[test]
    fn permission_expiry_without_target_does_not_lock_out() {
        let mut worker = WorkerState::new_automatic(LAUNCH, GEN);
        worker
            .apply_message(&set_target(1, 1, 16384, 1000, 180_000, 3000), 1000)
            .unwrap();
        worker
            .apply_message(
                &ControlMessage::Clear {
                    sequence: 2,
                    launch_id: LAUNCH.to_owned(),
                    device_generation: GEN,
                    grant_id: Some(grant(1)),
                    reason: WorkerClearReason::HelperClear,
                },
                1200,
            )
            .unwrap();
        assert_eq!(
            worker.take_clear_request(),
            Some(WorkerClearReason::HelperClear)
        );
        let tick = worker.tick(5000);
        assert!(!tick.lockout);
        assert!(!tick.clear_requested);
        assert!(!tick.permission_live);
    }

    #[test]
    fn migration_outstanding_plus_one_is_allowed_but_larger_is_invalid() {
        let mut worker = WorkerState::new_automatic(LAUNCH, GEN);
        worker
            .apply_message(&set_target(1, 1, 16384, 1000, 180_000, 3000), 1000)
            .unwrap();
        assert_eq!(
            worker.note_outstanding(16386),
            Err(WorkerError::InvalidCompletion(16386))
        );
        assert_eq!(worker.note_outstanding(16385), Ok(()));
    }

    #[test]
    fn second_grant_after_clear_tracks_lifetime_and_target_progress() {
        let mut worker = WorkerState::new_automatic(LAUNCH, GEN);
        worker
            .apply_message(&set_target(1, 1, 4096, 1000, 180_000, 3000), 1000)
            .unwrap();
        worker.note_inflate_complete(4096, 1100).unwrap();
        worker.note_actual(4096, 1100).unwrap();
        assert!(
            worker
                .apply_message(
                    &ControlMessage::Clear {
                        sequence: 2,
                        launch_id: LAUNCH.to_owned(),
                        device_generation: GEN,
                        grant_id: Some(grant(1)),
                        reason: WorkerClearReason::HelperClear,
                    },
                    1200,
                )
                .is_ok()
        );
        worker.take_clear_request();
        worker.note_actual(0, 1250).unwrap();
        // A late completion after clear still counts in the lifetime counter.
        worker.note_inflate_complete(256, 1300).unwrap();
        worker
            .apply_message(&set_target(3, 2, 1024, 2000, 180_000, 4000), 2000)
            .unwrap();
        worker.note_inflate_complete(1024, 2100).unwrap();
        worker.note_actual(1024, 2100).unwrap();
        assert!(worker.tick(2100).completion_confirmed);
        assert_eq!(worker.inflate_completed_pages(), 5376);
    }
}
