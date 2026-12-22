//! Host-side memory-pressure reclaim of guest memory.
//!
//! Guest RAM is one anonymous mapping, fixed for the life of the VM, and
//! libkrun's balloon only returns pages the guest has already freed: on Linux it
//! has no inflate path, so the host cannot ask a guest to give memory back. A
//! guest that is idle but still holding a page cache - the image's `/nix` store,
//! files read over virtiofs - therefore keeps that RAM out of the host's reach
//! at exactly the moment the host starts swapping.
//!
//! What returns those pages is the guest freeing them. This module watches the
//! host's own pressure and, when it is real, asks the guest to release its clean
//! page cache over the exec control channel (`Frame::ReclaimMemory`); the freed
//! pages come back to the host through the balloon's free-page reporting, which
//! `madvise(MADV_DONTNEED)`s them.
//!
//! Three rules keep the release proportionate, because a watcher that drops the
//! guest's whole cache once per second is a page-cache treadmill that makes the
//! pressure it is trying to relieve worse:
//!
//! - **A deficit, not a feeling.** A host-pressure trigger says the host is
//!   short, but the amount to give back is `reserve - MemAvailable`. A stalling
//!   host with memory in hand releases nothing, so a second cang task on the
//!   same host does nothing after the first one helped. A host that is actually
//!   swapping out pages, or this guest's own swapped-out pages or cgroup
//!   pressure, proves the shortage on its own: `MemAvailable` can still count
//!   reclaimable page cache while the host swaps anonymous guest RAM.
//! - **cang's own cache first.** The rootfs and `/nix` lower images are read
//!   through the host page cache, and they are the same bytes the guest is
//!   already caching. They are dropped with `posix_fadvise(DONTNEED)` before the
//!   guest is asked for anything, which returns memory with no guest-side risk
//!   at all.
//! - **A rolling budget.** A host that is structurally over-committed keeps the
//!   deficit forever; once this launch has given back half of its guest RAM
//!   inside one window, it stops and says so, instead of stripping the guest
//!   every cooldown.
//!
//! Attribution comes from the worker's own process tree rather than the whole
//! host: `/proc/<pid>/smaps_rollup` says how much of this guest the host has
//! swapped out, so a host whose pressure comes from another tenant does not read
//! as this task's problem. Where the launch got a cgroup (`worker_cgroup`), that
//! cgroup's own `memory.pressure` is the signal instead.
//!
//! `CANG_MEMORY_RECLAIM=0` turns the watcher off;
//! `CANG_MEMORY_RECLAIM_IMAGES=0` keeps the guest half and leaves cang's own
//! page cache alone.

use crate::runtime::session::balloon::runtime::{AutoTarget, AutoTickInput, AutoWatcher};
use anyhow::{Context, Result, anyhow, bail};
use cang_exec_protocol::{Frame, PROTOCOL_VERSION, read_frame, write_frame};
use std::fs;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const PSI_MEMORY_PATH: &str = "/proc/pressure/memory";
const VMSTAT_PATH: &str = "/proc/vmstat";
const MEMINFO_PATH: &str = "/proc/meminfo";

/// Opt-out switch, resolved once per launch.
const ENABLE_ENV: &str = "CANG_MEMORY_RECLAIM";
/// Overrides for the trigger thresholds, for a host whose pressure profile
/// differs from the default, and for exercising the release path on a host under
/// no pressure at all.
const PSI_FULL_ENV: &str = "CANG_MEMORY_RECLAIM_PSI_FULL";
const SWAP_OUT_ENV: &str = "CANG_MEMORY_RECLAIM_SWAP_OUT";
const WORKER_SWAP_ENV: &str = "CANG_MEMORY_RECLAIM_WORKER_SWAP";
/// The free memory the host wants to keep, in MiB, overriding the computed
/// reserve. Setting it above `MemAvailable` is how an arm forces a deficit on a
/// host that has plenty of memory.
const RESERVE_ENV: &str = "CANG_MEMORY_RECLAIM_RESERVE_MIB";
/// Keeps cang's own image page cache out of the release when set to zero.
const IMAGES_ENV: &str = "CANG_MEMORY_RECLAIM_IMAGES";

/// Cadence of the host pressure samples.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
/// How often the watcher checks whether it should stop, so a task exit does not
/// wait for a whole sample interval.
const STOP_CHECK_INTERVAL: Duration = Duration::from_millis(100);
/// `full avg10` at which the host is stalling on memory rather than merely
/// holding little of it.
const DEFAULT_PSI_FULL_PERCENT: f64 = 1.0;
/// Swap-out rate that counts as the host starting to swap, in 4 KiB pages per
/// second (a quarter of a megabyte per second).
const DEFAULT_SWAP_OUT_PAGES_PER_SECOND: f64 = 64.0;
/// Swap-out rate of *this guest's* own pages that counts as the guest being the
/// host's victim, in KiB per second.
const DEFAULT_WORKER_SWAP_KIB_PER_SECOND: f64 = 1024.0;
/// Minimum time between two releases, so lasting pressure costs the guest its
/// cache once per window rather than once per sample.
const RECLAIM_COOLDOWN: Duration = Duration::from_secs(30);
/// Below this the release is not worth the guest's cache: the host has a reserve
/// in hand and a partial release would only churn.
const MIN_DEFICIT_BYTES: u64 = 64 * 1024 * 1024;
/// The reserve the host wants left free, as a share of `MemTotal` when the
/// arithmetic in [`reserve_bytes`] has to guess.
const DEFAULT_RESERVE_PERCENT: u64 = 5;
/// Floor on the reserve, so a small host still keeps something in hand.
const MIN_RESERVE_BYTES: u64 = 512 * 1024 * 1024;
/// How much of its guest RAM one launch may give back inside one window before
/// it stops and reports the host as structurally over-committed.
const RELEASE_WINDOW: Duration = Duration::from_secs(600);
/// Bound on the exchange with the guest: a wedged guest must not wedge the
/// watcher thread.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounds the process-tree walk: the worker, its sandboxed child, and anything
/// either of them forked. Anything deeper is not the guest's RAM mapping.
const MAX_TREE_PIDS: usize = 32;

/// One second of host pressure and host memory.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct HostSample {
    full_avg10_percent: f64,
    swap_out_pages_per_second: f64,
    mem_total_kib: u64,
    mem_available_kib: u64,
    mem_free_kib: u64,
}

