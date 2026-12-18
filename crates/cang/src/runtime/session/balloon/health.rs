//! Guest health validation, demand cushion, admission/clear policy and
//! recovery evidence checks (issues 05 and 06).

use serde::{Deserialize, Serialize};

use super::{
    DIAGNOSTIC_RECOVERY_MS, GUEST_PSI_FULL_DISTRESS_HUNDREDTHS, HEALTH_REPLY_EXPIRY_MS, MIB_BYTES,
    PAGE_SIZE_BYTES,
};

pub(crate) const MIN_ADMISSION_FLOOR_BYTES: u64 = 512 * MIB_BYTES;
pub(crate) const MIN_CLEAR_FLOOR_BYTES: u64 = 512 * MIB_BYTES;
pub(crate) const AUTO_TARGET_CAP_BYTES: u64 = 256 * MIB_BYTES;
pub(crate) const AUTO_TARGET_SHARE_DIVISOR: u64 = 10;
pub(crate) const RECOVERY_DEADLINE_MS: u64 = DIAGNOSTIC_RECOVERY_MS;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HealthRequest {
    pub(crate) launch_id: String,
    pub(crate) guest_boot_id: String,
    pub(crate) request_id: u64,
    /// Host monotonic clock when the request was sent; freshness is measured
    /// from this value, never from receipt or a guest timestamp.
    pub(crate) started_at_ms: u64,
}

/// Guest balloon counters reported by the health query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GuestBalloonCounters {
    pub(crate) nr_balloon_pages: u64,
    pub(crate) inflate_pages: u64,
    pub(crate) deflate_pages: u64,
    pub(crate) migrate_pages: u64,
}

/// One complete, bounded guest health report. All sizes are bytes, PSI is
/// hundredths of a percent (`1% == 100`), slots and counters are counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GuestHealth {
    pub(crate) launch_id: String,
    pub(crate) guest_boot_id: String,
    pub(crate) request_id: u64,
    pub(crate) mem_total_bytes: u64,
    pub(crate) mem_available_bytes: u64,
    pub(crate) anon_bytes: u64,
    pub(crate) file_cache_bytes: u64,
    pub(crate) psi_memory_full_avg10_hundredths: u32,
    pub(crate) zram_mem_used_total_bytes: u64,
    pub(crate) zram_mem_limit_bytes: u64,
    pub(crate) swap_used_slots: u64,
    pub(crate) swap_total_slots: u64,
    pub(crate) zram_failed_reads: u64,
    pub(crate) zram_failed_writes: u64,
    pub(crate) responder_identity: u64,
    pub(crate) responder_alive: bool,
    pub(crate) responder_actions: u64,
    pub(crate) kernel_oom_kills: u64,
    pub(crate) emergency_deflations: u64,
    pub(crate) balloon_counters_valid: bool,
    pub(crate) balloon: GuestBalloonCounters,
    /// Monotonic within the guest boot; continued progress is a recovery
    /// requirement.
    pub(crate) workload_progress: u64,
    /// Guest-reported timestamp; recorded but never used for freshness.
    pub(crate) guest_reported_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HealthError {
    WrongLaunch,
    WrongBoot,
    WrongRequestId,
    StaleRequest,
    LateReply,
    ReplayedRequest,
    OutOfOrderRequest,
    InvalidReport(String),
    ChangedMemTotal { expected: u64, actual: u64 },
    CounterRegression(String),
}

impl std::fmt::Display for HealthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WrongLaunch => write!(f, "health report belongs to another launch"),
            Self::WrongBoot => write!(f, "health report belongs to another guest boot"),
            Self::WrongRequestId => write!(f, "health report does not answer this request"),
            Self::StaleRequest => write!(f, "health reply is stale"),
            Self::LateReply => write!(f, "health reply arrived after its miss was recorded"),
            Self::ReplayedRequest => write!(f, "health request id was replayed"),
            Self::OutOfOrderRequest => write!(f, "health request id is out of order"),
            Self::InvalidReport(message) => write!(f, "invalid guest health report: {message}"),
            Self::ChangedMemTotal { expected, actual } => write!(
                f,
                "guest MemTotal changed from {expected} to {actual} bytes"
            ),
            Self::CounterRegression(field) => {
                write!(f, "guest health counter {field} went backwards")
            }
        }
    }
}

