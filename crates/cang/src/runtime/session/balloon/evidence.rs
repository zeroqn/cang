//! Pure evidence scoring for the diagnostic proof (issue 05) and the
//! opt-in comparison (issue 04). No VM, no telemetry collection, no clock.

use super::{COMPARISON_ROUNDS, DIAGNOSTIC_MIN_EXTRA_RECOVERY_BYTES, DIAGNOSTIC_PAIRS, MIB_BYTES};

// ---------------------------------------------------------------------------
// Stage one: diagnostic pairs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetKind {
    Zero,
    NonZero256Mib,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PairOrder {
    ZeroFirst,
    NonZeroFirst,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticRun {
    pub(crate) kind: TargetKind,
    pub(crate) initial_private_resident_bytes: u64,
    pub(crate) hold_private_resident_bytes: u64,
    pub(crate) initial_host_memfree_bytes: u64,
    pub(crate) hold_host_memfree_bytes: u64,
    pub(crate) samples_complete_1hz: bool,
    pub(crate) window_aligned: bool,
    pub(crate) bound_same_vmm_boot: bool,
    pub(crate) full_target_completed: bool,
    pub(crate) timely_recovery: bool,
    pub(crate) intact_work: bool,
    pub(crate) delayed_free_page_report: bool,
    pub(crate) outer_balloon_changed: bool,
    pub(crate) unrelated_release: bool,
    pub(crate) host_pswpin_delta_bytes: u64,
    pub(crate) host_pswpout_delta_bytes: u64,
    pub(crate) missing_or_invalid: bool,
}

impl DiagnosticRun {
    fn private_gain_bytes(&self) -> i128 {
        // Map issue 05: subtract the hold median from the initial median of
        // private resident guest RAM. Reading the guest's resident private
        // RAM reclaims downward as the balloon inflates, so the recovered
        // amount is initial - hold.
        self.initial_private_resident_bytes as i128 - self.hold_private_resident_bytes as i128
    }

    fn host_memfree_gain_bytes(&self) -> i128 {
        self.hold_host_memfree_bytes as i128 - self.initial_host_memfree_bytes as i128
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticPair {
    pub(crate) order: PairOrder,
    pub(crate) fresh: bool,
    pub(crate) zero: DiagnosticRun,
    pub(crate) nonzero: DiagnosticRun,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NoGainControl {
    pub(crate) target: TargetKind,
    pub(crate) valid: bool,
    pub(crate) previously_reported_pages: bool,
    pub(crate) delayed_free_page_report: bool,
    pub(crate) outer_balloon_changed: bool,
    pub(crate) unrelated_release: bool,
    pub(crate) full_target_completed: bool,
    pub(crate) timely_recovery: bool,
    pub(crate) intact_work: bool,
    /// Additional gain that the scoring formula would credit after excluding
    /// previously reported pages. It must stay below the 128 MiB threshold, or
    /// the no-gain control has been credited for already returned pages.
    pub(crate) credited_extra_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticCampaign {
    pub(crate) pairs: Vec<DiagnosticPair>,
    pub(crate) no_gain_control: Option<NoGainControl>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiagnosticRejection {
    WrongPairCount {
        expected: usize,
        actual: usize,
    },
    OrderDoesNotAlternate {
        pair_index: usize,
    },
    WrongRunKind {
        pair_index: usize,
        run: &'static str,
    },
    NotFresh {
        pair_index: usize,
    },
    MissingOrInvalidObservation {
        pair_index: usize,
        run: &'static str,
    },
    IncompleteSamples {
        pair_index: usize,
        run: &'static str,
    },
    WindowNotAligned {
        pair_index: usize,
        run: &'static str,
    },
    UnboundVmmBoot {
        pair_index: usize,
        run: &'static str,
    },
    DelayedFreePageReport {
        pair_index: usize,
        run: &'static str,
    },
    OuterBalloonChanged {
        pair_index: usize,
        run: &'static str,
    },
    UnrelatedRelease {
        pair_index: usize,
        run: &'static str,
    },
    HostSwapActivity {
        pair_index: usize,
        run: &'static str,
    },
    IncompleteTarget {
        pair_index: usize,
    },
    RecoveryNotTimely {
        pair_index: usize,
        run: &'static str,
    },
    IntactWorkFailed {
        pair_index: usize,
        run: &'static str,
    },
    InsufficientPrivateResidentGain {
        pair_index: usize,
        extra_bytes: i128,
    },
    InsufficientHostMemFreeGain {
        pair_index: usize,
        extra_bytes: i128,
    },
    MissingNoGainControl,
    InvalidNoGainControl,
    NoGainControlNotPreReported,
    NoGainControlCreditedReturnedPages {
        credited_extra_bytes: u64,
    },
    NoGainControlDelayedFreePageReport,
    NoGainControlOuterBalloonChanged,
    NoGainControlUnrelatedRelease,
    NoGainControlIncompleteTarget,
    NoGainControlRecoveryOrWorkFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiagnosticVerdict {
    Pass,
    Fail(Vec<DiagnosticRejection>),
}

impl DiagnosticVerdict {
    pub(crate) fn is_pass(&self) -> bool {
        matches!(self, Self::Pass)
    }

    pub(crate) fn rejections(&self) -> &[DiagnosticRejection] {
        match self {
            Self::Pass => &[],
            Self::Fail(reasons) => reasons,
        }
    }
}

pub(crate) fn score_diagnostic(campaign: &DiagnosticCampaign) -> DiagnosticVerdict {
    let mut reasons = Vec::new();
    if campaign.pairs.len() != DIAGNOSTIC_PAIRS {
        reasons.push(DiagnosticRejection::WrongPairCount {
            expected: DIAGNOSTIC_PAIRS,
            actual: campaign.pairs.len(),
        });
    }
    for (index, pair) in campaign.pairs.iter().enumerate() {
        if index > 0 && pair.order == campaign.pairs[index - 1].order {
            reasons.push(DiagnosticRejection::OrderDoesNotAlternate { pair_index: index });
        }
        if !pair.fresh {
            reasons.push(DiagnosticRejection::NotFresh { pair_index: index });
        }
        match pair.order {
            PairOrder::ZeroFirst => {
                if pair.zero.kind != TargetKind::Zero {
                    reasons.push(DiagnosticRejection::WrongRunKind {
                        pair_index: index,
                        run: "zero",
                    });
                }
                if pair.nonzero.kind != TargetKind::NonZero256Mib {
                    reasons.push(DiagnosticRejection::WrongRunKind {
                        pair_index: index,
                        run: "nonzero",
                    });
                }
            }
            PairOrder::NonZeroFirst => {
                if pair.zero.kind != TargetKind::Zero {
                    reasons.push(DiagnosticRejection::WrongRunKind {
                        pair_index: index,
                        run: "zero",
                    });
                }
                if pair.nonzero.kind != TargetKind::NonZero256Mib {
                    reasons.push(DiagnosticRejection::WrongRunKind {
                        pair_index: index,
                        run: "nonzero",
                    });
                }
            }
        }
        validate_diagnostic_run(index, "zero", &pair.zero, false, &mut reasons);
        validate_diagnostic_run(index, "nonzero", &pair.nonzero, true, &mut reasons);
        let private_extra = pair.nonzero.private_gain_bytes() - pair.zero.private_gain_bytes();
        if private_extra < DIAGNOSTIC_MIN_EXTRA_RECOVERY_BYTES as i128 {
            reasons.push(DiagnosticRejection::InsufficientPrivateResidentGain {
                pair_index: index,
                extra_bytes: private_extra,
            });
        }
        let host_extra =
            pair.nonzero.host_memfree_gain_bytes() - pair.zero.host_memfree_gain_bytes();
        if host_extra < DIAGNOSTIC_MIN_EXTRA_RECOVERY_BYTES as i128 {
            reasons.push(DiagnosticRejection::InsufficientHostMemFreeGain {
                pair_index: index,
                extra_bytes: host_extra,
            });
        }
    }
    match &campaign.no_gain_control {
        None => reasons.push(DiagnosticRejection::MissingNoGainControl),
        Some(control) => validate_no_gain_control(control, &mut reasons),
    }
    if reasons.is_empty() {
        DiagnosticVerdict::Pass
    } else {
        DiagnosticVerdict::Fail(reasons)
    }
}

fn validate_diagnostic_run(
    pair_index: usize,
    run_name: &'static str,
    run: &DiagnosticRun,
    nonzero: bool,
    reasons: &mut Vec<DiagnosticRejection>,
) {
    if run.missing_or_invalid {
        reasons.push(DiagnosticRejection::MissingOrInvalidObservation {
            pair_index,
            run: run_name,
        });
    }
    if !run.samples_complete_1hz {
        reasons.push(DiagnosticRejection::IncompleteSamples {
            pair_index,
            run: run_name,
        });
    }
    if !run.window_aligned {
        reasons.push(DiagnosticRejection::WindowNotAligned {
            pair_index,
            run: run_name,
        });
    }
    if !run.bound_same_vmm_boot {
        reasons.push(DiagnosticRejection::UnboundVmmBoot {
            pair_index,
            run: run_name,
        });
    }
    if run.delayed_free_page_report {
        reasons.push(DiagnosticRejection::DelayedFreePageReport {
            pair_index,
            run: run_name,
        });
    }
    if run.outer_balloon_changed {
        reasons.push(DiagnosticRejection::OuterBalloonChanged {
            pair_index,
            run: run_name,
        });
    }
    if run.unrelated_release {
        reasons.push(DiagnosticRejection::UnrelatedRelease {
            pair_index,
            run: run_name,
        });
    }
    if run.host_pswpin_delta_bytes != 0 || run.host_pswpout_delta_bytes != 0 {
        reasons.push(DiagnosticRejection::HostSwapActivity {
            pair_index,
            run: run_name,
        });
    }
    if nonzero && !run.full_target_completed {
        reasons.push(DiagnosticRejection::IncompleteTarget { pair_index });
    }
    if !run.timely_recovery {
        reasons.push(DiagnosticRejection::RecoveryNotTimely {
            pair_index,
            run: run_name,
        });
    }
    if !run.intact_work {
        reasons.push(DiagnosticRejection::IntactWorkFailed {
            pair_index,
            run: run_name,
        });
    }
}

fn validate_no_gain_control(control: &NoGainControl, reasons: &mut Vec<DiagnosticRejection>) {
    if !control.valid || control.target != TargetKind::NonZero256Mib {
        reasons.push(DiagnosticRejection::InvalidNoGainControl);
    }
    if !control.previously_reported_pages {
        reasons.push(DiagnosticRejection::NoGainControlNotPreReported);
    }
    if control.delayed_free_page_report {
        reasons.push(DiagnosticRejection::NoGainControlDelayedFreePageReport);
    }
    if control.outer_balloon_changed {
        reasons.push(DiagnosticRejection::NoGainControlOuterBalloonChanged);
    }
    if control.unrelated_release {
        reasons.push(DiagnosticRejection::NoGainControlUnrelatedRelease);
    }
    if !control.full_target_completed {
        reasons.push(DiagnosticRejection::NoGainControlIncompleteTarget);
    }
    if !control.timely_recovery || !control.intact_work {
        reasons.push(DiagnosticRejection::NoGainControlRecoveryOrWorkFailed);
    }
    if control.credited_extra_bytes >= DIAGNOSTIC_MIN_EXTRA_RECOVERY_BYTES {
        reasons.push(DiagnosticRejection::NoGainControlCreditedReturnedPages {
            credited_extra_bytes: control.credited_extra_bytes,
        });
    }
}

// ---------------------------------------------------------------------------
// Stage two: opt-in comparison
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    OneGuest,
    TwoGuest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Variant {
    R,
    D,
    E,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Order {
    Rde,
    Der,
    Erd,
    Edr,
    Dre,
    Red,
}

impl Order {
    pub(crate) const ALL: [Self; 6] = [
        Self::Rde,
        Self::Der,
        Self::Erd,
        Self::Edr,
        Self::Dre,
        Self::Red,
    ];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Rde => "RDE",
            Self::Der => "DER",
            Self::Erd => "ERD",
            Self::Edr => "EDR",
            Self::Dre => "DRE",
            Self::Red => "RED",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuestCost {
    pub(crate) guest_id: String,
    pub(crate) build_duration_ms: u64,
    pub(crate) keystroke_p95_ms: u64,
    pub(crate) command_start_p95_ms: u64,
    pub(crate) keystroke_max_ms: u64,
    pub(crate) command_start_max_ms: u64,
    pub(crate) lost_probe: bool,
    pub(crate) killed: bool,
    pub(crate) hung: bool,
    pub(crate) restored_capacity_within_60s: bool,
    pub(crate) workload_integrity: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunEvidence {
    pub(crate) cache_exchange_independent: bool,
    pub(crate) swap_out_after_cache_bytes: u64,
    pub(crate) ten_intervals_at_least_64_pages_per_sec: bool,
    pub(crate) residual_pressure_evidence: bool,
    pub(crate) telemetry_valid: bool,
    pub(crate) material_interference: bool,
    pub(crate) matched_inputs: bool,
    pub(crate) safety_stop: bool,
    pub(crate) completed_increase: bool,
    pub(crate) recovery_verified: bool,
    pub(crate) direct_reuse_verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunCost {
    pub(crate) layout: Layout,
    pub(crate) round: u8,
    pub(crate) order: Order,
    pub(crate) variant: Variant,
    pub(crate) host_swap_out_bytes: u64,
    pub(crate) host_swap_in_bytes: u64,
    pub(crate) guests: Vec<GuestCost>,
    pub(crate) evidence: RunEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LayoutCampaign {
    pub(crate) layout: Layout,
    pub(crate) runs: Vec<RunCost>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ComparisonCampaign {
    pub(crate) layouts: Vec<LayoutCampaign>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ComparisonReason {
    MissingLayout(Layout),
    DuplicateLayout(Layout),
    WrongRoundCount {
        actual: usize,
    },
    RoundMissingVariant {
        round: u8,
        variant: Variant,
    },
    RoundDuplicateVariant {
        round: u8,
        variant: Variant,
    },
    OrderSetMismatch {
        order: Order,
    },
    DuplicateOrder {
        order: Order,
    },
    LayoutFieldMismatch,
    WrongGuestCount {
        round: u8,
        variant: Variant,
        actual: usize,
        expected: usize,
    },
    GuestSetMismatch {
        round: u8,
    },
    DuplicateGuestId {
        round: u8,
        variant: Variant,
        guest: String,
    },
    InvalidTelemetry {
        round: u8,
        variant: Variant,
    },
    MismatchedInputs {
        round: u8,
        variant: Variant,
    },
    MaterialInterference {
        round: u8,
        variant: Variant,
    },
    SafetyStop {
        round: u8,
        variant: Variant,
    },
    LostProbe {
        round: u8,
        variant: Variant,
        guest: String,
    },
    Kill {
        round: u8,
        variant: Variant,
        guest: String,
    },
    Hang {
        round: u8,
        variant: Variant,
        guest: String,
    },
    KeystrokeHardLimit {
        round: u8,
        variant: Variant,
        guest: String,
    },
    CommandStartHardLimit {
        round: u8,
        variant: Variant,
        guest: String,
    },
    RecoveryDeadline {
        round: u8,
        variant: Variant,
        guest: String,
    },
    WorkloadIntegrity {
        round: u8,
        variant: Variant,
        guest: String,
    },
    ReferenceNoPressureNeed {
        round: u8,
        variant: Variant,
    },
    MissingActivation {
        round: u8,
        variant: Variant,
    },
    MissingRecoveryOrReuse {
        round: u8,
        variant: Variant,
    },
    SwapOutReduction {
        control: Variant,
    },
    SwapOutWins {
        control: Variant,
        wins: u8,
    },
    SwapOutNoise {
        control: Variant,
    },
    SwapInLimit {
        control: Variant,
    },
    TotalTrafficNotLower {
        control: Variant,
    },
    BuildDurationLimit {
        control: Variant,
        guest: String,
    },
    KeystrokeP95Limit {
        control: Variant,
        guest: String,
    },
    CommandStartP95Limit {
        control: Variant,
        guest: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScoreVerdict {
    Pass,
    Fail,
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LayoutVerdict {
    pub(crate) layout: Layout,
    pub(crate) verdict: ScoreVerdict,
    pub(crate) reasons: Vec<ComparisonReason>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ComparisonVerdict {
    pub(crate) verdict: ScoreVerdict,
    pub(crate) layouts: Vec<LayoutVerdict>,
}

impl ComparisonVerdict {
    pub(crate) fn is_pass(&self) -> bool {
        self.verdict == ScoreVerdict::Pass
    }
}

const MIB: u64 = MIB_BYTES;
const MIN_CONTROL_SWAP_OUT_BYTES: u64 = 256 * MIB;
const SWAP_IN_FLOOR_BYTES: u64 = 16 * MIB;
const KEYSTROKE_FLOOR_MS: u64 = 5;
const COMMAND_FLOOR_MS: u64 = 25;
const KEYSTROKE_HARD_MAX_MS: u64 = 1000;
const COMMAND_HARD_MAX_MS: u64 = 2000;

fn median2(values: &[i128]) -> i128 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    debug_assert!(n == COMPARISON_ROUNDS);
    sorted[2] + sorted[3]
}

/// `4 * MAD` for six values, exactly, given `2 * median` passed in.
fn mad4(values: &[i128], median2_value: i128) -> i128 {
    let mut diffs: Vec<i128> = values
        .iter()
        .map(|value| (2 * value - median2_value).abs())
        .collect();
    diffs.sort_unstable();
    diffs[2] + diffs[3]
}

pub(crate) fn score_comparison(campaign: &ComparisonCampaign) -> ComparisonVerdict {
    let mut layouts_out = Vec::new();
    let mut seen_one = false;
    let mut seen_two = false;
    let mut missing = Vec::new();
    for layout in campaign.layouts.iter() {
        match layout.layout {
            Layout::OneGuest => {
                if seen_one {
                    layouts_out.push(LayoutVerdict {
                        layout: Layout::OneGuest,
                        verdict: ScoreVerdict::Fail,
                        reasons: vec![ComparisonReason::DuplicateLayout(Layout::OneGuest)],
                    });
                    continue;
                }
                seen_one = true;
            }
            Layout::TwoGuest => {
                if seen_two {
                    layouts_out.push(LayoutVerdict {
                        layout: Layout::TwoGuest,
                        verdict: ScoreVerdict::Fail,
                        reasons: vec![ComparisonReason::DuplicateLayout(Layout::TwoGuest)],
                    });
                    continue;
                }
                seen_two = true;
            }
        }
        layouts_out.push(score_layout(layout));
    }
    if !seen_one {
        missing.push(Layout::OneGuest);
    }
    if !seen_two {
        missing.push(Layout::TwoGuest);
    }
    for layout in missing {
        layouts_out.push(LayoutVerdict {
            layout,
            verdict: ScoreVerdict::Inconclusive,
            reasons: vec![ComparisonReason::MissingLayout(layout)],
        });
    }
    let verdict = if layouts_out.iter().any(|l| l.verdict == ScoreVerdict::Fail) {
        ScoreVerdict::Fail
    } else if layouts_out
        .iter()
        .any(|l| l.verdict == ScoreVerdict::Inconclusive)
    {
        ScoreVerdict::Inconclusive
    } else {
        ScoreVerdict::Pass
    };
    ComparisonVerdict {
        verdict,
        layouts: layouts_out,
    }
}

fn score_layout(layout: &LayoutCampaign) -> LayoutVerdict {
    let mut hard_reasons = Vec::new();
    let mut inconclusive_reasons = Vec::new();
    if layout.runs.len() != COMPARISON_ROUNDS * 3 {
        hard_reasons.push(ComparisonReason::WrongRoundCount {
            actual: layout.runs.len(),
        });
    }
    let expected_guests = match layout.layout {
        Layout::OneGuest => 1,
        Layout::TwoGuest => 2,
    };
    // Validate round/variant grid and order coverage. Each matched round has
    // one order (RDE etc) shared by its three variant runs, and the six rounds
    // use each of the six orders exactly once.
    let mut orders_by_round: std::collections::BTreeMap<u8, Order> =
        std::collections::BTreeMap::new();
    let mut used_orders: std::collections::BTreeSet<Order> = std::collections::BTreeSet::new();
    let mut run_map: std::collections::BTreeMap<(u8, Variant), &RunCost> =
        std::collections::BTreeMap::new();
    for run in &layout.runs {
        if run.layout != layout.layout {
            hard_reasons.push(ComparisonReason::LayoutFieldMismatch);
        }
        if run.round == 0 || run.round as usize > COMPARISON_ROUNDS {
            hard_reasons.push(ComparisonReason::WrongRoundCount {
                actual: layout.runs.len(),
            });
            continue;
        }
        match orders_by_round.get(&run.round) {
            Some(existing) if *existing != run.order => {
                hard_reasons.push(ComparisonReason::OrderSetMismatch { order: run.order });
            }
            Some(_) => {}
            None => {
                orders_by_round.insert(run.round, run.order);
                if !used_orders.insert(run.order) {
                    hard_reasons.push(ComparisonReason::DuplicateOrder { order: run.order });
                }
            }
        }
        if run_map.insert((run.round, run.variant), run).is_some() {
            hard_reasons.push(ComparisonReason::RoundDuplicateVariant {
                round: run.round,
                variant: run.variant,
            });
        }
    }
    for order in Order::ALL {
        if !used_orders.contains(&order) {
            hard_reasons.push(ComparisonReason::OrderSetMismatch { order });
        }
    }
    let mut layout_guest_ids: Option<Vec<String>> = None;
    for round in 1..=COMPARISON_ROUNDS as u8 {
        for variant in [Variant::R, Variant::D, Variant::E] {
            if !run_map.contains_key(&(round, variant)) {
                hard_reasons.push(ComparisonReason::RoundMissingVariant { round, variant });
            }
        }
        // Matched guest sets across the three variants of a round and across
        // all rounds of the layout. The metric scorer joins per-guest costs by
        // identifier, so both a duplicate identifier inside one run and an
        // identifier change between rounds are validation failures.
        let mut round_reference_ids: Option<Vec<String>> = None;
        for variant in [Variant::R, Variant::D, Variant::E] {
            let Some(run) = run_map.get(&(round, variant)) else {
                continue;
            };
            if run.guests.len() != expected_guests {
                hard_reasons.push(ComparisonReason::WrongGuestCount {
                    round,
                    variant,
                    actual: run.guests.len(),
                    expected: expected_guests,
                });
            }
            let mut ids: Vec<String> = run.guests.iter().map(|g| g.guest_id.clone()).collect();
            ids.sort();
            for pair in ids.windows(2) {
                if pair[0] == pair[1] {
                    hard_reasons.push(ComparisonReason::DuplicateGuestId {
                        round,
                        variant,
                        guest: pair[0].clone(),
                    });
                }
            }
            if let Some(reference) = &round_reference_ids {
                if reference != &ids {
                    hard_reasons.push(ComparisonReason::GuestSetMismatch { round });
                }
            } else {
                round_reference_ids = Some(ids.clone());
            }
            if let Some(reference) = &layout_guest_ids {
                if reference != &ids {
                    hard_reasons.push(ComparisonReason::GuestSetMismatch { round });
                }
            } else {
                layout_guest_ids = Some(ids);
            }
        }
    }
    // Validate each run's evidence/hard failures.
    for run in &layout.runs {
        let round = run.round;
        let variant = run.variant;
        if !run.evidence.telemetry_valid {
            inconclusive_reasons.push(ComparisonReason::InvalidTelemetry { round, variant });
        }
        if !run.evidence.matched_inputs {
            inconclusive_reasons.push(ComparisonReason::MismatchedInputs { round, variant });
        }
        if run.evidence.material_interference {
            inconclusive_reasons.push(ComparisonReason::MaterialInterference { round, variant });
        }
        if run.evidence.safety_stop {
            hard_reasons.push(ComparisonReason::SafetyStop { round, variant });
        }
        if run.evidence.material_interference {
            // Material interference rejects a pass; retained as inconclusive
            // only when no hard failure/safety stop occurred.
        }
        for guest in &run.guests {
            if guest.lost_probe {
                hard_reasons.push(ComparisonReason::LostProbe {
                    round,
                    variant,
                    guest: guest.guest_id.clone(),
                });
            }
            if guest.killed {
                hard_reasons.push(ComparisonReason::Kill {
                    round,
                    variant,
                    guest: guest.guest_id.clone(),
                });
            }
            if guest.hung {
                hard_reasons.push(ComparisonReason::Hang {
                    round,
                    variant,
                    guest: guest.guest_id.clone(),
                });
            }
            if guest.keystroke_max_ms > KEYSTROKE_HARD_MAX_MS {
                hard_reasons.push(ComparisonReason::KeystrokeHardLimit {
                    round,
                    variant,
                    guest: guest.guest_id.clone(),
                });
            }
            if guest.command_start_max_ms > COMMAND_HARD_MAX_MS {
                hard_reasons.push(ComparisonReason::CommandStartHardLimit {
                    round,
                    variant,
                    guest: guest.guest_id.clone(),
                });
            }
            if !guest.restored_capacity_within_60s {
                hard_reasons.push(ComparisonReason::RecoveryDeadline {
                    round,
                    variant,
                    guest: guest.guest_id.clone(),
                });
            }
            if !guest.workload_integrity {
                hard_reasons.push(ComparisonReason::WorkloadIntegrity {
                    round,
                    variant,
                    guest: guest.guest_id.clone(),
                });
            }
        }
        if matches!(variant, Variant::R | Variant::D) {
            let need_met = run.evidence.cache_exchange_independent
                && run.evidence.swap_out_after_cache_bytes >= MIN_CONTROL_SWAP_OUT_BYTES
                && run.evidence.ten_intervals_at_least_64_pages_per_sec;
            if !need_met {
                inconclusive_reasons
                    .push(ComparisonReason::ReferenceNoPressureNeed { round, variant });
            }
        }
        if variant == Variant::E {
            if !run.evidence.completed_increase || !run.evidence.residual_pressure_evidence {
                inconclusive_reasons.push(ComparisonReason::MissingActivation { round, variant });
            }
            if !run.evidence.recovery_verified || !run.evidence.direct_reuse_verified {
                inconclusive_reasons
                    .push(ComparisonReason::MissingRecoveryOrReuse { round, variant });
            }
        }
    }

    // Wait: a quiet reference/no need or missing activation is inconclusive,
    // while a hard failure overrides any positive metric result. Only score the
    // metrics if the grid and telemetry are usable.
    let mut metric_failures = Vec::new();
    if hard_reasons.is_empty() && inconclusive_reasons.is_empty() {
        for control in [Variant::R, Variant::D] {
            compare_enabled_to_control(layout, &run_map, control, &mut metric_failures);
        }
    }

    let mut reasons = Vec::new();
    let verdict;
    if !hard_reasons.is_empty() {
        verdict = ScoreVerdict::Fail;
        reasons.extend(hard_reasons);
        reasons.extend(metric_failures);
        reasons.extend(inconclusive_reasons);
    } else if !metric_failures.is_empty() {
        verdict = ScoreVerdict::Fail;
        reasons = metric_failures;
        reasons.extend(inconclusive_reasons);
    } else if !inconclusive_reasons.is_empty() {
        verdict = ScoreVerdict::Inconclusive;
        reasons = inconclusive_reasons;
    } else {
        verdict = ScoreVerdict::Pass;
    }
    LayoutVerdict {
        layout: layout.layout,
        verdict,
        reasons,
    }
}

fn compare_enabled_to_control(
    layout: &LayoutCampaign,
    run_map: &std::collections::BTreeMap<(u8, Variant), &RunCost>,
    control: Variant,
    failures: &mut Vec<ComparisonReason>,
) {
    let mut control_runs = Vec::new();
    let mut enabled_runs = Vec::new();
    for round in 1..=COMPARISON_ROUNDS as u8 {
        control_runs.push(*run_map.get(&(round, control)).expect("grid checked"));
        enabled_runs.push(*run_map.get(&(round, Variant::E)).expect("grid checked"));
    }
    let control_values = |f: &dyn Fn(&RunCost) -> u64| -> Vec<i128> {
        control_runs.iter().map(|r| f(r) as i128).collect()
    };
    let enabled_values = |f: &dyn Fn(&RunCost) -> u64| -> Vec<i128> {
        enabled_runs.iter().map(|r| f(r) as i128).collect()
    };

    // Host swap-out: at least 25% less by volume.
    let c_out_vals = control_values(&|r| r.host_swap_out_bytes);
    let e_out_vals = enabled_values(&|r| r.host_swap_out_bytes);
    let c_out_med2 = median2(&c_out_vals);
    let e_out_med2 = median2(&e_out_vals);
    if 4 * e_out_med2 > 3 * c_out_med2 {
        failures.push(ComparisonReason::SwapOutReduction { control });
    }
    // Wins in at least 5 of 6 matched rounds (strictly less).
    let wins = control_runs
        .iter()
        .zip(enabled_runs.iter())
        .filter(|(c, e)| e.host_swap_out_bytes < c.host_swap_out_bytes)
        .count() as u8;
    if wins < 5 {
        failures.push(ComparisonReason::SwapOutWins { control, wins });
    }
    // Noise: median savings against each control must exceed twice the
    // largest MAD among R, D and E, each deviation about its own median.
    let r_out_vals = (1..=COMPARISON_ROUNDS as u8)
        .map(|round| run_map[&(round, Variant::R)].host_swap_out_bytes as i128)
        .collect::<Vec<_>>();
    let d_out_vals = (1..=COMPARISON_ROUNDS as u8)
        .map(|round| run_map[&(round, Variant::D)].host_swap_out_bytes as i128)
        .collect::<Vec<_>>();
    let r_out_mad4 = mad4(&r_out_vals, median2(&r_out_vals));
    let d_out_mad4 = mad4(&d_out_vals, median2(&d_out_vals));
    let e_out_mad4 = mad4(&e_out_vals, e_out_med2);
    let max_mad4 = r_out_mad4.max(d_out_mad4).max(e_out_mad4);
    let savings_med2 = c_out_med2 - e_out_med2;
    if savings_med2 <= max_mad4 {
        failures.push(ComparisonReason::SwapOutNoise { control });
    }

    // Swap-in: increase <= max(5% control, 16 MiB).
    let c_in_vals = control_values(&|r| r.host_swap_in_bytes);
    let e_in_vals = enabled_values(&|r| r.host_swap_in_bytes);
    let c_in_med2 = median2(&c_in_vals);
    let e_in_med2 = median2(&e_in_vals);
    let swap_in_increase2 = e_in_med2 - c_in_med2;
    if swap_in_increase2 > 0
        && 20 * swap_in_increase2 > c_in_med2.max(20 * (2 * SWAP_IN_FLOOR_BYTES as i128))
    {
        failures.push(ComparisonReason::SwapInLimit { control });
    }

    // Total traffic: lower median of swap-in + swap-out.
    let c_total = control_values(&|r| r.host_swap_in_bytes.saturating_add(r.host_swap_out_bytes));
    let e_total = enabled_values(&|r| r.host_swap_in_bytes.saturating_add(r.host_swap_out_bytes));
    if median2(&e_total) >= median2(&c_total) {
        failures.push(ComparisonReason::TotalTrafficNotLower { control });
    }

    // Per-guest costs. Guest sets were matched during grid validation; fail
    // closed without panicking if a caller reaches here with mismatched IDs.
    let mut guest_ids: Vec<String> = control_runs[0]
        .guests
        .iter()
        .map(|g| g.guest_id.clone())
        .collect();
    guest_ids.sort();
    let guest_series = |runs: &[&RunCost],
                        guest_id: &str,
                        metric: &dyn Fn(&GuestCost) -> u64|
     -> Option<Vec<i128>> {
        runs.iter()
            .map(|r| guest_value(r, guest_id).map(|g| metric(g) as i128))
            .collect()
    };
    for guest_id in guest_ids {
        let Some(c_build) = guest_series(&control_runs, &guest_id, &|g| g.build_duration_ms) else {
            failures.push(ComparisonReason::GuestSetMismatch {
                round: control_runs[0].round,
            });
            continue;
        };
        let Some(e_build) = guest_series(&enabled_runs, &guest_id, &|g| g.build_duration_ms) else {
            failures.push(ComparisonReason::GuestSetMismatch {
                round: enabled_runs[0].round,
            });
            continue;
        };
        let c_build_med2 = median2(&c_build);
        let e_build_med2 = median2(&e_build);
        let build_lhs2 = e_build_med2 - c_build_med2;
        if build_lhs2 > 0 && 20 * build_lhs2 > c_build_med2 {
            failures.push(ComparisonReason::BuildDurationLimit {
                control,
                guest: guest_id.clone(),
            });
        }

        let key_vals = |runs: &[&RunCost]| -> Option<Vec<i128>> {
            guest_series(runs, &guest_id, &|g| g.keystroke_p95_ms)
        };
        let (Some(c_key), Some(e_key)) = (key_vals(&control_runs), key_vals(&enabled_runs)) else {
            failures.push(ComparisonReason::GuestSetMismatch {
                round: control_runs[0].round,
            });
            continue;
        };
        let c_key_med2 = median2(&c_key);
        let e_key_med2 = median2(&e_key);
        let key_lhs2 = e_key_med2 - c_key_med2;
        if key_lhs2 > 0 && 10 * key_lhs2 > c_key_med2.max(10 * (2 * KEYSTROKE_FLOOR_MS as i128)) {
            failures.push(ComparisonReason::KeystrokeP95Limit {
                control,
                guest: guest_id.clone(),
            });
        }

        let cmd_vals = |runs: &[&RunCost]| -> Option<Vec<i128>> {
            guest_series(runs, &guest_id, &|g| g.command_start_p95_ms)
        };
        let (Some(c_cmd), Some(e_cmd)) = (cmd_vals(&control_runs), cmd_vals(&enabled_runs)) else {
            failures.push(ComparisonReason::GuestSetMismatch {
                round: control_runs[0].round,
            });
            continue;
        };
        let c_cmd_med2 = median2(&c_cmd);
        let e_cmd_med2 = median2(&e_cmd);
        let cmd_lhs2 = e_cmd_med2 - c_cmd_med2;
        if cmd_lhs2 > 0 && 10 * cmd_lhs2 > c_cmd_med2.max(10 * (2 * COMMAND_FLOOR_MS as i128)) {
            failures.push(ComparisonReason::CommandStartP95Limit {
                control,
                guest: guest_id.clone(),
            });
        }
    }
    let _ = layout;
}

fn guest_value<'a>(run: &'a RunCost, guest_id: &str) -> Option<&'a GuestCost> {
    run.guests.iter().find(|g| g.guest_id == guest_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = MIB_BYTES;

    fn run(
        kind: TargetKind,
        initial_priv: u64,
        hold_priv: u64,
        initial_free: u64,
        hold_free: u64,
    ) -> DiagnosticRun {
        DiagnosticRun {
            kind,
            initial_private_resident_bytes: initial_priv,
            hold_private_resident_bytes: hold_priv,
            initial_host_memfree_bytes: initial_free,
            hold_host_memfree_bytes: hold_free,
            samples_complete_1hz: true,
            window_aligned: true,
            bound_same_vmm_boot: true,
            full_target_completed: kind == TargetKind::NonZero256Mib,
            timely_recovery: true,
            intact_work: true,
            delayed_free_page_report: false,
            outer_balloon_changed: false,
            unrelated_release: false,
            host_pswpin_delta_bytes: 0,
            host_pswpout_delta_bytes: 0,
            missing_or_invalid: false,
        }
    }

    fn passing_diagnostic() -> DiagnosticCampaign {
        let mut pairs = Vec::new();
        for order in [
            PairOrder::ZeroFirst,
            PairOrder::NonZeroFirst,
            PairOrder::ZeroFirst,
        ]
        .into_iter()
        {
            let zero = run(
                TargetKind::Zero,
                1000 * MIB,
                1000 * MIB,
                2000 * MIB,
                2000 * MIB,
            );
            let nonzero = run(
                TargetKind::NonZero256Mib,
                1000 * MIB,
                800 * MIB,
                2000 * MIB,
                2200 * MIB,
            );
            pairs.push(DiagnosticPair {
                order,
                fresh: true,
                zero,
                nonzero,
            });
        }
        DiagnosticCampaign {
            pairs,
            no_gain_control: Some(NoGainControl {
                target: TargetKind::NonZero256Mib,
                valid: true,
                previously_reported_pages: true,
                delayed_free_page_report: false,
                outer_balloon_changed: false,
                unrelated_release: false,
                full_target_completed: true,
                timely_recovery: true,
                intact_work: true,
                credited_extra_bytes: 32 * MIB,
            }),
        }
    }

    #[test]
    fn diagnostic_pairs_require_128_mib_on_both_measures_every_pair() {
        assert_eq!(
            score_diagnostic(&passing_diagnostic()),
            DiagnosticVerdict::Pass
        );
        let mut exact = passing_diagnostic();
        exact.pairs[0].nonzero.hold_private_resident_bytes = 872 * MIB;
        exact.pairs[0].nonzero.hold_host_memfree_bytes = 2128 * MIB;
        assert_eq!(score_diagnostic(&exact), DiagnosticVerdict::Pass);

        let mut short_private = passing_diagnostic();
        short_private.pairs[1].nonzero.hold_private_resident_bytes = 873 * MIB;
        assert!(matches!(
            score_diagnostic(&short_private),
            DiagnosticVerdict::Fail(ref r)
                if r.iter().any(|x| matches!(
                    x,
                    DiagnosticRejection::InsufficientPrivateResidentGain { .. }
                ))
        ));

        // A rise in private resident guest RAM across the window is not a
        // recovery, even if host MemFree rose.
        let mut rose_private = passing_diagnostic();
        rose_private.pairs[2].nonzero.hold_private_resident_bytes = 1001 * MIB;
        assert!(matches!(
            score_diagnostic(&rose_private),
            DiagnosticVerdict::Fail(ref r)
                if r.iter().any(|x| matches!(
                    x,
                    DiagnosticRejection::InsufficientPrivateResidentGain { .. }
                ))
        ));
        let mut short_host = passing_diagnostic();
        short_host.pairs[2].nonzero.hold_host_memfree_bytes = 2127 * MIB;
        assert!(matches!(
            score_diagnostic(&short_host),
            DiagnosticVerdict::Fail(ref r)
                if r.iter().any(|x| matches!(
                    x,
                    DiagnosticRejection::InsufficientHostMemFreeGain { .. }
                ))
        ));
    }

    #[test]
    fn diagnostic_rejects_invalid_delayed_unrelated_swap_order_missing_and_no_gain() {
        let mut missing = passing_diagnostic();
        missing.pairs[0].nonzero.missing_or_invalid = true;
        assert!(!score_diagnostic(&missing).is_pass());

        let mut delayed = passing_diagnostic();
        delayed.pairs[1].zero.delayed_free_page_report = true;
        assert!(!score_diagnostic(&delayed).is_pass());

        let mut unrelated = passing_diagnostic();
        unrelated.pairs[0].nonzero.unrelated_release = true;
        assert!(!score_diagnostic(&unrelated).is_pass());

        let mut outer = passing_diagnostic();
        outer.pairs[0].nonzero.outer_balloon_changed = true;
        assert!(!score_diagnostic(&outer).is_pass());

        let mut swap = passing_diagnostic();
        swap.pairs[2].nonzero.host_pswpout_delta_bytes = 1;
        assert!(!score_diagnostic(&swap).is_pass());

        let mut order = passing_diagnostic();
        order.pairs[1].order = PairOrder::ZeroFirst;
        assert!(!score_diagnostic(&order).is_pass());

        let mut not_alternating = passing_diagnostic();
        not_alternating.pairs[2].order = PairOrder::NonZeroFirst;
        assert!(!score_diagnostic(&not_alternating).is_pass());

        let mut fresh = passing_diagnostic();
        fresh.pairs[0].fresh = false;
        assert!(!score_diagnostic(&fresh).is_pass());

        let mut no_control = passing_diagnostic();
        no_control.no_gain_control = None;
        assert!(!score_diagnostic(&no_control).is_pass());

        let mut credited = passing_diagnostic();
        credited
            .no_gain_control
            .as_mut()
            .unwrap()
            .credited_extra_bytes = 128 * MIB;
        assert!(!score_diagnostic(&credited).is_pass());

        let mut preported = passing_diagnostic();
        preported
            .no_gain_control
            .as_mut()
            .unwrap()
            .previously_reported_pages = false;
        assert!(!score_diagnostic(&preported).is_pass());

        let mut target_incomplete = passing_diagnostic();
        target_incomplete.pairs[0].nonzero.full_target_completed = false;
        assert!(!score_diagnostic(&target_incomplete).is_pass());

        let mut recovery = passing_diagnostic();
        recovery.pairs[0].nonzero.timely_recovery = false;
        assert!(!score_diagnostic(&recovery).is_pass());
    }

    // -- comparison helpers -------------------------------------------------

    fn guest(id: &str) -> GuestCost {
        GuestCost {
            guest_id: id.to_owned(),
            build_duration_ms: 10_000,
            keystroke_p95_ms: 20,
            command_start_p95_ms: 100,
            keystroke_max_ms: 200,
            command_start_max_ms: 500,
            lost_probe: false,
            killed: false,
            hung: false,
            restored_capacity_within_60s: true,
            workload_integrity: true,
        }
    }

    fn base_evidence(variant: Variant) -> RunEvidence {
        RunEvidence {
            cache_exchange_independent: true,
            swap_out_after_cache_bytes: if matches!(variant, Variant::R | Variant::D) {
                512 * MIB
            } else {
                128 * MIB
            },
            ten_intervals_at_least_64_pages_per_sec: true,
            residual_pressure_evidence: variant == Variant::E,
            telemetry_valid: true,
            material_interference: false,
            matched_inputs: true,
            safety_stop: false,
            completed_increase: variant == Variant::E,
            recovery_verified: true,
            direct_reuse_verified: variant == Variant::E,
        }
    }

    /// Six orders across six rounds; each variant appears once per round.
    fn layout_campaign(layout: Layout) -> LayoutCampaign {
        let mut runs = Vec::new();
        let guest_ids = match layout {
            Layout::OneGuest => vec!["g1".to_owned()],
            Layout::TwoGuest => vec!["g1".to_owned(), "g2".to_owned()],
        };
        for (round_index, order) in Order::ALL.into_iter().enumerate() {
            let round = (round_index + 1) as u8;
            let order_variants = match order {
                Order::Rde => [Variant::R, Variant::D, Variant::E],
                Order::Der => [Variant::D, Variant::E, Variant::R],
                Order::Erd => [Variant::E, Variant::R, Variant::D],
                Order::Edr => [Variant::E, Variant::D, Variant::R],
                Order::Dre => [Variant::D, Variant::R, Variant::E],
                Order::Red => [Variant::R, Variant::E, Variant::D],
            };
            for variant in order_variants {
                // E saves 40% swap-out vs R/D, has less total traffic, same
                // swap-in and identical guest costs => passing by default.
                let (swap_out, swap_in) = match variant {
                    Variant::R => (5000 * MIB, 100 * MIB),
                    Variant::D => (4800 * MIB, 100 * MIB),
                    Variant::E => (2800 * MIB, 105 * MIB),
                };
                runs.push(RunCost {
                    layout,
                    round,
                    order,
                    variant,
                    host_swap_out_bytes: swap_out + (round_index as u64 * 10 * MIB),
                    host_swap_in_bytes: swap_in,
                    guests: guest_ids.iter().map(|id| guest(id)).collect(),
                    evidence: base_evidence(variant),
                });
            }
        }
        LayoutCampaign { layout, runs }
    }

    fn passing_campaign() -> ComparisonCampaign {
        ComparisonCampaign {
            layouts: vec![
                layout_campaign(Layout::OneGuest),
                layout_campaign(Layout::TwoGuest),
            ],
        }
    }

    #[test]
    fn comparison_passes_both_layouts_and_requires_both() {
        let verdict = score_comparison(&passing_campaign());
        assert_eq!(verdict.verdict, ScoreVerdict::Pass);
        assert_eq!(verdict.layouts.len(), 2);

        let mut one_only = passing_campaign();
        one_only.layouts.retain(|l| l.layout == Layout::OneGuest);
        assert_eq!(
            score_comparison(&one_only).verdict,
            ScoreVerdict::Inconclusive
        );

        let mut duplicate = passing_campaign();
        duplicate.layouts.push(layout_campaign(Layout::OneGuest));
        assert_eq!(score_comparison(&duplicate).verdict, ScoreVerdict::Fail);
    }

    fn modify_layout(campaign: &mut ComparisonCampaign, f: impl Fn(&mut LayoutCampaign)) {
        f(&mut campaign.layouts[0]);
    }

    #[test]
    fn comparison_exact_swap_out_25_percent_and_five_of_six_wins() {
        let mut exact = passing_campaign();
        modify_layout(&mut exact, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::R {
                    run.host_swap_out_bytes = 4000 * MIB;
                } else if run.variant == Variant::E {
                    run.host_swap_out_bytes = 3000 * MIB; // exactly 25% less
                }
            }
        });
        assert_eq!(score_comparison(&exact).verdict, ScoreVerdict::Pass);
        let mut below = passing_campaign();
        modify_layout(&mut below, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::R {
                    run.host_swap_out_bytes = 4000 * MIB;
                } else if run.variant == Variant::E {
                    run.host_swap_out_bytes = 3001 * MIB;
                }
            }
        });
        assert!(
            score_comparison(&below).layouts[0]
                .reasons
                .iter()
                .find(|r| matches!(r, ComparisonReason::SwapOutReduction { .. }))
                .is_some()
        );

        // 5 of 6 wins passes; 4 wins fails.
        let mut five = passing_campaign();
        modify_layout(&mut five, |l| {
            let round = 1;
            for run in &mut l.runs {
                if run.round == round && run.variant == Variant::E {
                    run.host_swap_out_bytes = 6000 * MIB;
                }
            }
        });
        // Even with one loss, median still much lower and MAD allows savings.
        let verdict = score_comparison(&five);
        assert!(
            !verdict.layouts[0]
                .reasons
                .iter()
                .any(|r| matches!(r, ComparisonReason::SwapOutWins { .. }))
        );
        let mut four = passing_campaign();
        modify_layout(&mut four, |l| {
            for run in &mut l.runs {
                if matches!(run.round, 1 | 2) && run.variant == Variant::E {
                    run.host_swap_out_bytes = 6000 * MIB;
                }
            }
        });
        assert!(
            score_comparison(&four).layouts[0]
                .reasons
                .iter()
                .any(|r| matches!(r, ComparisonReason::SwapOutWins { wins: 4, .. }))
        );
    }

    #[test]
    fn comparison_noise_mad_noise_limit_and_total_traffic() {
        let mut noisy = passing_campaign();
        modify_layout(&mut noisy, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::E {
                    // Wide spread across all six values gives a large MAD;
                    // the median saving no longer exceeds twice the MAD.
                    run.host_swap_out_bytes = match run.round {
                        1 => 4900 * MIB,
                        2 => 4950 * MIB,
                        3 => 5000 * MIB,
                        4 => 1500 * MIB,
                        5 => 1550 * MIB,
                        _ => 1600 * MIB,
                    };
                }
                if run.variant == Variant::R {
                    run.host_swap_out_bytes = 5000 * MIB;
                }
            }
        });
        assert!(
            score_comparison(&noisy).layouts[0]
                .reasons
                .iter()
                .any(|r| matches!(r, ComparisonReason::SwapOutNoise { .. }))
        );

        // Swap-in limit: control median 100 MiB; 5% is 5 MiB, floor is 16 MiB.
        let mut swap_in = passing_campaign();
        modify_layout(&mut swap_in, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::R {
                    run.host_swap_in_bytes = 100 * MIB;
                } else if run.variant == Variant::E {
                    run.host_swap_in_bytes = 116 * MIB; // +16 exactly allowed
                }
            }
        });
        assert_eq!(score_comparison(&swap_in).verdict, ScoreVerdict::Pass);
        modify_layout(&mut swap_in, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::E {
                    run.host_swap_in_bytes = 116 * MIB + 1;
                }
            }
        });
        assert!(
            score_comparison(&swap_in).layouts[0]
                .reasons
                .iter()
                .any(|r| matches!(r, ComparisonReason::SwapInLimit { .. }))
        );

        // Total traffic lower: make E swap-in huge enough to lose total while
        // staying within swap-in? Since swap-in limit fail also; isolate by
        // making E swap-out savings large and swap-in exactly within limit but
        // total still higher? Use swap-in 116 MiB vs 100 and swap-out lower by
        // 2 GiB => total lower. Instead check a case where E has same swap-out
        // and higher swap-in but within limit: total traffic fails.
        let mut total = passing_campaign();
        modify_layout(&mut total, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::R || run.variant == Variant::D {
                    run.host_swap_out_bytes = 5000 * MIB;
                    run.host_swap_in_bytes = 100 * MIB;
                } else {
                    run.host_swap_out_bytes = 3000 * MIB;
                    run.host_swap_in_bytes = 100 * MIB;
                }
            }
        });
        assert_eq!(score_comparison(&total).verdict, ScoreVerdict::Pass);
        // Make E swap-in so high it fails swap-in and total; test total reason.
        modify_layout(&mut total, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::E {
                    run.host_swap_in_bytes = 9000 * MIB;
                }
            }
        });
        let reasons = &score_comparison(&total).layouts[0].reasons;
        assert!(
            reasons
                .iter()
                .any(|r| matches!(r, ComparisonReason::SwapInLimit { .. }))
        );
        assert!(
            reasons
                .iter()
                .any(|r| matches!(r, ComparisonReason::TotalTrafficNotLower { .. }))
        );
    }

    #[test]
    fn comparison_guest_latency_and_build_limits_and_hard_failures() {
        // Build 5.000001% fails; exactly 5% passes.
        let mut build = passing_campaign();
        modify_layout(&mut build, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::R {
                    run.guests[0].build_duration_ms = 10_000;
                } else if run.variant == Variant::E {
                    run.guests[0].build_duration_ms = 10_500;
                }
            }
        });
        assert_eq!(score_comparison(&build).verdict, ScoreVerdict::Pass);
        modify_layout(&mut build, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::E {
                    run.guests[0].build_duration_ms = 10_501;
                }
            }
        });
        assert!(
            score_comparison(&build).layouts[0]
                .reasons
                .iter()
                .any(|r| matches!(r, ComparisonReason::BuildDurationLimit { .. }))
        );

        // Keystroke: control 20 ms p95 -> max(10%=2ms, floor 5ms) = 5ms.
        let mut key = passing_campaign();
        modify_layout(&mut key, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::R {
                    run.guests[0].keystroke_p95_ms = 20;
                } else if run.variant == Variant::E {
                    run.guests[0].keystroke_p95_ms = 25;
                }
            }
        });
        assert_eq!(score_comparison(&key).verdict, ScoreVerdict::Pass);
        modify_layout(&mut key, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::E {
                    run.guests[0].keystroke_p95_ms = 26;
                }
            }
        });
        assert!(
            score_comparison(&key).layouts[0]
                .reasons
                .iter()
                .any(|r| matches!(r, ComparisonReason::KeystrokeP95Limit { .. }))
        );

        // Command start: control 100 ms p95 -> max(10%=10ms, floor25ms)=25ms.
        let mut cmd = passing_campaign();
        modify_layout(&mut cmd, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::R {
                    run.guests[0].command_start_p95_ms = 100;
                } else if run.variant == Variant::E {
                    run.guests[0].command_start_p95_ms = 125;
                }
            }
        });
        assert_eq!(score_comparison(&cmd).verdict, ScoreVerdict::Pass);
        modify_layout(&mut cmd, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::E {
                    run.guests[0].command_start_p95_ms = 126;
                }
            }
        });
        assert!(
            score_comparison(&cmd).layouts[0]
                .reasons
                .iter()
                .any(|r| matches!(r, ComparisonReason::CommandStartP95Limit { .. }))
        );

        // Hard failures override passing medians.
        let mut loss = passing_campaign();
        modify_layout(&mut loss, |l| {
            l.runs[0].guests[0].lost_probe = true;
        });
        assert_eq!(score_comparison(&loss).verdict, ScoreVerdict::Fail);
        let mut kill = passing_campaign();
        kill.layouts[0].runs[0].guests[0].killed = true;
        assert_eq!(score_comparison(&kill).verdict, ScoreVerdict::Fail);
        let mut hang = passing_campaign();
        hang.layouts[0].runs[0].guests[0].hung = true;
        assert_eq!(score_comparison(&hang).verdict, ScoreVerdict::Fail);
        let mut key_slow = passing_campaign();
        key_slow.layouts[0].runs[0].guests[0].keystroke_max_ms = 1001;
        assert_eq!(score_comparison(&key_slow).verdict, ScoreVerdict::Fail);
        let mut cmd_slow = passing_campaign();
        cmd_slow.layouts[0].runs[0].guests[0].command_start_max_ms = 2001;
        assert_eq!(score_comparison(&cmd_slow).verdict, ScoreVerdict::Fail);
        let mut recovery = passing_campaign();
        recovery.layouts[0].runs[0].guests[0].restored_capacity_within_60s = false;
        assert_eq!(score_comparison(&recovery).verdict, ScoreVerdict::Fail);
        let mut safety = passing_campaign();
        safety.layouts[0].runs[0].evidence.safety_stop = true;
        assert_eq!(score_comparison(&safety).verdict, ScoreVerdict::Fail);
    }

    #[test]
    fn comparison_order_telemetry_activation_and_quiet_reference_invalidation() {
        // Missing/duplicate order and wrong round grid.
        let mut order = passing_campaign();
        modify_layout(&mut order, |l| {
            for run in &mut l.runs {
                if run.round == 2 {
                    run.order = Order::Rde; // duplicate round 1's order
                }
            }
        });
        assert_ne!(score_comparison(&order).verdict, ScoreVerdict::Pass);

        let mut rounds = passing_campaign();
        modify_layout(&mut rounds, |l| {
            l.runs.pop();
        });
        assert_eq!(score_comparison(&rounds).verdict, ScoreVerdict::Fail);

        let mut telemetry = passing_campaign();
        telemetry.layouts[0].runs[0].evidence.telemetry_valid = false;
        assert_eq!(
            score_comparison(&telemetry).verdict,
            ScoreVerdict::Inconclusive
        );

        let mut mismatch = passing_campaign();
        mismatch.layouts[0].runs[0].evidence.matched_inputs = false;
        assert_eq!(
            score_comparison(&mismatch).verdict,
            ScoreVerdict::Inconclusive
        );

        let mut interference = passing_campaign();
        interference.layouts[0].runs[0]
            .evidence
            .material_interference = true;
        assert_eq!(
            score_comparison(&interference).verdict,
            ScoreVerdict::Inconclusive
        );

        // Quiet reference: control never reached 256 MiB swap-out / 10 intervals.
        let mut quiet = passing_campaign();
        modify_layout(&mut quiet, |l| {
            for run in &mut l.runs {
                if run.variant == Variant::R {
                    run.evidence.swap_out_after_cache_bytes = 255 * MIB;
                }
            }
        });
        assert_eq!(score_comparison(&quiet).verdict, ScoreVerdict::Inconclusive);

        // Enabled run without a completed increase/recovery/reuse is
        // inconclusive, not a pass.
        let mut no_activation = passing_campaign();
        modify_layout(&mut no_activation, |l| {
            l.runs
                .iter_mut()
                .find(|r| r.variant == Variant::E)
                .unwrap()
                .evidence
                .completed_increase = false;
        });
        assert_eq!(
            score_comparison(&no_activation).verdict,
            ScoreVerdict::Inconclusive
        );
        let mut no_reuse = passing_campaign();
        modify_layout(&mut no_reuse, |l| {
            l.runs
                .iter_mut()
                .find(|r| r.variant == Variant::E)
                .unwrap()
                .evidence
                .direct_reuse_verified = false;
        });
        assert_eq!(
            score_comparison(&no_reuse).verdict,
            ScoreVerdict::Inconclusive
        );

        // Two-guest layout must have two guests in every run.
        let mut guests = passing_campaign();
        for layout in &mut guests.layouts {
            if layout.layout == Layout::TwoGuest {
                layout.runs[0].guests.pop();
            }
        }
        assert_ne!(score_comparison(&guests).verdict, ScoreVerdict::Pass);
    }

    #[test]
    fn comparison_noise_uses_largest_mad_across_r_d_and_e_for_both_controls() {
        // Six matched rounds: R and E each have MAD 2 MiB, E saves 1000 MiB
        // (26.3%) against R. D has median 5000 MiB and MAD 501 MiB, so D's
        // noise threshold is 1002 MiB while E still saves 2200 MiB (44%)
        // against D. Old scoring excluded D's MAD from the E-vs-R check and
        // passed; the contract requires both checks to use max(MAD_R, MAD_D,
        // MAD_E) and therefore rejects the E-vs-R comparison.
        let mut campaign = passing_campaign();
        modify_layout(&mut campaign, |layout| {
            let r_vals = [3795, 3798, 3800, 3800, 3802, 3805];
            let e_vals = [2795, 2798, 2800, 2800, 2802, 2805];
            let d_vals = [4499, 4499, 4499, 5501, 5501, 5501];
            for run in &mut layout.runs {
                let index = (run.round - 1) as usize;
                let swap_out = match run.variant {
                    Variant::R => r_vals[index],
                    Variant::D => d_vals[index],
                    Variant::E => e_vals[index],
                };
                run.host_swap_out_bytes = swap_out * MIB;
                run.host_swap_in_bytes = 100 * MIB;
            }
        });
        let verdict = score_comparison(&campaign);
        assert_eq!(verdict.layouts[0].verdict, ScoreVerdict::Fail);
        assert!(
            verdict.layouts[0].reasons.iter().any(|r| matches!(
                r,
                ComparisonReason::SwapOutNoise {
                    control: Variant::R
                }
            )),
            "reasons: {:?}",
            verdict.layouts[0].reasons
        );
        assert!(!verdict.layouts[0].reasons.iter().any(|r| matches!(
            r,
            ComparisonReason::SwapOutNoise {
                control: Variant::D
            }
        )));
        // The untouched two-guest layout still passes.
        assert_eq!(verdict.layouts[1].verdict, ScoreVerdict::Pass);
    }

    #[test]
    fn comparison_rejects_duplicate_guest_ids_and_changed_ids_across_rounds() {
        // Duplicate guest identifiers inside a two-guest run.
        let mut duplicate = passing_campaign();
        for layout in &mut duplicate.layouts {
            if layout.layout == Layout::TwoGuest {
                layout.runs[0].guests[1].guest_id = layout.runs[0].guests[0].guest_id.clone();
            }
        }
        let verdict = score_comparison(&duplicate);
        assert_eq!(verdict.verdict, ScoreVerdict::Fail);
        let two = verdict
            .layouts
            .iter()
            .find(|l| l.layout == Layout::TwoGuest)
            .unwrap();
        assert!(
            two.reasons
                .iter()
                .any(|r| matches!(r, ComparisonReason::DuplicateGuestId { .. })),
            "reasons: {:?}",
            two.reasons
        );

        // Renamed guest identifiers in a later round must be a validation
        // failure, not a panic from the per-guest metric join.
        let mut changed = passing_campaign();
        for layout in &mut changed.layouts {
            for run in &mut layout.runs {
                if run.round == 6 {
                    for (index, guest) in run.guests.iter_mut().enumerate() {
                        guest.guest_id = format!("round6-g{index}");
                    }
                }
            }
        }
        let verdict = score_comparison(&changed);
        assert_eq!(verdict.verdict, ScoreVerdict::Fail);
        assert!(
            verdict.layouts[0]
                .reasons
                .iter()
                .any(|r| matches!(r, ComparisonReason::GuestSetMismatch { round: 6 })),
            "reasons: {:?}",
            verdict.layouts[0].reasons
        );
    }
}