/// How much of this guest the host has swapped out, and how much it holds
/// resident.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct WorkerSample {
    swap_kib: u64,
    pss_kib: u64,
    swap_kib_per_second: f64,
}

/// The resolved thresholds: two for the host, one for the guest, one for the
/// reserve.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Thresholds {
    psi_full_percent: f64,
    swap_out_pages_per_second: f64,
    worker_swap_kib_per_second: f64,
    reserve_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReclaimTrigger {
    /// The host is stalling on memory rather than merely holding little of it.
    HostPressure,
    /// The host has started swapping.
    HostSwapOut,
    /// This guest's own pages are the ones being swapped.
    GuestSwapOut,
    /// This guest's own cgroup reports pressure.
    GuestPressure,
}

impl ReclaimTrigger {
    /// Whether this trigger already proves memory is being taken from the host
    /// or this guest, so the host-wide reserve cannot suppress the release.
    fn proves_shortage(self) -> bool {
        match self {
            // A stalling host may simply have its reserve in hand.
            Self::HostPressure => false,
            // Swapping out any page, swapping this guest's pages, or stalling
            // this guest's cgroup is direct evidence that the reserve is not
            // protecting the wrong side.
            Self::HostSwapOut | Self::GuestSwapOut | Self::GuestPressure => true,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::HostPressure => "memory-pressure",
            Self::HostSwapOut => "swap-out",
            Self::GuestSwapOut => "guest-swap-out",
            Self::GuestPressure => "guest-pressure",
        }
    }
}

/// What a release gave back, so the log says what it bought.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ReleaseReport {
    image_files: usize,
    image_failures: usize,
    image_freed_kib: u64,
    guest_freed_kib: u64,
    deficit_before_kib: u64,
    deficit_after_kib: u64,
    host_available_delta_kib: i64,
    worker_swap_delta_kib: i64,
    guest_replied: bool,
}

/// The watcher's handle: dropping it stops the thread and waits for it.
///
/// It lives in the helper, which outlives the launcher for a detached task, so a
/// task left running for `cang attach` keeps releasing guest memory.
pub(crate) struct MemoryReclaimGuard {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// What the watcher is given: where the guest is, what to watch, and what to
/// drop.
#[derive(Debug)]
pub(crate) struct ReclaimTargets<'a> {
    /// The guest's exec control socket, when the launch has one.
    pub(crate) exec_socket: Option<&'a Path>,
    /// The worker's pid, whose tree holds the guest's RAM mapping.
    pub(crate) worker_pid: Option<libc::pid_t>,
    /// cang's own images, whose page cache is dropped before the guest is asked.
    pub(crate) images: &'a [PathBuf],
    /// The worker's cgroup, when the host has a delegated tree for it.
    pub(crate) cgroup_pressure: Option<PathBuf>,
    /// The guest's RAM, which bounds what one release may ask for.
    pub(crate) guest_ram_bytes: u64,
    /// Opt-in automatic balloon inflation state and descriptors.
    pub(crate) balloon: Option<AutoTarget>,
}