impl std::error::Error for HealthError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClearReason {
    ProjectedAvailability,
    GuestPsi,
    ZramLimit,
    SwapSlots,
    ZramIoFailure,
    ResponderAction,
    ResponderUnavailable,
    KernelOom,
    EmergencyDeflation,
    MissingProtection,
    MissedReply,
    StaleEvidence,
    InvalidHealth,
    ChangedMemTotal,
    LostEvidence,
    FailedTarget,
    PermissionExpired,
    SharedRecordUnsafe,
    IncompatibleSettings,
    MissingHostObservation,
    NormalRelief,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HealthMetrics {
    pub(crate) mem_total_bytes: u64,
    pub(crate) mem_available_bytes: u64,
    pub(crate) demand_cushion_bytes: u64,
    /// `MemAvailable - demand cushion - whole unconfirmed increase`, floored at
    /// zero. Settled pages are not subtracted again.
    pub(crate) projected_available_bytes: u64,
    pub(crate) admission_limit_bytes: u64,
    pub(crate) clear_limit_bytes: u64,
    pub(crate) automatic_cap_bytes: u64,
    pub(crate) healthy_streak: u8,
    pub(crate) healthy: bool,
    pub(crate) fresh: bool,
}

impl HealthMetrics {
    pub(crate) fn projected_after_increment(&self, increment_bytes: u64) -> u64 {
        self.projected_available_bytes
            .saturating_sub(increment_bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionRefusal {
    NotFresh,
    StreakIncomplete,
    LockedOut,
    Frozen,
    InvalidIncrement,
    BelowAdmissionLimit,
    AtOrBelowClearBoundary,
    ExceedsGuestCap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AdmissionDecision {
    Clear {
        reason: ClearReason,
        metrics: Option<HealthMetrics>,
    },
    Hold {
        refusal: AdmissionRefusal,
        metrics: Option<HealthMetrics>,
    },
    Admit {
        metrics: HealthMetrics,
        proposed_increment_bytes: u64,
        projected_after_bytes: u64,
    },
}

pub(crate) fn admission_limit_bytes(mem_total_bytes: u64) -> u64 {
    // 25% of M, floored at 512 MiB. Exact integer floor in bytes.
    let share = ((mem_total_bytes as u128) * 25 / 100).min(u64::MAX as u128) as u64;
    share.max(MIN_ADMISSION_FLOOR_BYTES)
}

pub(crate) fn clear_limit_bytes(mem_total_bytes: u64) -> u64 {
    // 20% of M, floored at 512 MiB.
    let share = ((mem_total_bytes as u128) * 20 / 100).min(u64::MAX as u128) as u64;
    share.max(MIN_CLEAR_FLOOR_BYTES)
}

/// `min(256 MiB, 10% of M)` rounded down to whole 4 KiB pages.
pub(crate) fn automatic_cap_bytes(mem_total_bytes: u64) -> u64 {
    let share = ((mem_total_bytes as u128) / AUTO_TARGET_SHARE_DIVISOR as u128)
        .min(u64::MAX as u128) as u64;
    let raw = share.min(AUTO_TARGET_CAP_BYTES);
    raw / PAGE_SIZE_BYTES * PAGE_SIZE_BYTES
}

/// One second of the latest MemAvailable decline between two valid samples.
/// A rise contributes zero. `elapsed_ms` is the elapsed host time between the
/// samples (the request start clocks), not a guest timestamp.
pub(crate) fn demand_cushion_bytes(
    previous_available_bytes: u64,
    current_available_bytes: u64,
    elapsed_ms: u64,
) -> u64 {
    if current_available_bytes >= previous_available_bytes || elapsed_ms == 0 {
        return 0;
    }
    let decline = previous_available_bytes - current_available_bytes;
    let cushion = (decline as u128 * 1000) / elapsed_ms as u128;
    cushion.min(u64::MAX as u128) as u64
}

pub(crate) fn projected_available_bytes(
    current_available_bytes: u64,
    demand_cushion_bytes: u64,
    unconfirmed_increase_bytes: u64,
) -> u64 {
    current_available_bytes
        .saturating_sub(demand_cushion_bytes)
        .saturating_sub(unconfirmed_increase_bytes)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CounterSnapshot {
    zram_failed_reads: u64,
    zram_failed_writes: u64,
    responder_identity: u64,
    responder_actions: u64,
    kernel_oom_kills: u64,
    emergency_deflations: u64,
    workload_progress: u64,
    balloon_inflate_pages: u64,
    balloon_deflate_pages: u64,
    balloon_migrate_pages: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HealthTick {
    pub(crate) fresh: bool,
    pub(crate) expired: bool,
    pub(crate) needs_clear: bool,
    pub(crate) lockout: bool,
    pub(crate) clear_reason: Option<ClearReason>,
    pub(crate) healthy_streak: u8,
}

/// Stateful per-guest health validator with host-clock freshness and streak
/// tracking. It never trusts guest time or lets a late reply renew validity.
#[derive(Debug, Clone)]
pub(crate) struct GuestHealthTracker {
    launch_id: String,
    guest_boot_id: String,
    mem_total_bytes: Option<u64>,
    last_request_id: Option<u64>,
    last_valid_request_started_ms: Option<u64>,
    last_sample_started_ms: Option<u64>,
    last_sample: Option<GuestHealth>,
    last_counters: Option<CounterSnapshot>,
    healthy_streak: u8,
    frozen: bool,
    fresh_blocked: bool,
    expired: bool,
    needs_clear: bool,
    clear_reason: Option<ClearReason>,
    lockout: bool,
    has_inflated: bool,
    last_missed_request_id: Option<u64>,
    last_metrics: Option<HealthMetrics>,
}

impl GuestHealthTracker {
    pub(crate) fn new(launch_id: impl Into<String>, guest_boot_id: impl Into<String>) -> Self {
        Self {
            launch_id: launch_id.into(),
            guest_boot_id: guest_boot_id.into(),
            mem_total_bytes: None,
            last_request_id: None,
            last_valid_request_started_ms: None,
            last_sample_started_ms: None,
            last_sample: None,
            last_counters: None,
            healthy_streak: 0,
            frozen: true,
            fresh_blocked: false,
            expired: false,
            needs_clear: false,
            clear_reason: None,
            lockout: false,
            has_inflated: false,
            last_missed_request_id: None,
            last_metrics: None,
        }
    }

    /// Freeze `M` from a measurement taken before inflation.
    pub(crate) fn with_measured_mem_total(mut self, mem_total_bytes: u64) -> Self {
        if mem_total_bytes > 0 {
            self.mem_total_bytes = Some(mem_total_bytes);
        }
        self
    }

    pub(crate) fn launch_id(&self) -> &str {
        &self.launch_id
    }

    pub(crate) fn guest_boot_id(&self) -> &str {
        &self.guest_boot_id
    }

    pub(crate) fn fixed_mem_total_bytes(&self) -> Option<u64> {
        self.mem_total_bytes
    }

    pub(crate) fn healthy_streak(&self) -> u8 {
        self.healthy_streak
    }

    pub(crate) fn is_frozen(&self) -> bool {
        self.frozen
    }

    pub(crate) fn needs_clear(&self) -> bool {
        self.needs_clear
    }

    pub(crate) fn lockout(&self) -> bool {
        self.lockout
    }

    pub(crate) fn clear_reason(&self) -> Option<ClearReason> {
        self.clear_reason
    }

    pub(crate) fn last_metrics(&self) -> Option<&HealthMetrics> {
        self.last_metrics.as_ref()
    }

    /// Record that this launch has actually requested inflating. Loss of
    /// evidence after this point locks the launch out.
    pub(crate) fn note_inflation_started(&mut self) {
        self.has_inflated = true;
    }

    /// The caller acknowledged a requested zero (or verified recovery); clear
    /// the active clear flag and restart the healthy streak. A launch lockout
    /// deliberately survives this.
    pub(crate) fn acknowledge_clear(&mut self) {
        self.needs_clear = false;
        self.expired = false;
        self.fresh_blocked = false;
        self.healthy_streak = 0;
        self.frozen = true;
        if !self.lockout {
            self.clear_reason = None;
        }
    }

    /// A missed reply immediately freezes increases and breaks the streak. At
    /// two seconds without fresh evidence it also requires a clear.
    pub(crate) fn note_missed_reply(&mut self, request_id: u64, now_ms: u64) -> HealthTick {
        self.last_missed_request_id = Some(
            self.last_missed_request_id
                .map_or(request_id, |id| id.max(request_id)),
        );
        self.frozen = true;
        self.fresh_blocked = true;
        self.healthy_streak = 0;
        self.tick(now_ms)
    }

    /// Advance host-clock checks. Freshness is measured from the last valid
    /// request's start time, not its receipt or a guest timestamp.
    pub(crate) fn tick(&mut self, now_ms: u64) -> HealthTick {
        let fresh = self.is_fresh(now_ms);
        let age = self
            .last_valid_request_started_ms
            .map(|start| now_ms.saturating_sub(start));
        let mut expired_now = false;
        if let Some(age) = age
            && age >= HEALTH_REPLY_EXPIRY_MS
            && !self.expired
        {
            expired_now = true;
            self.expired = true;
            self.frozen = true;
            self.healthy_streak = 0;
            self.needs_clear = true;
            if self.clear_reason.is_none() {
                self.clear_reason = Some(ClearReason::StaleEvidence);
            }
            if self.has_inflated {
                self.lockout = true;
            }
        }
        HealthTick {
            fresh,
            expired: expired_now,
            needs_clear: self.needs_clear,
            lockout: self.lockout,
            clear_reason: self.clear_reason,
            healthy_streak: self.healthy_streak,
        }
    }

    pub(crate) fn is_fresh(&self, now_ms: u64) -> bool {
        if self.fresh_blocked {
            return false;
        }
        match self.last_valid_request_started_ms {
            Some(start) if !self.expired => now_ms.saturating_sub(start) < HEALTH_REPLY_EXPIRY_MS,
            _ => false,
        }
    }

    /// Validate and accept one health report returned for `request`.
    /// `unconfirmed_increase_bytes` is the entire still-unconfirmed increase
    /// above settled pages (a pending increment or unconfirmed clear share).
    pub(crate) fn accept_report(
        &mut self,
        request: &HealthRequest,
        report: &GuestHealth,
        received_at_ms: u64,
        unconfirmed_increase_bytes: u64,
    ) -> Result<HealthMetrics, HealthError> {
        if request.launch_id != self.launch_id || report.launch_id != self.launch_id {
            return Err(HealthError::WrongLaunch);
        }
        if request.guest_boot_id != self.guest_boot_id || report.guest_boot_id != self.guest_boot_id
        {
            return Err(HealthError::WrongBoot);
        }
        if report.request_id != request.request_id {
            return Err(HealthError::WrongRequestId);
        }
        if received_at_ms < request.started_at_ms {
            return Err(HealthError::InvalidReport(
                "reply preceded its request on the host clock".to_owned(),
            ));
        }
        if let Some(missed) = self.last_missed_request_id
            && request.request_id <= missed
        {
            return Err(HealthError::LateReply);
        }
        if let Some(last_id) = self.last_request_id {
            if request.request_id == last_id {
                return Err(HealthError::ReplayedRequest);
            }
            if request.request_id < last_id {
                return Err(HealthError::OutOfOrderRequest);
            }
        }
        if received_at_ms.saturating_sub(request.started_at_ms) >= HEALTH_REPLY_EXPIRY_MS {
            // A late reply does not renew validity.
            self.frozen = true;
            self.healthy_streak = 0;
            self.expired = true;
            self.needs_clear = true;
            if self.clear_reason.is_none() {
                self.clear_reason = Some(ClearReason::StaleEvidence);
            }
            if self.has_inflated {
                self.lockout = true;
            }
            return Err(HealthError::StaleRequest);
        }
        if self.expired {
            // The evidence already expired; a reply after expiry cannot renew
            // the old window and must be rejected until clear/re-establishment.
            return Err(HealthError::StaleRequest);
        }
        if let Some(prev_start) = self.last_valid_request_started_ms
            && request.started_at_ms <= prev_start
        {
            return Err(HealthError::InvalidReport(
                "sample request clock did not advance".to_owned(),
            ));
        }

        // Validate the report's internal shape before mutating any counter.
        let validation = self.validate_report(report);
        if let Err(err) = validation {
            self.mark_invalid_health();
            return Err(err);
        }

        // Counter continuity and safety signals are evaluated against the
        // previous accepted sample. A contradiction is invalid health and
        // requires an immediate clear, not a delayed missed-reply expiry.
        let distress = match self.evaluate_distress_and_continuity(report) {
            Ok(distress) => distress,
            Err(err) => {
                self.mark_invalid_health();
                return Err(err);
            }
        };
        if self.mem_total_bytes.is_none() {
            self.mem_total_bytes = Some(report.mem_total_bytes);
        }

        // Accept the report as valid evidence regardless of distress: it is
        // fresh guest evidence, but distress breaks the healthy streak and
        // requires a clear/lockout.
        let previous_available = self
            .last_sample
            .as_ref()
            .map(|sample| sample.mem_available_bytes);
        let previous_clock = self.last_sample_started_ms;
        let elapsed_ms = previous_clock
            .map(|prev| request.started_at_ms.saturating_sub(prev))
            .unwrap_or(0);
        let cushion = match (previous_available, previous_clock) {
            (Some(prev_avail), Some(_)) if elapsed_ms > 0 => {
                demand_cushion_bytes(prev_avail, report.mem_available_bytes, elapsed_ms)
            }
            _ => 0,
        };
        let mem_total = self.mem_total_bytes.unwrap_or(report.mem_total_bytes);
        let projected = projected_available_bytes(
            report.mem_available_bytes,
            cushion,
            unconfirmed_increase_bytes,
        );
        let clear_limit = clear_limit_bytes(mem_total);
        let metrics = HealthMetrics {
            mem_total_bytes: mem_total,
            mem_available_bytes: report.mem_available_bytes,
            demand_cushion_bytes: cushion,
            projected_available_bytes: projected,
            admission_limit_bytes: admission_limit_bytes(mem_total),
            clear_limit_bytes: clear_limit,
            automatic_cap_bytes: automatic_cap_bytes(mem_total),
            healthy_streak: 0,
            healthy: distress.is_none(),
            fresh: true,
        };

        self.last_request_id = Some(request.request_id);
        self.last_valid_request_started_ms = Some(request.started_at_ms);
        self.fresh_blocked = false;
        self.expired = false;
        self.last_sample_started_ms = Some(request.started_at_ms);
        self.last_sample = Some(report.clone());
        self.last_counters = Some(CounterSnapshot::from_report(report));
        if let Some(reason) = distress {
            self.healthy_streak = 0;
            self.frozen = true;
            let missing_protection_before_inflation = !self.has_inflated
                && matches!(
                    reason,
                    ClearReason::MissingProtection | ClearReason::ResponderUnavailable
                );
            self.needs_clear = self.has_inflated || !missing_protection_before_inflation;
            if !missing_protection_before_inflation {
                self.lockout = true;
            }
            self.clear_reason = Some(reason);
            let mut metrics = metrics;
            metrics.healthy_streak = self.healthy_streak;
            metrics.healthy = false;
            self.last_metrics = Some(metrics.clone());
            return Ok(metrics);
        }

        // A projected availability at/below the clear boundary is a safety
        // clear with precedence at equality; it also breaks the streak.
        if projected <= clear_limit {
            self.healthy_streak = 0;
            self.frozen = true;
            self.needs_clear = true;
            self.lockout = true;
            self.clear_reason = Some(ClearReason::ProjectedAvailability);
            let mut metrics = metrics;
            metrics.healthy_streak = self.healthy_streak;
            metrics.healthy = false;
            self.last_metrics = Some(metrics.clone());
            return Ok(metrics);
        }

        self.healthy_streak = (self.healthy_streak + 1).min(3);
        self.frozen = self.healthy_streak < 3;
        if self.healthy_streak >= 3 && !self.needs_clear {
            self.clear_reason = None;
        }
        let mut metrics = metrics;
        metrics.healthy_streak = self.healthy_streak;
        metrics.healthy = !self.lockout;
        metrics.fresh = true;
        self.last_metrics = Some(metrics.clone());
        Ok(metrics)
    }

    fn validate_report(&self, report: &GuestHealth) -> Result<(), HealthError> {
        if report.mem_total_bytes == 0 {
            return Err(HealthError::InvalidReport(
                "MemTotal must be nonzero".to_owned(),
            ));
        }
        if report.mem_available_bytes > report.mem_total_bytes {
            return Err(HealthError::InvalidReport(
                "MemAvailable exceeds MemTotal".to_owned(),
            ));
        }
        if let Some(expected) = self.mem_total_bytes
            && report.mem_total_bytes != expected
        {
            return Err(HealthError::ChangedMemTotal {
                expected,
                actual: report.mem_total_bytes,
            });
        }
        if report.anon_bytes > report.mem_total_bytes {
            return Err(HealthError::InvalidReport(
                "AnonPages exceeds MemTotal".to_owned(),
            ));
        }
        if report.file_cache_bytes > report.mem_total_bytes {
            return Err(HealthError::InvalidReport(
                "file cache exceeds MemTotal".to_owned(),
            ));
        }
        if report.zram_mem_limit_bytes > 0
            && report.zram_mem_used_total_bytes > report.zram_mem_limit_bytes
        {
            return Err(HealthError::InvalidReport(
                "zram used exceeds its live limit".to_owned(),
            ));
        }
        if report.swap_total_slots > 0 && report.swap_used_slots > report.swap_total_slots {
            return Err(HealthError::InvalidReport(
                "swap used slots exceed total slots".to_owned(),
            ));
        }
        Ok(())
    }

    fn evaluate_distress_and_continuity(
        &self,
        report: &GuestHealth,
    ) -> Result<Option<ClearReason>, HealthError> {
        if !report.balloon_counters_valid {
            return Ok(Some(ClearReason::MissingProtection));
        }
        // Counter continuity: same-boot counters cannot go backwards.
        if let Some(prev) = &self.last_counters {
            if report.balloon.inflate_pages < prev.balloon_inflate_pages {
                return Err(HealthError::CounterRegression(
                    "balloon.inflate_pages".to_owned(),
                ));
            }
            if report.balloon.deflate_pages < prev.balloon_deflate_pages {
                return Err(HealthError::CounterRegression(
                    "balloon.deflate_pages".to_owned(),
                ));
            }
            if report.balloon.migrate_pages < prev.balloon_migrate_pages {
                return Err(HealthError::CounterRegression(
                    "balloon.migrate_pages".to_owned(),
                ));
            }
            if report.zram_failed_reads < prev.zram_failed_reads {
                return Err(HealthError::CounterRegression(
                    "zram_failed_reads".to_owned(),
                ));
            }
            if report.zram_failed_writes < prev.zram_failed_writes {
                return Err(HealthError::CounterRegression(
                    "zram_failed_writes".to_owned(),
                ));
            }
            if report.responder_actions < prev.responder_actions {
                return Err(HealthError::CounterRegression(
                    "responder_actions".to_owned(),
                ));
            }
            if report.kernel_oom_kills < prev.kernel_oom_kills {
                return Err(HealthError::CounterRegression(
                    "kernel_oom_kills".to_owned(),
                ));
            }
            if report.emergency_deflations < prev.emergency_deflations {
                return Err(HealthError::CounterRegression(
                    "emergency_deflations".to_owned(),
                ));
            }
            if report.workload_progress < prev.workload_progress {
                return Err(HealthError::CounterRegression(
                    "workload_progress".to_owned(),
                ));
            }
            if report.responder_identity != prev.responder_identity {
                return Err(HealthError::InvalidReport(
                    "early responder identity changed".to_owned(),
                ));
            }
            if report.zram_failed_reads > prev.zram_failed_reads
                || report.zram_failed_writes > prev.zram_failed_writes
            {
                return Ok(Some(ClearReason::ZramIoFailure));
            }
            if report.responder_actions > prev.responder_actions {
                return Ok(Some(ClearReason::ResponderAction));
            }
            if report.kernel_oom_kills > prev.kernel_oom_kills {
                return Ok(Some(ClearReason::KernelOom));
            }
            if report.emergency_deflations > prev.emergency_deflations {
                return Ok(Some(ClearReason::EmergencyDeflation));
            }
        } else if report.emergency_deflations > 0 {
            return Ok(Some(ClearReason::EmergencyDeflation));
        }

        // Protection must be present and alive every sample.
        if !report.responder_alive {
            return Ok(Some(ClearReason::ResponderUnavailable));
        }
        if report.zram_mem_limit_bytes == 0 || report.swap_total_slots == 0 {
            return Ok(Some(ClearReason::MissingProtection));
        }

        // zram compressed store occupancy: used / live limit >= 80%.
        // Use checked/widened arithmetic.
        let zram_used = report.zram_mem_used_total_bytes as u128 * 100;
        let zram_limit = report.zram_mem_limit_bytes as u128 * 80;
        if zram_used >= zram_limit {
            return Ok(Some(ClearReason::ZramLimit));
        }
        // Swap slots: used / total >= 80% with a nonzero denominator.
        let slots_used = report.swap_used_slots as u128 * 100;
        let slots_total = report.swap_total_slots as u128 * 80;
        if slots_used >= slots_total {
            return Ok(Some(ClearReason::SwapSlots));
        }
        // Guest memory PSI full avg10 >= 1% (hundredths >= 100).
        if report.psi_memory_full_avg10_hundredths >= GUEST_PSI_FULL_DISTRESS_HUNDREDTHS {
            return Ok(Some(ClearReason::GuestPsi));
        }
        Ok(None)
    }

    pub(crate) fn mark_invalid_health(&mut self) {
        self.frozen = true;
        self.healthy_streak = 0;
        self.needs_clear = true;
        self.lockout = true;
        if self.clear_reason.is_none() {
            self.clear_reason = Some(ClearReason::InvalidHealth);
        }
    }

    /// Decide whether a proposed increment may be admitted. Caller supplies
    /// the settled/confirmed target and all unconfirmed increase bytes above
    /// it. Clear takes precedence at equal limits.
    pub(crate) fn admit_increment(
        &mut self,
        proposed_increment_bytes: u64,
        current_target_bytes: u64,
        unconfirmed_increase_bytes: u64,
        now_ms: u64,
    ) -> AdmissionDecision {
        let tick = self.tick(now_ms);
        let metrics = self.last_metrics.clone();
        if self.needs_clear || tick.needs_clear {
            return AdmissionDecision::Clear {
                reason: self.clear_reason.unwrap_or(ClearReason::StaleEvidence),
                metrics,
            };
        }
        if self.lockout {
            return AdmissionDecision::Hold {
                refusal: AdmissionRefusal::LockedOut,
                metrics,
            };
        }
        let Some(mut metrics) = metrics else {
            return AdmissionDecision::Hold {
                refusal: AdmissionRefusal::NotFresh,
                metrics: None,
            };
        };
        if !tick.fresh || !metrics.fresh {
            return AdmissionDecision::Hold {
                refusal: AdmissionRefusal::NotFresh,
                metrics: Some(metrics),
            };
        }
        if proposed_increment_bytes == 0
            || !proposed_increment_bytes.is_multiple_of(PAGE_SIZE_BYTES)
        {
            return AdmissionDecision::Hold {
                refusal: AdmissionRefusal::InvalidIncrement,
                metrics: Some(metrics),
            };
        }
        metrics.projected_available_bytes = projected_available_bytes(
            metrics.mem_available_bytes,
            metrics.demand_cushion_bytes,
            unconfirmed_increase_bytes,
        );
        // Clear precedence at equal limits; reject a proposal that would
        // reach or cross the clear boundary.
        if metrics.projected_available_bytes <= metrics.clear_limit_bytes {
            return AdmissionDecision::Clear {
                reason: ClearReason::ProjectedAvailability,
                metrics: Some(metrics),
            };
        }
        if metrics.healthy_streak < 3 || self.frozen {
            return AdmissionDecision::Hold {
                refusal: AdmissionRefusal::StreakIncomplete,
                metrics: Some(metrics),
            };
        }
        let projected_after = metrics.projected_after_increment(proposed_increment_bytes);
        if projected_after <= metrics.clear_limit_bytes {
            return AdmissionDecision::Hold {
                refusal: AdmissionRefusal::AtOrBelowClearBoundary,
                metrics: Some(metrics),
            };
        }
        if projected_after < metrics.admission_limit_bytes {
            return AdmissionDecision::Hold {
                refusal: AdmissionRefusal::BelowAdmissionLimit,
                metrics: Some(metrics),
            };
        }
        let target_after = current_target_bytes.checked_add(proposed_increment_bytes);
        if target_after.is_none_or(|target| target > metrics.automatic_cap_bytes) {
            return AdmissionDecision::Hold {
                refusal: AdmissionRefusal::ExceedsGuestCap,
                metrics: Some(metrics),
            };
        }
        AdmissionDecision::Admit {
            metrics,
            proposed_increment_bytes,
            projected_after_bytes: projected_after,
        }
    }
}

impl CounterSnapshot {
    fn from_report(report: &GuestHealth) -> Self {
        Self {
            zram_failed_reads: report.zram_failed_reads,
            zram_failed_writes: report.zram_failed_writes,
            responder_identity: report.responder_identity,
            responder_actions: report.responder_actions,
            kernel_oom_kills: report.kernel_oom_kills,
            emergency_deflations: report.emergency_deflations,
            workload_progress: report.workload_progress,
            balloon_inflate_pages: report.balloon.inflate_pages,
            balloon_deflate_pages: report.balloon.deflate_pages,
            balloon_migrate_pages: report.balloon.migrate_pages,
        }
    }
}

// ---------------------------------------------------------------------------
// Recovery evidence (issue 06)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecoveryError {
    TargetNotZero(u64),
    ActualNotZero(u64),
    OutstandingNotZero(u64),
    GuestBalloonPagesNotZero(u64),
    DeviceOutstandingNotZero(u64),
    CountersNotReconciled {
        device_inflate: u64,
        guest_inflate: u64,
        device_deflate: u64,
        guest_deflate: u64,
        device_migrate: u64,
        guest_migrate: u64,
    },
    HealthNotFresh,
    NoWorkloadProgress,
    DeadlineExceeded {
        elapsed_ms: u64,
    },
    ClockInvalid,
}

impl std::fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TargetNotZero(v) => write!(f, "target is still {v} pages"),
            Self::ActualNotZero(v) => write!(f, "guest reported actual is {v} pages"),
            Self::OutstandingNotZero(v) => write!(f, "outstanding balloon pages is {v}"),
            Self::GuestBalloonPagesNotZero(v) => {
                write!(f, "guest nr_balloon_pages is still {v}")
            }
            Self::DeviceOutstandingNotZero(v) => {
                write!(f, "device outstanding pages is {v}")
            }
            Self::CountersNotReconciled { .. } => write!(f, "balloon counters not reconciled"),
            Self::HealthNotFresh => write!(f, "requires fresh guest health"),
            Self::NoWorkloadProgress => write!(f, "workload did not continue progressing"),
            Self::DeadlineExceeded { elapsed_ms } => {
                write!(f, "recovery took {elapsed_ms} ms")
            }
            Self::ClockInvalid => write!(f, "recovery clock is before clear"),
        }
    }
}

impl std::error::Error for RecoveryError {}

/// Full zero-target recovery proof. Counters are compared against device
/// accounting; a zero target or reported `actual` alone cannot pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecoveryEvidence {
    pub(crate) target_pages: u64,
    pub(crate) actual_pages: u64,
    pub(crate) outstanding_pages: u64,
    pub(crate) guest_nr_balloon_pages: u64,
    pub(crate) device_outstanding_pages: u64,
    pub(crate) device_inflate_completed_pages: u64,
    pub(crate) guest_inflate_pages: u64,
    pub(crate) device_deflate_completed_pages: u64,
    pub(crate) guest_deflate_pages: u64,
    pub(crate) device_migration_pages: u64,
    pub(crate) guest_migration_pages: u64,
    pub(crate) fresh_health: bool,
    pub(crate) workload_progress_counter: u64,
    pub(crate) previous_workload_progress_counter: u64,
    pub(crate) clear_at_ms: u64,
    pub(crate) now_ms: u64,
}

impl RecoveryEvidence {
    /// Verify zero target/actual/outstanding, reconciled counters, fresh
    /// health, continued workload progress and the 60-second deadline from
    /// clear (or load removal in the automatic comparison).
    pub(crate) fn verify(&self) -> Result<(), RecoveryError> {
        if self.target_pages != 0 {
            return Err(RecoveryError::TargetNotZero(self.target_pages));
        }
        if self.actual_pages != 0 {
            return Err(RecoveryError::ActualNotZero(self.actual_pages));
        }
        if self.outstanding_pages != 0 {
            return Err(RecoveryError::OutstandingNotZero(self.outstanding_pages));
        }
        if self.guest_nr_balloon_pages != 0 {
            return Err(RecoveryError::GuestBalloonPagesNotZero(
                self.guest_nr_balloon_pages,
            ));
        }
        if self.device_outstanding_pages != 0 {
            return Err(RecoveryError::DeviceOutstandingNotZero(
                self.device_outstanding_pages,
            ));
        }
        if self.device_inflate_completed_pages != self.guest_inflate_pages
            || self.device_deflate_completed_pages != self.guest_deflate_pages
            || self.device_migration_pages != self.guest_migration_pages
        {
            return Err(RecoveryError::CountersNotReconciled {
                device_inflate: self.device_inflate_completed_pages,
                guest_inflate: self.guest_inflate_pages,
                device_deflate: self.device_deflate_completed_pages,
                guest_deflate: self.guest_deflate_pages,
                device_migrate: self.device_migration_pages,
                guest_migrate: self.guest_migration_pages,
            });
        }
        if !self.fresh_health {
            return Err(RecoveryError::HealthNotFresh);
        }
        if self.workload_progress_counter <= self.previous_workload_progress_counter {
            return Err(RecoveryError::NoWorkloadProgress);
        }
        if self.now_ms < self.clear_at_ms {
            return Err(RecoveryError::ClockInvalid);
        }
        let elapsed = self.now_ms - self.clear_at_ms;
        if elapsed > RECOVERY_DEADLINE_MS {
            return Err(RecoveryError::DeadlineExceeded {
                elapsed_ms: elapsed,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const MIB: u64 = MIB_BYTES;
    const M6000: u64 = 6000 * MIB;

    pub(crate) fn healthy_report(
        launch: &str,
        boot: &str,
        request_id: u64,
        mem_available: u64,
    ) -> GuestHealth {
        GuestHealth {
            launch_id: launch.to_owned(),
            guest_boot_id: boot.to_owned(),
            request_id,
            mem_total_bytes: M6000,
            mem_available_bytes: mem_available,
            anon_bytes: 1000 * MIB,
            file_cache_bytes: 500 * MIB,
            psi_memory_full_avg10_hundredths: 0,
            zram_mem_used_total_bytes: 200 * MIB,
            zram_mem_limit_bytes: 1024 * MIB,
            swap_used_slots: 100,
            swap_total_slots: 1000,
            zram_failed_reads: 0,
            zram_failed_writes: 0,
            responder_identity: 7,
            responder_alive: true,
            responder_actions: 0,
            kernel_oom_kills: 0,
            emergency_deflations: 0,
            balloon_counters_valid: true,
            balloon: GuestBalloonCounters::default(),
            workload_progress: 10,
            guest_reported_ms: 1,
        }
    }

    fn request(id: u64, started_ms: u64) -> HealthRequest {
        HealthRequest {
            launch_id: "launch-a".to_owned(),
            guest_boot_id: "boot-a".to_owned(),
            request_id: id,
            started_at_ms: started_ms,
        }
    }

    fn accept_healthy(
        tracker: &mut GuestHealthTracker,
        id: u64,
        started_ms: u64,
        available: u64,
    ) -> HealthMetrics {
        let report = healthy_report("launch-a", "boot-a", id, available);
        tracker
            .accept_report(&request(id, started_ms), &report, started_ms, 0)
            .unwrap_or_else(|err| panic!("sample {id} should be accepted: {err}"))
    }

    #[test]
    fn exact_admission_and_clear_boundaries() {
        assert_eq!(admission_limit_bytes(M6000), 1500 * MIB);
        assert_eq!(clear_limit_bytes(M6000), 1200 * MIB);
        assert_eq!(automatic_cap_bytes(M6000), 256 * MIB);

        let mut tracker = GuestHealthTracker::new("launch-a", "boot-a");
        accept_healthy(&mut tracker, 1, 0, 1564 * MIB);
        accept_healthy(&mut tracker, 2, 1000, 1564 * MIB);
        let m = accept_healthy(&mut tracker, 3, 2000, 1564 * MIB);
        assert_eq!(m.demand_cushion_bytes, 0);
        assert_eq!(m.projected_available_bytes, 1564 * MIB);
        // 1,564 - 64 == 1,500 admits exactly.
        match tracker.admit_increment(64 * MIB, 0, 0, 2100) {
            AdmissionDecision::Admit {
                projected_after_bytes,
                ..
            } => assert_eq!(projected_after_bytes, 1500 * MIB),
            other => panic!("expected admit, got {other:?}"),
        }

        // Three healthy samples are required before any increase.
        let mut fresh = GuestHealthTracker::new("launch-a", "boot-a");
        accept_healthy(&mut fresh, 1, 0, 3000 * MIB);
        assert!(matches!(
            fresh.admit_increment(64 * MIB, 0, 0, 100),
            AdmissionDecision::Hold {
                refusal: AdmissionRefusal::StreakIncomplete,
                ..
            }
        ));
        accept_healthy(&mut fresh, 2, 1000, 3000 * MIB);
        accept_healthy(&mut fresh, 3, 2000, 3000 * MIB);
        assert!(matches!(
            fresh.admit_increment(64 * MIB, 0, 0, 2100),
            AdmissionDecision::Admit { .. }
        ));

        // 1,201 holds; 1,200 clears (clear precedence at equality).
        let mut hold = GuestHealthTracker::new("launch-a", "boot-a");
        accept_healthy(&mut hold, 1, 0, 1201 * MIB);
        assert_eq!(
            hold.last_metrics().unwrap().projected_available_bytes,
            1201 * MIB
        );
        assert!(matches!(
            hold.admit_increment(0, 0, 0, 100),
            AdmissionDecision::Hold {
                refusal: AdmissionRefusal::InvalidIncrement,
                ..
            }
        ));
        // Without a distress trigger, the sample at 1,201 does not clear.
        assert!(!hold.needs_clear());
        let mut clear = GuestHealthTracker::new("launch-a", "boot-a");
        accept_healthy(&mut clear, 1, 0, 1200 * MIB);
        assert!(clear.needs_clear());
        assert_eq!(
            clear.clear_reason(),
            Some(ClearReason::ProjectedAvailability)
        );
        assert!(matches!(
            clear.admit_increment(64 * MIB, 0, 0, 100),
            AdmissionDecision::Clear { .. }
        ));

        // No extension yet: 1200 itself clears during accept.
        let cutoff = clear_limit_bytes(M6000);
        assert_eq!(cutoff, 1200 * MIB);
    }

    #[test]
    fn decline_cushion_rules_and_fall_scene() {
        assert_eq!(
            demand_cushion_bytes(3000 * MIB, 2100 * MIB, 1000),
            900 * MIB
        );
        assert_eq!(
            demand_cushion_bytes(3000 * MIB, 2100 * MIB, 2000),
            450 * MIB
        );
        assert_eq!(demand_cushion_bytes(2000 * MIB, 2500 * MIB, 1000), 0);

        let mut tracker = GuestHealthTracker::new("launch-a", "boot-a");
        accept_healthy(&mut tracker, 1, 0, 3000 * MIB);
        let metrics = accept_healthy(&mut tracker, 2, 1000, 2100 * MIB);
        assert_eq!(metrics.demand_cushion_bytes, 900 * MIB);
        assert_eq!(metrics.projected_available_bytes, 1200 * MIB);
        assert!(tracker.needs_clear());
        assert_eq!(
            tracker.clear_reason(),
            Some(ClearReason::ProjectedAvailability)
        );
        assert!(tracker.lockout());

        // A rise contributes zero cushion.
        let mut rise = GuestHealthTracker::new("launch-a", "boot-a");
        accept_healthy(&mut rise, 1, 0, 2000 * MIB);
        let metrics = accept_healthy(&mut rise, 2, 1000, 2500 * MIB);
        assert_eq!(metrics.demand_cushion_bytes, 0);
        assert_eq!(metrics.projected_available_bytes, 2500 * MIB);
    }

    #[test]
    fn unconfirmed_increase_is_subtracted_and_proposed_once() {
        let mut tracker = GuestHealthTracker::new("launch-a", "boot-a");
        for id in 1..=2u64 {
            let report = healthy_report("launch-a", "boot-a", id, 1640 * MIB);
            tracker
                .accept_report(&request(id, (id - 1) * 1000), &report, (id - 1) * 1000, 0)
                .unwrap();
        }
        let report = healthy_report("launch-a", "boot-a", 3, 1640 * MIB);
        let metrics = tracker
            .accept_report(&request(3, 2000), &report, 2000, 64 * MIB)
            .unwrap();
        assert_eq!(metrics.projected_available_bytes, 1576 * MIB);
        // Proposed 64 again: 1576 - 64 = 1512 >= 1500 admits.
        assert!(matches!(
            tracker.admit_increment(64 * MIB, 0, 64 * MIB, 2100),
            AdmissionDecision::Admit { .. }
        ));
        // 1576 - 128 = 1448 below admission.
        assert!(matches!(
            tracker.admit_increment(128 * MIB, 0, 64 * MIB, 2100),
            AdmissionDecision::Hold {
                refusal: AdmissionRefusal::BelowAdmissionLimit,
                ..
            }
        ));
    }

    #[test]
    fn automatic_cap_is_ten_percent_rounded_down_to_pages() {
        // 6 GiB -> 256 MiB because 10% > 256 MiB.
        assert_eq!(automatic_cap_bytes(6 * 1024 * MIB), 256 * MIB);
        // 2,000 MiB -> 200 MiB.
        assert_eq!(automatic_cap_bytes(2000 * MIB), 200 * MIB);
        // Not page aligned: 10% = 409.5 bytes -> floor to 0 pages.
        assert_eq!(automatic_cap_bytes(4095), 0);
        // 40960 bytes = 10 pages -> 10%.
        assert_eq!(automatic_cap_bytes(40960), 4096);
        // A huge M still caps at 256 MiB.
        assert_eq!(automatic_cap_bytes(1024 * 1024 * MIB), 256 * MIB);
    }

    #[test]
    fn guest_protection_boundaries_99_1_percent_and_79_80_percent() {
        // PSI: 0.99% (99 hundredths) healthy; 1% (100) clears.
        let mut psi_ok = GuestHealthTracker::new("launch-a", "boot-a");
        let mut report = healthy_report("launch-a", "boot-a", 1, 3000 * MIB);
        report.psi_memory_full_avg10_hundredths = 99;
        let metrics = psi_ok.accept_report(&request(1, 0), &report, 0, 0).unwrap();
        assert!(metrics.healthy);
        assert!(!psi_ok.needs_clear());

        let mut psi_bad = GuestHealthTracker::new("launch-a", "boot-a");
        report.request_id = 1;
        report.psi_memory_full_avg10_hundredths = 100;
        psi_bad
            .accept_report(&request(1, 0), &report, 0, 0)
            .unwrap();
        assert!(psi_bad.needs_clear());
        assert_eq!(psi_bad.clear_reason(), Some(ClearReason::GuestPsi));
        assert!(psi_bad.lockout());

        // zram compressed store: 79% healthy, 80% clears.
        let mut zram_ok = GuestHealthTracker::new("launch-a", "boot-a");
        let mut report = healthy_report("launch-a", "boot-a", 1, 3000 * MIB);
        report.zram_mem_limit_bytes = 1000 * MIB;
        report.zram_mem_used_total_bytes = 790 * MIB;
        zram_ok
            .accept_report(&request(1, 0), &report, 0, 0)
            .unwrap();
        assert!(!zram_ok.needs_clear());

        let mut zram_bad = GuestHealthTracker::new("launch-a", "boot-a");
        report.zram_mem_used_total_bytes = 800 * MIB;
        zram_bad
            .accept_report(&request(1, 0), &report, 0, 0)
            .unwrap();
        assert_eq!(zram_bad.clear_reason(), Some(ClearReason::ZramLimit));

        // Swap slots: 79/100 healthy; 80/100 clears; zero denominator is
        // missing protection and does not divide by zero.
        let mut slots_ok = GuestHealthTracker::new("launch-a", "boot-a");
        let mut report = healthy_report("launch-a", "boot-a", 1, 3000 * MIB);
        report.swap_used_slots = 790;
        report.swap_total_slots = 1000;
        slots_ok
            .accept_report(&request(1, 0), &report, 0, 0)
            .unwrap();
        assert!(!slots_ok.needs_clear());
        let mut slots_bad = GuestHealthTracker::new("launch-a", "boot-a");
        report.swap_used_slots = 800;
        slots_bad
            .accept_report(&request(1, 0), &report, 0, 0)
            .unwrap();
        assert_eq!(slots_bad.clear_reason(), Some(ClearReason::SwapSlots));

        let mut zero_slots = GuestHealthTracker::new("launch-a", "boot-a");
        report.swap_used_slots = 0;
        report.swap_total_slots = 0;
        zero_slots
            .accept_report(&request(1, 0), &report, 0, 0)
            .unwrap();
        assert_eq!(
            zero_slots.clear_reason(),
            Some(ClearReason::MissingProtection)
        );
        zero_slots.note_inflation_started();
        assert!(
            !zero_slots.lockout(),
            "missing protection before inflation is not a launch lockout"
        );
    }

    #[test]
    fn failed_io_and_responder_and_oom_and_emergency_increments_clear() {
        let base = healthy_report("launch-a", "boot-a", 1, 3000 * MIB);
        for (label, mutate) in [
            (
                "failed read",
                (|r: &mut GuestHealth| r.zram_failed_reads = 1) as fn(&mut GuestHealth),
            ),
            ("failed write", |r: &mut GuestHealth| {
                r.zram_failed_writes = 1
            }),
            ("responder action", |r: &mut GuestHealth| {
                r.responder_actions = 1
            }),
            ("kernel oom", |r: &mut GuestHealth| r.kernel_oom_kills = 1),
            ("emergency deflation", |r: &mut GuestHealth| {
                r.emergency_deflations = 1
            }),
        ] {
            let mut tracker = GuestHealthTracker::new("launch-a", "boot-a");
            tracker.accept_report(&request(1, 0), &base, 0, 0).unwrap();
            let mut report = base.clone();
            report.request_id = 2;
            mutate(&mut report);
            tracker
                .accept_report(&request(2, 1000), &report, 1000, 0)
                .unwrap();
            assert!(tracker.needs_clear(), "{label} must clear");
            assert!(tracker.lockout(), "{label} must lock out");
        }

        // Responder death and missing protection are immediate clears.
        let mut dead = GuestHealthTracker::new("launch-a", "boot-a");
        let mut report = base.clone();
        report.responder_alive = false;
        dead.accept_report(&request(1, 0), &report, 0, 0).unwrap();
        assert_eq!(dead.clear_reason(), Some(ClearReason::ResponderUnavailable));

        let mut no_zram = GuestHealthTracker::new("launch-a", "boot-a");
        let mut report = base.clone();
        report.zram_mem_limit_bytes = 0;
        report.zram_mem_used_total_bytes = 0;
        no_zram
            .accept_report(&request(1, 0), &report, 0, 0)
            .unwrap();
        assert_eq!(no_zram.clear_reason(), Some(ClearReason::MissingProtection));
    }

    #[test]
    fn freshness_is_measured_from_request_start_and_late_or_missed_replies_rejected() {
        let mut tracker = GuestHealthTracker::new("launch-a", "boot-a");
        accept_healthy(&mut tracker, 1, 0, 3000 * MIB);
        tracker.note_inflation_started();
        // Fresh at 1,999 ms after request start.
        let report = healthy_report("launch-a", "boot-a", 2, 3000 * MIB);
        tracker
            .accept_report(&request(2, 1000), &report, 2999, 0)
            .unwrap();
        // At 2,000 ms after request start the reply is stale and cannot renew
        // validity; evidence requires a clear and locks out inflation.
        let mut late = GuestHealthTracker::new("launch-a", "boot-a");
        accept_healthy(&mut late, 1, 0, 3000 * MIB);
        late.note_inflation_started();
        let report = healthy_report("launch-a", "boot-a", 2, 3000 * MIB);
        assert_eq!(
            late.accept_report(&request(2, 1000), &report, 3000, 0),
            Err(HealthError::StaleRequest)
        );
        assert!(late.needs_clear());
        assert!(late.lockout());
        assert_eq!(late.clear_reason(), Some(ClearReason::StaleEvidence));

        // Missing one reply freezes and breaks the streak immediately; at two
        // seconds since the last valid request start evidence expires.
        let mut missed = GuestHealthTracker::new("launch-a", "boot-a");
        accept_healthy(&mut missed, 1, 0, 3000 * MIB);
        accept_healthy(&mut missed, 2, 1000, 3000 * MIB);
        accept_healthy(&mut missed, 3, 2000, 3000 * MIB);
        assert_eq!(missed.healthy_streak(), 3);
        missed.note_inflation_started();
        let tick = missed.note_missed_reply(4, 3000);
        assert!(!tick.fresh);
        assert_eq!(missed.healthy_streak(), 0);
        assert!(missed.is_frozen());
        assert!(!missed.needs_clear(), "one missed reply only freezes");
        let tick = missed.tick(4000);
        assert!(tick.expired);
        assert!(missed.needs_clear());
        assert!(missed.lockout());
        // A late reply for the missed request id is rejected.
        let report = healthy_report("launch-a", "boot-a", 4, 3000 * MIB);
        assert_eq!(
            missed.accept_report(&request(4, 3000), &report, 3100, 0),
            Err(HealthError::LateReply)
        );
    }

    #[test]
    fn rejects_stale_replayed_wrong_identity_changed_total_and_regression() {
        let mut tracker =
            GuestHealthTracker::new("launch-a", "boot-a").with_measured_mem_total(M6000);
        let report = healthy_report("launch-a", "boot-a", 1, 3000 * MIB);
        tracker
            .accept_report(&request(1, 0), &report, 0, 0)
            .unwrap();
        // Replayed and out-of-order request ids.
        assert_eq!(
            tracker.accept_report(&request(1, 0), &report, 0, 0),
            Err(HealthError::ReplayedRequest)
        );
        // Wrong identity.
        let mut wrong = report.clone();
        wrong.request_id = 2;
        wrong.launch_id = "launch-b".to_owned();
        assert_eq!(
            tracker.accept_report(&request(2, 1000), &wrong, 1000, 0),
            Err(HealthError::WrongLaunch)
        );
        let mut wrong_boot = report.clone();
        wrong_boot.request_id = 2;
        wrong_boot.guest_boot_id = "boot-b".to_owned();
        assert_eq!(
            tracker.accept_report(&request(2, 1000), &wrong_boot, 1000, 0),
            Err(HealthError::WrongBoot)
        );
        // Changed MemTotal invalidates the sample.
        let mut changed = report.clone();
        changed.request_id = 2;
        changed.mem_total_bytes = 7000 * MIB;
        assert_eq!(
            tracker.accept_report(&request(2, 1000), &changed, 1000, 0),
            Err(HealthError::ChangedMemTotal {
                expected: M6000,
                actual: 7000 * MIB
            })
        );
        assert!(tracker.needs_clear());
        // Contradictory MemAvailable > MemTotal.
        let mut invalid = report.clone();
        invalid.request_id = 3;
        invalid.mem_available_bytes = M6000 + 1;
        assert!(matches!(
            tracker.accept_report(&request(3, 2000), &invalid, 2000, 0),
            Err(HealthError::InvalidReport(_))
        ));
        // Counter regression.
        let mut regress = GuestHealthTracker::new("launch-a", "boot-a");
        let base = healthy_report("launch-a", "boot-a", 1, 3000 * MIB);
        let mut first = base.clone();
        first.kernel_oom_kills = 2;
        regress.accept_report(&request(1, 0), &first, 0, 0).unwrap();
        let mut second = base.clone();
        second.request_id = 2;
        second.kernel_oom_kills = 1;
        assert_eq!(
            regress.accept_report(&request(2, 1000), &second, 1000, 0),
            Err(HealthError::CounterRegression(
                "kernel_oom_kills".to_owned()
            ))
        );
    }

    #[test]
    fn recovery_requires_zeroes_reconciled_counters_fresh_health_and_progress() {
        let base = RecoveryEvidence {
            target_pages: 0,
            actual_pages: 0,
            outstanding_pages: 0,
            guest_nr_balloon_pages: 0,
            device_outstanding_pages: 0,
            device_inflate_completed_pages: 64,
            guest_inflate_pages: 64,
            device_deflate_completed_pages: 64,
            guest_deflate_pages: 64,
            device_migration_pages: 2,
            guest_migration_pages: 2,
            fresh_health: true,
            workload_progress_counter: 11,
            previous_workload_progress_counter: 10,
            clear_at_ms: 1000,
            now_ms: 60_000 + 1000,
        };
        assert_eq!(base.verify(), Ok(()));
        let mut late = base.clone();
        late.now_ms = base.clear_at_ms + 60_001;
        assert!(matches!(
            late.verify(),
            Err(RecoveryError::DeadlineExceeded { .. })
        ));
        let mut stale = base.clone();
        stale.fresh_health = false;
        assert_eq!(stale.verify(), Err(RecoveryError::HealthNotFresh));
        let mut no_progress = base.clone();
        no_progress.previous_workload_progress_counter = 11;
        assert_eq!(no_progress.verify(), Err(RecoveryError::NoWorkloadProgress));
        let mut unreconciled = base.clone();
        unreconciled.guest_deflate_pages = 63;
        assert!(matches!(
            unreconciled.verify(),
            Err(RecoveryError::CountersNotReconciled { .. })
        ));
        let mut target = base.clone();
        target.target_pages = 1;
        assert_eq!(target.verify(), Err(RecoveryError::TargetNotZero(1)));
        let mut actual = base.clone();
        actual.actual_pages = 16;
        assert_eq!(actual.verify(), Err(RecoveryError::ActualNotZero(16)));
        let mut outstanding = base.clone();
        outstanding.outstanding_pages = 1;
        assert_eq!(
            outstanding.verify(),
            Err(RecoveryError::OutstandingNotZero(1))
        );
    }
}