impl MemoryReclaimGuard {
    /// Starts watching, or returns `None` when the watcher is switched off or
    /// the launch has nothing to reclaim from: no exec channel to ask the guest
    /// through and no cang image page cache to drop.
    ///
    /// A watcher that cannot be started is never fatal: it is an optimisation
    /// for the host's memory, not part of the boot contract.
    pub(crate) fn start(targets: ReclaimTargets<'_>) -> Option<Self> {
        if !enabled_from_env(ENABLE_ENV) {
            tracing::debug!("host memory reclaim disabled by {ENABLE_ENV}");
            return None;
        }
        let socket = targets.exec_socket.map(Path::to_path_buf);
        let images = if enabled_from_env(IMAGES_ENV) {
            targets.images.to_vec()
        } else {
            Vec::new()
        };
        if socket.is_none() && images.is_empty() {
            tracing::debug!("host memory reclaim has nothing to release");
            return None;
        }
        let thresholds = resolve_thresholds(
            std::env::var(PSI_FULL_ENV).ok().as_deref(),
            std::env::var(SWAP_OUT_ENV).ok().as_deref(),
            std::env::var(WORKER_SWAP_ENV).ok().as_deref(),
            std::env::var(RESERVE_ENV).ok().as_deref(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let balloon = targets
            .balloon
            .map(|target| AutoWatcher::new(target, targets.worker_pid));
        let mut watch = Watch {
            socket,
            images,
            worker_pid: targets.worker_pid,
            cgroup_pressure: targets.cgroup_pressure,
            guest_ram_bytes: targets.guest_ram_bytes,
            thresholds,
            cooldown: staggered_cooldown(targets.worker_pid),
            balloon,
        };
        let spawned = thread::Builder::new()
            .name("cang-memory-reclaim".to_owned())
            .spawn(move || watch.run(thread_stop));
        match spawned {
            Ok(thread) => Some(Self {
                stop,
                thread: Some(thread),
            }),
            Err(err) => {
                tracing::warn!("host memory reclaim watcher could not start: {err}");
                None
            }
        }
    }
}

impl Drop for MemoryReclaimGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One launch's watcher.
struct Watch {
    socket: Option<PathBuf>,
    images: Vec<PathBuf>,
    worker_pid: Option<libc::pid_t>,
    cgroup_pressure: Option<PathBuf>,
    guest_ram_bytes: u64,
    thresholds: Thresholds,
    cooldown: Duration,
    balloon: Option<AutoWatcher>,
}

impl Watch {
    fn run(&mut self, stop: Arc<AtomicBool>) {
        tracing::debug!(
            psi_full_percent = self.thresholds.psi_full_percent,
            swap_out_pages_per_second = self.thresholds.swap_out_pages_per_second,
            worker_swap_kib_per_second = self.thresholds.worker_swap_kib_per_second,
            reserve_bytes = self.thresholds.reserve_bytes,
            cooldown_secs = self.cooldown.as_secs(),
            "host memory reclaim thresholds resolved"
        );
        let mut host_reader = HostPressureReader::new();
        let mut guest_reader = WorkerPressureReader::new();
        let mut budget = ReleaseBudget::new(RELEASE_WINDOW);
        let mut last_reclaim: Option<Instant> = None;
        loop {
            let interval = self
                .balloon
                .as_ref()
                .and_then(|balloon| balloon.diagnostic_tick_interval())
                .unwrap_or(SAMPLE_INTERVAL);
            if wait_for_sample(&stop, interval) {
                break;
            }
            let host = match host_reader.sample() {
                Ok(sample) => sample,
                Err(err) => {
                    tracing::debug!("host memory pressure could not be read: {err:#}");
                    if let Some(balloon) = &mut self.balloon {
                        balloon.on_tick(
                            &AutoTickInput {
                                mem_total_kib: 0,
                                mem_available_kib: 0,
                                psi_full_avg10_percent: 0.0,
                                cgroup_pressure: self.cgroup_pressure.clone(),
                                cache_attempted: false,
                                cache_replied: false,
                            },
                            crate::runtime::session::balloon::runtime::monotonic_ms(),
                        );
                    }
                    continue;
                }
            };
            let worker = guest_reader.sample(self.worker_pid);
            let cgroup_full = self
                .cgroup_pressure
                .as_deref()
                .and_then(read_cgroup_full_avg10);
            let triggers = triggers_for(&host, &worker, cgroup_full, &self.thresholds);
            // A cooldown suppresses duplicate reclaims inside one pressure
            // episode. Once the episode ends, the next episode needs a fresh
            // guest cache reply, so it must not inherit the old cooldown.
            last_reclaim = cooldown_after_sample(last_reclaim, !triggers.is_empty());
            let reserve = self
                .thresholds
                .reserve_bytes
                .unwrap_or_else(|| reserve_bytes(host.mem_total_kib, None));
            let deficit = host_deficit_bytes(host.mem_available_kib, reserve);
            if let Some(balloon) = &mut self.balloon {
                let now_ms = crate::runtime::session::balloon::runtime::monotonic_ms();
                balloon.on_tick(
                    &AutoTickInput {
                        mem_total_kib: host.mem_total_kib,
                        mem_available_kib: host.mem_available_kib,
                        psi_full_avg10_percent: host.full_avg10_percent,
                        cgroup_pressure: self.cgroup_pressure.clone(),
                        cache_attempted: false,
                        cache_replied: false,
                    },
                    now_ms,
                );
            }
            let mut cache_attempted = false;
            let mut cache_replied = false;
            if !triggers.is_empty()
                && reclaim_due(last_reclaim.map(|at| at.elapsed()), self.cooldown)
            {
                if !release_needed(&triggers, deficit) {
                    tracing::debug!(
                        triggers = ?trigger_names(&triggers),
                        mem_available_kib = host.mem_available_kib,
                        reserve_kib = reserve / 1024,
                        "host memory reclaim skipped: the host has its reserve in hand"
                    );
                } else {
                    cache_attempted = true;
                    let report = self.release(&triggers, &host, &worker, deficit, &mut budget);
                    cache_replied = report.guest_replied;
                    last_reclaim = Some(Instant::now());
                    tracing::info!(
                        triggers = ?trigger_names(&triggers),
                        full_avg10_percent = host.full_avg10_percent,
                        swap_out_pages_per_second = host.swap_out_pages_per_second,
                        worker_swap_kib = worker.swap_kib,
                        worker_pss_kib = worker.pss_kib,
                        deficit_before_kib = report.deficit_before_kib,
                        deficit_after_kib = report.deficit_after_kib,
                        image_files = report.image_files,
                        image_failures = report.image_failures,
                        image_freed_kib = report.image_freed_kib,
                        guest_freed_kib = report.guest_freed_kib,
                        host_available_delta_kib = report.host_available_delta_kib,
                        worker_swap_delta_kib = report.worker_swap_delta_kib,
                        "host memory pressure: released guest and image page cache"
                    );
                }
            }
            if (cache_attempted || cache_replied)
                && let Some(balloon) = &mut self.balloon
            {
                balloon.note_cache_result(
                    cache_attempted,
                    cache_replied,
                    crate::runtime::session::balloon::runtime::monotonic_ms(),
                );
            }
        }
    }

    /// Drops cang's own page cache, then asks the guest for whatever the host is
    /// still short of.
    fn release(
        &self,
        triggers: &[ReclaimTrigger],
        host: &HostSample,
        worker: &WorkerSample,
        deficit_before: u64,
        budget: &mut ReleaseBudget,
    ) -> ReleaseReport {
        let mut report = ReleaseReport {
            deficit_before_kib: deficit_before / 1024,
            ..ReleaseReport::default()
        };
        let dropped = drop_cached_pages(&self.images);
        report.image_files = dropped.files;
        report.image_failures = dropped.failures;
        if dropped.files > 0 {
            report.image_freed_kib = read_meminfo_kib()
                .map(|now| now.mem_free_kib.saturating_sub(host.mem_free_kib))
                .unwrap_or(0);
        }

        let reserve = self
            .thresholds
            .reserve_bytes
            .unwrap_or_else(|| reserve_bytes(host.mem_total_kib, None));
        let deficit = read_meminfo_kib()
            .map(|now| host_deficit_bytes(now.mem_available_kib, reserve))
            .unwrap_or(deficit_before);
        if !release_needed(triggers, deficit) {
            report.deficit_after_kib = deficit / 1024;
            return report;
        }
        if !budget.allows(Instant::now(), self.guest_ram_bytes) {
            tracing::warn!(
                triggers = ?trigger_names(triggers),
                deficit_kib = deficit / 1024,
                window_secs = budget.window().as_secs(),
                "host memory reclaim paused: this launch has already given back its share of \
                 guest RAM in this window, so the host is short of memory for reasons the guest \
                 cannot fix; the launch's `--mem` is larger than the host can back"
            );
            report.deficit_after_kib = deficit / 1024;
            return report;
        }
        let Some(socket) = self.socket.as_deref() else {
            report.deficit_after_kib = deficit / 1024;
            return report;
        };
        let before = read_meminfo_kib().ok();
        let worker_before = *worker;
        match request_guest_reclaim(socket) {
            Ok(freed_kib) => {
                report.guest_replied = true;
                report.guest_freed_kib = freed_kib;
                budget.record(Instant::now(), freed_kib.saturating_mul(1024));
            }
            Err(err) => {
                tracing::warn!(
                    triggers = ?trigger_names(triggers),
                    "host memory pressure reclaim failed: {err:#}"
                );
            }
        }
        let after = read_meminfo_kib().ok();
        if let (Some(before), Some(after)) = (before, after) {
            report.deficit_after_kib = host_deficit_bytes(after.mem_available_kib, reserve) / 1024;
            report.host_available_delta_kib =
                after.mem_available_kib as i64 - before.mem_available_kib as i64;
            report.worker_swap_delta_kib =
                self.worker_sample().swap_kib as i64 - worker_before.swap_kib as i64;
        }
        report
    }

    fn worker_sample(&self) -> WorkerSample {
        self.worker_pid
            .map(|pid| sample_process_tree(pid).unwrap_or_default())
            .unwrap_or_default()
    }
}

/// What the host still needs, given what it has.
fn host_deficit_bytes(mem_available_kib: u64, reserve_bytes: u64) -> u64 {
    reserve_bytes.saturating_sub(mem_available_kib.saturating_mul(1024))
}

/// The reserve a host wants free: 5 % of its RAM, floored, or the override.
fn reserve_bytes(mem_total_kib: u64, override_mib: Option<u64>) -> u64 {
    if let Some(mib) = override_mib {
        return mib.saturating_mul(1024 * 1024);
    }
    let share = mem_total_kib
        .saturating_mul(1024)
        .saturating_mul(DEFAULT_RESERVE_PERCENT)
        / 100;
    share.max(MIN_RESERVE_BYTES)
}

/// Staggers launches: each one's cooldown window opens at a different phase, so
/// several cang tasks on one host do not all release on the same second and then
/// all stay quiet for a whole window.
fn staggered_cooldown(worker_pid: Option<libc::pid_t>) -> Duration {
    let Some(pid) = worker_pid.filter(|pid| *pid > 0) else {
        return RECLAIM_COOLDOWN;
    };
    let span = RECLAIM_COOLDOWN.as_millis() as u64;
    // Knuth's multiplicative hash, so neighbouring pids land far apart.
    let offset = (pid as u64).wrapping_mul(2_654_435_761) % span.max(1);
    RECLAIM_COOLDOWN + Duration::from_millis(offset)
}

fn triggers_for(
    host: &HostSample,
    worker: &WorkerSample,
    cgroup_full_avg10_percent: Option<f64>,
    thresholds: &Thresholds,
) -> Vec<ReclaimTrigger> {
    let mut triggers = Vec::new();
    if host.full_avg10_percent >= thresholds.psi_full_percent {
        triggers.push(ReclaimTrigger::HostPressure);
    }
    if host.swap_out_pages_per_second >= thresholds.swap_out_pages_per_second {
        triggers.push(ReclaimTrigger::HostSwapOut);
    }
    if worker.swap_kib_per_second >= thresholds.worker_swap_kib_per_second {
        triggers.push(ReclaimTrigger::GuestSwapOut);
    }
    if cgroup_full_avg10_percent.is_some_and(|percent| percent >= thresholds.psi_full_percent) {
        triggers.push(ReclaimTrigger::GuestPressure);
    }
    triggers
}

fn trigger_names(triggers: &[ReclaimTrigger]) -> Vec<&'static str> {
    triggers.iter().map(|trigger| trigger.as_str()).collect()
}

/// Whether the host is short enough to justify a release. A host-wide deficit
/// is needed only for a pressure-only trigger; a trigger that proves pages are
/// already being swapped or the guest's cgroup is stalling releases by itself.
fn release_needed(triggers: &[ReclaimTrigger], deficit_bytes: u64) -> bool {
    deficit_bytes >= MIN_DEFICIT_BYTES || triggers.iter().any(|trigger| trigger.proves_shortage())
}

fn resolve_thresholds(
    psi_full: Option<&str>,
    swap_out: Option<&str>,
    worker_swap: Option<&str>,
    reserve_mib: Option<&str>,
) -> Thresholds {
    Thresholds {
        psi_full_percent: parse_threshold(psi_full, DEFAULT_PSI_FULL_PERCENT),
        swap_out_pages_per_second: parse_threshold(swap_out, DEFAULT_SWAP_OUT_PAGES_PER_SECOND),
        worker_swap_kib_per_second: parse_threshold(
            worker_swap,
            DEFAULT_WORKER_SWAP_KIB_PER_SECOND,
        ),
        reserve_bytes: parse_reserve_bytes(reserve_mib),
    }
}

/// A reserve override is a whole number of MiB, taken as given: a value above
/// the host's `MemAvailable` is how an arm forces a deficit. Anything that is not
/// a number leaves the computed reserve in place.
fn parse_reserve_bytes(value: Option<&str>) -> Option<u64> {
    let mib = value.map(str::trim)?.parse::<u64>().ok()?;
    Some(mib.saturating_mul(1024 * 1024))
}

/// A threshold is a plain non-negative number; anything else keeps the default
/// rather than guessing, the same way the filesystem knobs resolve.
fn parse_threshold(value: Option<&str>, default: f64) -> f64 {
    match value
        .map(str::trim)
        .and_then(|value| value.parse::<f64>().ok())
    {
        Some(parsed) if parsed >= 0.0 && parsed.is_finite() => parsed,
        _ => default,
    }
}

fn reclaim_due(elapsed_since_reclaim: Option<Duration>, cooldown: Duration) -> bool {
    match elapsed_since_reclaim {
        Some(elapsed) => elapsed >= cooldown,
        None => true,
    }
}

fn cooldown_after_sample(last_reclaim: Option<Instant>, pressure_active: bool) -> Option<Instant> {
    if pressure_active { last_reclaim } else { None }
}

fn enabled_from_env(name: &str) -> bool {
    match std::env::var(name) {
        Ok(value) => enabled_from_value(Some(&value)),
        Err(_) => enabled_from_value(None),
    }
}

fn enabled_from_value(value: Option<&str>) -> bool {
    match value {
        Some(value) => !matches!(value.trim(), "0" | "false" | "no" | "off"),
        None => true,
    }
}

/// Holds the last swap-out counter so a sample can report a rate.
struct HostPressureReader {
    last_swap_out: Option<(u64, Instant)>,
}

impl HostPressureReader {
    fn new() -> Self {
        Self {
            last_swap_out: None,
        }
    }

    fn sample(&mut self) -> Result<HostSample> {
        let meminfo = read_meminfo_kib()?;
        let full_avg10_percent = read_psi_full_avg10(&read_to_string(PSI_MEMORY_PATH)?)
            .with_context(|| format!("failed to parse {PSI_MEMORY_PATH}"))?;
        let swap_out = read_pswpout(&read_to_string(VMSTAT_PATH)?)
            .with_context(|| format!("failed to parse {VMSTAT_PATH}"))?;
        let now = Instant::now();
        let swap_out_pages_per_second = match self.last_swap_out {
            Some((previous, at)) => rate_per_second(swap_out, previous, now, at),
            None => 0.0,
        };
        self.last_swap_out = Some((swap_out, now));
        Ok(HostSample {
            full_avg10_percent,
            swap_out_pages_per_second,
            ..meminfo
        })
    }
}

/// Turns the worker's cumulative swap into a rate.
struct WorkerPressureReader {
    last_swap: Option<(u64, Instant)>,
}

impl WorkerPressureReader {
    fn new() -> Self {
        Self { last_swap: None }
    }

    /// Samples the worker's tree, turning the cumulative swap counter into a
    /// rate. An unsampleable tree reads as a guest with nothing swapped.
    fn sample(&mut self, worker_pid: Option<libc::pid_t>) -> WorkerSample {
        let Some(pid) = worker_pid else {
            return WorkerSample::default();
        };
        match sample_process_tree(pid) {
            Ok(sample) => self.rate(sample),
            Err(err) => {
                tracing::debug!("guest memory could not be sampled: {err:#}");
                WorkerSample::default()
            }
        }
    }

    fn rate(&mut self, mut sample: WorkerSample) -> WorkerSample {
        let now = Instant::now();
        sample.swap_kib_per_second = match self.last_swap {
            Some((previous, at)) => rate_per_second(sample.swap_kib, previous, now, at),
            None => 0.0,
        };
        self.last_swap = Some((sample.swap_kib, now));
        sample
    }
}

/// The worker cgroup's own pressure, where the launch got one.
///
/// This is the signal a shared host cannot give: it is this guest's stalls, not
/// every task's on the machine.
fn read_cgroup_full_avg10(path: &Path) -> Option<f64> {
    let text = fs::read_to_string(path).ok()?;
    read_psi_full_avg10(&text).ok()
}

fn rate_per_second(current: u64, previous: u64, now: Instant, then: Instant) -> f64 {
    let elapsed = now.saturating_duration_since(then).as_secs_f64();
    if elapsed <= 0.0 {
        return 0.0;
    }
    current.saturating_sub(previous) as f64 / elapsed
}

fn read_to_string(path: &str) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("failed to read {path}"))
}

/// Reads `full avg10` from a PSI file, in percent.
fn read_psi_full_avg10(psi: &str) -> Result<f64> {
    let line = psi
        .lines()
        .find(|line| line.starts_with("full "))
        .ok_or_else(|| anyhow!("no full line"))?;
    let value = line
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))
        .ok_or_else(|| anyhow!("full line has no avg10"))?;
    value
        .parse::<f64>()
        .with_context(|| format!("avg10 '{value}' is not a number"))
}

/// Reads the cumulative swap-out page counter from `/proc/vmstat`.
fn read_pswpout(vmstat: &str) -> Result<u64> {
    read_kib_or_counter(vmstat, "pswpout")
}

/// The second field of the line that starts with `field`, in whatever unit the
/// file uses: `/proc/vmstat` counts pages, `smaps_rollup` reports KiB.
fn read_kib_or_counter(text: &str, field: &str) -> Result<u64> {
    let prefix = format!("{field} ");
    let line = text
        .lines()
        .find(|line| line.starts_with(&prefix) || line.trim_start().starts_with(&prefix))
        .ok_or_else(|| anyhow!("no {field} line"))?;
    let value = line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("{field} line has no value"))?;
    value
        .parse::<u64>()
        .with_context(|| format!("{field} '{value}' is not a number"))
}

/// The host's memory, in KiB, as `/proc/meminfo` reports it.
fn read_meminfo_kib() -> Result<HostSample> {
    parse_meminfo(&read_to_string(MEMINFO_PATH)?)
        .with_context(|| format!("failed to parse {MEMINFO_PATH}"))
}

fn parse_meminfo(meminfo: &str) -> Result<HostSample> {
    Ok(HostSample {
        mem_total_kib: read_u64_field(meminfo, "MemTotal:")?,
        mem_available_kib: read_u64_field(meminfo, "MemAvailable:")?,
        mem_free_kib: read_u64_field(meminfo, "MemFree:")?,
        ..HostSample::default()
    })
}

/// A `field: 12345 kB` line - the shape `/proc/meminfo` and `smaps_rollup` both
/// use - as the number it reports.
fn read_u64_field(text: &str, field: &str) -> Result<u64> {
    let line = text
        .lines()
        .find(|line| line.starts_with(field))
        .ok_or_else(|| anyhow!("no {field} line"))?;
    let value = line
        .trim_start_matches(field)
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow!("{field} line has no value"))?;
    value
        .parse::<u64>()
        .with_context(|| format!("{field} '{value}' is not a number"))
}

/// Sums the guest's swapped-out and resident pages over the worker's process
/// tree: guest RAM is mapped by the sandboxed child, not by the worker itself.
///
/// A `smaps_rollup` this process may not read - the sandboxed child can be
/// non-dumpable - is skipped rather than guessed at, and said so once: the
/// attribution then degrades to the host-wide triggers, which still work.
fn sample_process_tree(root_pid: libc::pid_t) -> Result<WorkerSample> {
    let mut pending = vec![root_pid];
    let mut seen = Vec::new();
    let mut sample = WorkerSample::default();
    while let Some(pid) = pending.pop() {
        if seen.len() >= MAX_TREE_PIDS || seen.contains(&pid) {
            continue;
        }
        seen.push(pid);
        let rollup_path = Path::new("/proc")
            .join(pid.to_string())
            .join("smaps_rollup");
        match fs::read_to_string(&rollup_path) {
            Ok(rollup) => {
                if let Ok(one) = parse_smaps_rollup(&rollup) {
                    sample.swap_kib = sample.swap_kib.saturating_add(one.swap_kib);
                    sample.pss_kib = sample.pss_kib.saturating_add(one.pss_kib);
                }
            }
            Err(err) => note_unreadable_rollup(&rollup_path, &err),
        }
        if let Ok(children) = fs::read_to_string(
            Path::new("/proc")
                .join(pid.to_string())
                .join("task")
                .join(pid.to_string())
                .join("children"),
        ) {
            pending.extend(parse_children(&children));
        }
    }
    Ok(sample)
}

/// Says once, at debug level, that a mapping could not be inspected.
fn note_unreadable_rollup(path: &Path, err: &std::io::Error) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::debug!(
            path = %path.display(),
            "guest memory cannot be sampled: {err}; reclaim attribution falls back to the \
             host-wide pressure signals"
        );
    });
}

/// `/proc/<pid>/task/<tid>/children` is one line of space-separated pids.
fn parse_children(children: &str) -> Vec<libc::pid_t> {
    children
        .split_whitespace()
        .filter_map(|pid| pid.parse::<libc::pid_t>().ok())
        .filter(|pid| *pid > 0)
        .collect()
}

/// The two fields of `smaps_rollup` this module needs.
fn parse_smaps_rollup(rollup: &str) -> Result<WorkerSample> {
    Ok(WorkerSample {
        swap_kib: read_u64_field(rollup, "Swap:")?,
        pss_kib: read_u64_field(rollup, "Pss:")?,
        swap_kib_per_second: 0.0,
    })
}

/// What one pass over cang's own images did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ImageCacheDrop {
    files: usize,
    failures: usize,
}

/// Gives cang's own page cache of the images back to the host.
///
/// The rootfs and `/nix` lower images are read buffered on the host, and they
/// hold the same bytes the guest is also caching. `POSIX_FADV_DONTNEED` drops
/// the clean pages, which returns them to the host with no guest-side risk and
/// no guest cooperation.
fn drop_cached_pages(paths: &[PathBuf]) -> ImageCacheDrop {
    let mut dropped = ImageCacheDrop::default();
    for path in paths {
        match drop_cached_pages_of(path) {
            Ok(()) => dropped.files += 1,
            Err(err) => {
                dropped.failures += 1;
                tracing::debug!(
                    image = %path.display(),
                    "could not drop cang's own page cache of this image: {err:#}"
                );
            }
        }
    }
    dropped
}

fn drop_cached_pages_of(path: &Path) -> Result<()> {
    let file =
        fs::File::open(path).with_context(|| format!("failed to open '{}'", path.display()))?;
    // SAFETY: the descriptor is open for the lifetime of the call, and fadvise
    // with a zero offset and length covers the whole file.
    let rc = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    if rc != 0 {
        bail!(
            "posix_fadvise on '{}' failed: {}",
            path.display(),
            std::io::Error::from_raw_os_error(rc)
        );
    }
    Ok(())
}

/// Caps how much one launch gives back inside one window.
struct ReleaseBudget {
    window: Duration,
    window_start: Instant,
    released_bytes: u64,
}

impl ReleaseBudget {
    fn new(window: Duration) -> Self {
        Self {
            window,
            window_start: Instant::now(),
            released_bytes: 0,
        }
    }

    fn window(&self) -> Duration {
        self.window
    }

    /// Whether this launch may spend more of the guest's memory now.
    ///
    /// Half of guest RAM inside one window is the line: below it the release is
    /// paying what the host asked for, above it the host is short for reasons a
    /// single guest cannot fix.
    fn allows(&mut self, now: Instant, guest_ram_bytes: u64) -> bool {
        if now.saturating_duration_since(self.window_start) >= self.window {
            self.window_start = now;
            self.released_bytes = 0;
        }
        self.released_bytes < guest_ram_bytes / 2
    }

    fn record(&mut self, _now: Instant, released_bytes: u64) {
        self.released_bytes = self.released_bytes.saturating_add(released_bytes);
    }
}

/// Sleeps for one sample interval, returning `true` once the watcher is asked to
/// stop.
fn sample_target_ms(now_ms: u64, interval_ms: u64) -> u64 {
    let interval_ms = interval_ms.max(1);
    let margin = (interval_ms / 10).min(100);
    (now_ms / interval_ms + 1) * interval_ms + margin
}

fn wait_for_sample(stop: &AtomicBool, interval: Duration) -> bool {
    let interval_ms = interval.as_millis().max(1) as u64;
    let now_ms = crate::runtime::session::balloon::runtime::monotonic_ms();
    let target_ms = sample_target_ms(now_ms, interval_ms);
    let deadline = Instant::now() + Duration::from_millis(target_ms.saturating_sub(now_ms));
    loop {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(STOP_CHECK_INTERVAL);
    }
}

/// Asks the guest to release its clean page cache and returns the KiB it freed.
fn request_guest_reclaim(socket: &Path) -> Result<u64> {
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("failed to reach the guest at '{}'", socket.display()))?;
    stream.set_read_timeout(Some(EXCHANGE_TIMEOUT))?;
    stream.set_write_timeout(Some(EXCHANGE_TIMEOUT))?;
    write_frame(
        &mut stream,
        &Frame::Hello {
            version: PROTOCOL_VERSION,
        },
    )?;
    match read_frame(&mut stream)? {
        Some(Frame::Ready) => {}
        Some(Frame::Error(message)) => bail!("guest rejected the reclaim channel: {message}"),
        other => bail!("unexpected reply to the reclaim hello: {other:?}"),
    }
    write_frame(&mut stream, &Frame::ReclaimMemory)?;
    match read_frame(&mut stream)? {
        Some(Frame::ReclaimedMemory { freed_kib }) => Ok(freed_kib),
        Some(Frame::Error(message)) => bail!("{message}"),
        other => bail!("unexpected reply to a memory reclaim: {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(full_avg10_percent: f64, swap_out_pages_per_second: f64) -> HostSample {
        HostSample {
            full_avg10_percent,
            swap_out_pages_per_second,
            mem_total_kib: 16 * 1024 * 1024,
            mem_available_kib: 8 * 1024 * 1024,
            mem_free_kib: 1024 * 1024,
        }
    }

    fn worker(swap_kib_per_second: f64) -> WorkerSample {
        WorkerSample {
            swap_kib: 1024,
            pss_kib: 2 * 1024 * 1024,
            swap_kib_per_second,
        }
    }

    #[test]
    fn parses_the_full_line_of_a_psi_file() {
        let psi = "some avg10=0.00 avg60=0.00 avg300=0.01 total=91\nfull avg10=12.34 avg60=1.20 avg300=0.32 total=7\n";
        assert!((read_psi_full_avg10(psi).unwrap() - 12.34).abs() < 1e-9);
    }

    #[test]
    fn rejects_a_psi_file_without_a_full_line() {
        let err =
            read_psi_full_avg10("some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n").unwrap_err();
        assert!(format!("{err:#}").contains("no full line"));
    }

    #[test]
    fn parses_the_swap_out_counter() {
        let vmstat = "nr_free_pages 123456\npswpin 7\npswpout 4242\n";
        assert_eq!(read_pswpout(vmstat).unwrap(), 4242);
    }

    #[test]
    fn rejects_vmstat_without_a_swap_out_counter() {
        let err = read_pswpout("pswpin 7\n").unwrap_err();
        assert!(format!("{err:#}").contains("no pswpout line"));
    }

    #[test]
    fn parses_the_host_memory_it_needs_from_meminfo() {
        let meminfo = "MemTotal:       17738672 kB\nMemFree:         1048576 kB\nMemAvailable:    8388608 kB\nCached:          2097152 kB\n";
        let sample = parse_meminfo(meminfo).unwrap();
        assert_eq!(sample.mem_total_kib, 17_738_672);
        assert_eq!(sample.mem_available_kib, 8_388_608);
        assert_eq!(sample.mem_free_kib, 1_048_576);
    }

    #[test]
    fn a_meminfo_without_mem_available_is_refused() {
        let err = parse_meminfo("MemTotal: 1024 kB\nMemFree: 512 kB\n").unwrap_err();
        assert!(format!("{err:#}").contains("MemAvailable"), "{err:#}");
    }

    #[test]
    fn the_reserve_is_five_percent_floored_at_half_a_gigabyte() {
        // 64 GiB host: 5 % is 3.2 GiB, above the floor.
        assert_eq!(
            reserve_bytes(64 * 1024 * 1024, None),
            64 * 1024 * 1024 * 1024 / 20
        );
        // A 4 GiB host: 5 % is 205 MiB, below the floor.
        assert_eq!(reserve_bytes(4 * 1024 * 1024, None), MIN_RESERVE_BYTES);
        // The override is exact, including zero, which asks the host to keep
        // nothing free.
        assert_eq!(reserve_bytes(4 * 1024 * 1024, Some(0)), 0);
        assert_eq!(
            reserve_bytes(4 * 1024 * 1024, Some(2048)),
            2048 * 1024 * 1024
        );
    }

    #[test]
    fn the_deficit_is_what_the_reserve_wants_minus_what_the_host_has() {
        assert_eq!(
            host_deficit_bytes(1024 * 1024, 2 * 1024 * 1024 * 1024),
            1024 * 1024 * 1024
        );
        assert_eq!(host_deficit_bytes(4 * 1024 * 1024, 1024 * 1024 * 1024), 0);
    }

    fn thresholds() -> Thresholds {
        resolve_thresholds(None, None, None, None)
    }

    #[test]
    fn a_stalling_host_triggers_on_memory_pressure() {
        assert_eq!(
            triggers_for(
                &sample(DEFAULT_PSI_FULL_PERCENT, 0.0),
                &worker(0.0),
                None,
                &thresholds()
            ),
            vec![ReclaimTrigger::HostPressure]
        );
    }

    #[test]
    fn a_swapping_host_triggers_on_swap_out() {
        assert_eq!(
            triggers_for(
                &sample(0.0, DEFAULT_SWAP_OUT_PAGES_PER_SECOND),
                &worker(0.0),
                None,
                &thresholds()
            ),
            vec![ReclaimTrigger::HostSwapOut]
        );
    }

    /// The trigger that attributes the swapping to this guest, which is the one
    /// signal a host shared with other tenants cannot give.
    #[test]
    fn a_guest_whose_own_pages_are_swapped_triggers_on_its_own_rate() {
        assert_eq!(
            triggers_for(
                &sample(0.0, 0.0),
                &worker(DEFAULT_WORKER_SWAP_KIB_PER_SECOND),
                None,
                &thresholds()
            ),
            vec![ReclaimTrigger::GuestSwapOut]
        );
    }

    #[test]
    fn a_guest_cgroup_under_pressure_triggers_even_when_the_host_is_quiet() {
        assert_eq!(
            triggers_for(
                &sample(0.0, 0.0),
                &worker(0.0),
                Some(DEFAULT_PSI_FULL_PERCENT),
                &thresholds()
            ),
            vec![ReclaimTrigger::GuestPressure]
        );
        assert!(triggers_for(&sample(0.0, 0.0), &worker(0.0), Some(0.0), &thresholds()).is_empty());
    }

    /// A host that is actively swapping is short of memory even when `MemAvailable`
    /// still counts reclaimable page cache above the reserve: without this, the
    /// gate skipped every release while the host swapped guest pages.
    #[test]
    fn a_swap_out_or_guest_trigger_releases_without_a_host_deficit() {
        assert!(release_needed(
            &[ReclaimTrigger::HostSwapOut],
            MIN_DEFICIT_BYTES - 1
        ));
        assert!(release_needed(
            &[ReclaimTrigger::GuestSwapOut],
            MIN_DEFICIT_BYTES - 1
        ));
        assert!(release_needed(
            &[ReclaimTrigger::GuestPressure],
            MIN_DEFICIT_BYTES - 1
        ));
        assert!(release_needed(
            &[ReclaimTrigger::HostPressure],
            MIN_DEFICIT_BYTES
        ));
        assert!(!release_needed(
            &[ReclaimTrigger::HostPressure],
            MIN_DEFICIT_BYTES - 1
        ));
    }

    #[test]
    fn a_quiet_host_does_not_trigger() {
        assert!(
            triggers_for(
                &sample(
                    DEFAULT_PSI_FULL_PERCENT / 2.0,
                    DEFAULT_SWAP_OUT_PAGES_PER_SECOND / 2.0
                ),
                &worker(DEFAULT_WORKER_SWAP_KIB_PER_SECOND / 2.0),
                None,
                &thresholds()
            )
            .is_empty()
        );
    }

    #[test]
    fn thresholds_default_and_can_be_lowered() {
        assert_eq!(default_thresholds(), thresholds());
        // Zero is what a verification run uses to fire on a quiet host.
        let forced = resolve_thresholds(Some("0"), Some("0"), Some("0"), Some("0"));
        assert_eq!(forced.psi_full_percent, 0.0);
        assert_eq!(forced.swap_out_pages_per_second, 0.0);
        assert_eq!(forced.worker_swap_kib_per_second, 0.0);
        assert_eq!(forced.reserve_bytes, Some(0));
        assert!(!triggers_for(&sample(0.0, 0.0), &worker(0.0), None, &forced).is_empty());
    }

    fn default_thresholds() -> Thresholds {
        Thresholds {
            psi_full_percent: DEFAULT_PSI_FULL_PERCENT,
            swap_out_pages_per_second: DEFAULT_SWAP_OUT_PAGES_PER_SECOND,
            worker_swap_kib_per_second: DEFAULT_WORKER_SWAP_KIB_PER_SECOND,
            reserve_bytes: None,
        }
    }

    #[test]
    fn a_reserve_override_is_only_taken_when_it_is_a_number() {
        assert_eq!(
            resolve_thresholds(None, None, None, Some("1024")).reserve_bytes,
            Some(1024 * 1024 * 1024)
        );
        assert_eq!(
            resolve_thresholds(None, None, None, Some("soon")).reserve_bytes,
            None
        );
        // Zero is a real override: it asks the host to keep nothing free.
        assert_eq!(
            resolve_thresholds(None, None, None, Some("0")).reserve_bytes,
            Some(0)
        );
    }

    #[test]
    fn an_unreadable_threshold_keeps_the_default() {
        let thresholds = resolve_thresholds(Some("soon"), Some("-1"), Some("later"), None);
        assert_eq!(thresholds.psi_full_percent, DEFAULT_PSI_FULL_PERCENT);
        assert_eq!(
            thresholds.swap_out_pages_per_second,
            DEFAULT_SWAP_OUT_PAGES_PER_SECOND
        );
        assert_eq!(
            thresholds.worker_swap_kib_per_second,
            DEFAULT_WORKER_SWAP_KIB_PER_SECOND
        );
    }

    #[test]
    fn samples_keep_a_fixed_phase_across_work() {
        assert_eq!(sample_target_ms(1_000, 1_000), 2_100);
        assert_eq!(sample_target_ms(1_050, 1_000), 2_100);
        assert_eq!(sample_target_ms(2_100, 1_000), 3_100);
        assert_eq!(sample_target_ms(2_150, 1_000), 3_100);
    }

    #[test]
    fn the_first_release_is_never_held_back_by_the_cooldown() {
        assert!(reclaim_due(None, RECLAIM_COOLDOWN));
    }

    #[test]
    fn an_ended_pressure_episode_resets_the_reclaim_cooldown() {
        let recent = Instant::now();
        assert!(cooldown_after_sample(Some(recent), true).is_some());
        assert!(cooldown_after_sample(Some(recent), false).is_none());
        assert!(reclaim_due(
            cooldown_after_sample(Some(recent), false).map(|at| at.elapsed()),
            RECLAIM_COOLDOWN
        ));
    }

    #[test]
    fn a_second_release_inside_the_cooldown_is_skipped() {
        assert!(!reclaim_due(
            Some(RECLAIM_COOLDOWN - Duration::from_secs(1)),
            RECLAIM_COOLDOWN
        ));
        assert!(reclaim_due(Some(RECLAIM_COOLDOWN), RECLAIM_COOLDOWN));
    }

    #[test]
    fn each_launch_opens_its_window_at_a_different_phase() {
        assert_eq!(staggered_cooldown(None), RECLAIM_COOLDOWN);
        assert_eq!(staggered_cooldown(Some(0)), RECLAIM_COOLDOWN);
        let offsets: Vec<u64> = (1000..1010)
            .map(|pid| staggered_cooldown(Some(pid)).as_millis() as u64)
            .collect();
        assert!(
            offsets.windows(2).any(|pair| pair[0] != pair[1]),
            "neighbouring pids must not share a phase: {offsets:?}"
        );
        for offset in offsets {
            assert!(offset >= RECLAIM_COOLDOWN.as_millis() as u64);
            assert!(offset < 2 * RECLAIM_COOLDOWN.as_millis() as u64);
        }
    }

    #[test]
    fn the_watcher_is_off_only_when_the_switch_says_so() {
        for value in ["0", "false", "no", "off", " 0 "] {
            assert!(
                !enabled_from_value(Some(value)),
                "{value} should switch it off"
            );
        }
        for value in ["1", "true", "on", "yes"] {
            assert!(
                enabled_from_value(Some(value)),
                "{value} should leave it on"
            );
        }
        assert!(enabled_from_value(None), "an unset variable means on");
    }

    #[test]
    fn parses_the_children_of_a_worker() {
        assert_eq!(parse_children("4242 4243\n"), vec![4242, 4243]);
        assert!(parse_children("").is_empty());
        assert!(parse_children("not-a-pid 4242").contains(&4242));
    }

    #[test]
    fn parses_the_two_smaps_rollup_fields() {
        let rollup = "00400000-7ffd0000 ---p 00000000 00:00 0 [rollup]\n\
                      Rss:             2097152 kB\n\
                      Pss:             1048576 kB\n\
                      Pss_Anon:         524288 kB\n\
                      Swap:              65536 kB\n\
                      SwapPss:           65536 kB\n";
        let sample = parse_smaps_rollup(rollup).unwrap();
        assert_eq!(sample.pss_kib, 1_048_576);
        assert_eq!(sample.swap_kib, 65_536);
    }

    /// A `smaps_rollup` without the swap line is a kernel that cannot be sampled,
    /// not a guest with no swap.
    #[test]
    fn a_rollup_without_its_fields_is_refused() {
        assert!(parse_smaps_rollup("Rss: 1024 kB\n").is_err());
    }

    /// Dropping cang's own page cache needs no privilege and no guest: the count
    /// is the whole contract for a real file.
    #[test]
    fn dropping_the_image_cache_counts_files_and_failures() {
        let temp = tempfile::tempdir().expect("tempdir");
        let image = temp.path().join("rootfs.btrfs");
        std::fs::write(&image, vec![0u8; 4096]).expect("image");
        let missing = temp.path().join("missing.btrfs");

        let dropped = drop_cached_pages(&[image, missing]);
        assert_eq!(dropped.files, 1);
        assert_eq!(dropped.failures, 1);
    }

    #[test]
    fn dropping_no_images_is_a_no_op() {
        assert_eq!(drop_cached_pages(&[]), ImageCacheDrop::default());
    }

    /// Half of guest RAM per window: below it the release pays what the host
    /// asked for, above it the guest stops being the answer.
    #[test]
    fn the_release_budget_stops_at_half_the_guests_ram_per_window() {
        let guest_ram = 4 * 1024 * 1024 * 1024;
        let mut budget = ReleaseBudget::new(RELEASE_WINDOW);
        let now = Instant::now();
        assert!(budget.allows(now, guest_ram));
        budget.record(now, guest_ram / 2);
        assert!(!budget.allows(now, guest_ram));
    }

    #[test]
    fn the_release_budget_refills_when_its_window_turns_over() {
        let guest_ram = 4 * 1024 * 1024 * 1024;
        let mut budget = ReleaseBudget::new(Duration::from_secs(0));
        let now = Instant::now();
        budget.record(now, guest_ram);
        assert!(budget.allows(now, guest_ram));
    }
}
