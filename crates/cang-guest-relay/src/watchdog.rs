//! Stall watchdog for the guest relay's single serving thread.
//!
//! The relay serves one FUSE request at a time. If `handle_frame` (a btrfs or
//! `PassthroughFs` syscall) or the reply write to the console port blocks
//! forever, the host pump blocks with it and its `-EIO` path never fires.
//! Worse, if a port `open`/`close` spins inside the kernel's
//! `__send_control_msg` busy-wait, PTY and the rest of the guest can go down with
//! the CPU. Ordinary idle waits in `read` of the next request are **not**
//! reported: only time spent inside handle or write is measured.
//!
//! On a stall this watchdog prints one line to **stderr** (inherited straight
//! from `guest-init`, so it bypasses the piped relay stdout and never waits on a
//! full pipe). Each line carries the exact memory-versus-spin discriminators:
//!
//! * `d_pgscan_direct` and `d_pswpout` over `window_ms` — large values mean the
//!   guest reclaimer was active during the stall; ~0 rules out swap thrash as
//!   the direct cause.
//! * `psi_full_avg10` and `avail_kib` — current memory pressure and headroom.
//! * `thread_state` and `d_ticks` of the serve thread — `R` with rising CPU
//!   ticks and flat memory counters is a CPU spin; `D` with ~0 ticks is an
//!   uninterruptible kernel sleep (read `wchan` for the kernel wait site).
//!
//! Nothing here changes mount or timeout semantics: it observes and logs only.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// Serve thread is between frames or reading a request header/body from the
/// port. Blocking here is normal backpressure, not a stall.
pub const STAGE_IDLE: u8 = 0;
/// Serve thread is inside `handle_frame` (FUSE dispatch + filesystem op).
pub const STAGE_HANDLE: u8 = 1;
/// Serve thread has a composed reply and is writing it to the port.
pub const STAGE_WRITE: u8 = 2;

/// First report after a frame has spent this long in handle/write.
pub const STALL_FIRST_MS: i64 = 5_000;
/// Minimum gap between reports of the same stalled frame.
pub const STALL_REPEAT_MS: i64 = 15_000;

/// Atomic view of the serve loop, updated with plain atomic stores so the
/// watchdog never blocks on a lock held by a stuck serve thread.
#[derive(Default)]
pub struct ServeProgress {
    stage: AtomicU8,
    opcode: AtomicU32,
    unique: AtomicU64,
    since_ms: AtomicI64,
    tid: AtomicI32,
}

/// One copy of [`ServeProgress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusySnapshot {
    pub busy: bool,
    pub stage: u8,
    pub opcode: u32,
    pub unique: u64,
    pub since_ms: i64,
    pub tid: i32,
}

impl ServeProgress {
    fn begin(&self, opcode: u32, unique: u64) {
        if self.tid.load(Ordering::Relaxed) == 0 {
            self.tid.store(current_tid(), Ordering::Relaxed);
        }
        self.since_ms.store(monotonic_ms(), Ordering::Relaxed);
        self.opcode.store(opcode, Ordering::Relaxed);
        self.unique.store(unique, Ordering::Relaxed);
        self.stage.store(STAGE_HANDLE, Ordering::SeqCst);
    }

    fn set_stage(&self, stage: u8) {
        self.stage.store(stage, Ordering::SeqCst);
    }

    fn end(&self) {
        self.stage.store(STAGE_IDLE, Ordering::SeqCst);
    }

    pub fn snapshot(&self) -> BusySnapshot {
        let stage = self.stage.load(Ordering::SeqCst);
        BusySnapshot {
            busy: stage != STAGE_IDLE,
            stage,
            opcode: self.opcode.load(Ordering::Relaxed),
            unique: self.unique.load(Ordering::Relaxed),
            since_ms: self.since_ms.load(Ordering::Relaxed),
            tid: self.tid.load(Ordering::Relaxed),
        }
    }
}

/// Marks a frame busy on creation and returns the progress to `STAGE_IDLE` on
/// drop, including every `?` and panic path through `serve`.
pub struct BusyGuard<'a> {
    progress: &'a ServeProgress,
}

impl<'a> BusyGuard<'a> {
    pub fn new(progress: &'a ServeProgress, opcode: u32, unique: u64) -> Self {
        progress.begin(opcode, unique);
        Self { progress }
    }

    pub fn set_stage(&self, stage: u8) {
        self.progress.set_stage(stage);
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.progress.end();
    }
}

pub(crate) fn monotonic_ms() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec out-pointer and CLOCK_MONOTONIC is always
    // supported on Linux.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec.saturating_mul(1_000) + ts.tv_nsec / 1_000_000
}

fn current_tid() -> i32 {
    // SAFETY: `SYS_gettid` takes no arguments and cannot fail for a live thread.
    unsafe { libc::syscall(libc::SYS_gettid) as i32 }
}

/// Does this tick warrant a report? Pure so the cadence is tested without
/// sleeping five seconds in a unit test.
pub fn should_report(
    snap: &BusySnapshot,
    now_ms: i64,
    reported_since: Option<i64>,
    last_report_ms: i64,
) -> bool {
    if !snap.busy || now_ms.saturating_sub(snap.since_ms) < STALL_FIRST_MS {
        return false;
    }
    reported_since != Some(snap.since_ms)
        || now_ms.saturating_sub(last_report_ms) >= STALL_REPEAT_MS
}

pub fn parse_mem_available_kib(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with("MemAvailable:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

pub fn parse_psi_full_avg10(text: &str) -> Option<String> {
    let line = text.lines().find(|l| l.starts_with("full "))?;
    for token in line.split_whitespace() {
        if let Some(value) = token.strip_prefix("avg10=") {
            return Some(value.to_owned());
        }
    }
    None
}

pub fn parse_vmstat_counter(text: &str, key: &str) -> Option<u64> {
    for line in text.lines() {
        let mut words = line.split_whitespace();
        if words.next() == Some(key) {
            return words.next()?.parse().ok();
        }
    }
    None
}

/// Parse `/proc/self/task/<tid>/stat` into `(state, utime + stime)` in clock
/// ticks. Splits after the **last** `)` because comm can contain spaces and
/// parentheses.
pub fn parse_thread_stat(text: &str) -> Option<(char, u64)> {
    let close = text.rfind(')')?;
    let rest = text.get(close + 1..)?.trim();
    let parts: Vec<&str> = rest.split_whitespace().collect();
    // `parts[0]` is field 3 (`state`), so field 14 (`utime`) is index 11 and
    // field 15 (`stime`) is index 12.
    let state = parts.first()?.chars().next()?;
    let utime: u64 = parts.get(11)?.parse().ok()?;
    let stime: u64 = parts.get(12)?.parse().ok()?;
    Some((state, utime.saturating_add(stime)))
}

/// One sample of the stall evidence, read only while a stall is active.
#[derive(Debug, Clone)]
pub struct Sample {
    pub at_ms: i64,
    pub avail_kib: Option<u64>,
    pub psi_full_avg10: Option<String>,
    pub pgscan_direct: Option<u64>,
    pub pswpout: Option<u64>,
    pub thread_state: Option<char>,
    pub thread_ticks: Option<u64>,
    pub wchan: String,
}

fn sample(tid: i32) -> Sample {
    let at_ms = monotonic_ms();
    let avail_kib = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .as_deref()
        .and_then(parse_mem_available_kib);
    let psi_full_avg10 = std::fs::read_to_string("/proc/pressure/memory")
        .ok()
        .as_deref()
        .and_then(parse_psi_full_avg10);
    let vmstat = std::fs::read_to_string("/proc/vmstat").ok();
    let pgscan_direct = vmstat
        .as_deref()
        .and_then(|text| parse_vmstat_counter(text, "pgscan_direct"));
    let pswpout = vmstat
        .as_deref()
        .and_then(|text| parse_vmstat_counter(text, "pswpout"));

    let mut thread_state = None;
    let mut thread_ticks = None;
    let mut wchan = "?".to_owned();
    if tid > 0 {
        let base = format!("/proc/self/task/{tid}");
        if let Ok(stat) = std::fs::read_to_string(format!("{base}/stat"))
            && let Some((state, ticks)) = parse_thread_stat(&stat)
        {
            thread_state = Some(state);
            thread_ticks = Some(ticks);
        }
        if let Ok(w) = std::fs::read_to_string(format!("{base}/wchan")) {
            let trimmed = w.trim();
            if !trimmed.is_empty() {
                wchan = trimmed.to_owned();
            }
        }
    }

    Sample {
        at_ms,
        avail_kib,
        psi_full_avg10,
        pgscan_direct,
        pswpout,
        thread_state,
        thread_ticks,
        wchan,
    }
}

fn opt_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "?".to_owned(), |v| v.to_string())
}

fn delta_u64(current: Option<u64>, base: Option<u64>) -> String {
    match (current, base) {
        (Some(c), Some(b)) => c.saturating_sub(b).to_string(),
        _ => "?".to_owned(),
    }
}

/// Format one `relay: STALL` line. `base` is the sample taken at the first
/// report of this frame's stall; deltas and `window_ms` span `base` to `now`.
pub fn format_stall(snap: &BusySnapshot, now: &Sample, base: &Sample, since_ms: i64) -> String {
    let stage = match snap.stage {
        STAGE_HANDLE => "handle",
        STAGE_WRITE => "write",
        _ => "idle",
    };
    let thread_state = now
        .thread_state
        .map_or_else(|| "?".to_owned(), |c| c.to_string());
    let psi = now.psi_full_avg10.clone().unwrap_or_else(|| "?".to_owned());
    format!(
        "relay: STALL stage={stage} op={}({}) unique={} elapsed_ms={} window_ms={}          thread_state={thread_state} d_ticks={} wchan={} avail_kib={} psi_full_avg10={psi}          d_pgscan_direct={} d_pswpout={}",
        crate::server::opcode_name(snap.opcode),
        snap.opcode,
        snap.unique,
        now.at_ms.saturating_sub(since_ms),
        now.at_ms.saturating_sub(base.at_ms),
        delta_u64(now.thread_ticks, base.thread_ticks),
        now.wchan,
        opt_u64(now.avail_kib),
        delta_u64(now.pgscan_direct, base.pgscan_direct),
        delta_u64(now.pswpout, base.pswpout),
    )
}

/// Stops and joins the watchdog thread on drop. `main` drops it before the
/// deliberate console-port close bracket, so teardown never looks like a stall.
pub struct Watchdog {
    stop: Option<mpsc::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Start the stall watchdog over `progress`.
pub fn spawn(progress: Arc<ServeProgress>) -> Watchdog {
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let handle = std::thread::Builder::new()
        .name("cang-relay-stall-watchdog".to_owned())
        .spawn(move || {
            let mut reported_since: Option<i64> = None;
            let mut last_report_ms: i64 = 0;
            let mut base: Option<Sample> = None;

            loop {
                match stop_rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let snap = progress.snapshot();
                if !snap.busy {
                    reported_since = None;
                    base = None;
                    continue;
                }
                let now_ms = monotonic_ms();
                if !should_report(&snap, now_ms, reported_since, last_report_ms) {
                    continue;
                }
                let current = sample(snap.tid);
                if base.is_none() || reported_since != Some(snap.since_ms) {
                    base = Some(current.clone());
                }
                let base_ref = base.as_ref().expect("just set above");
                eprintln!("{}", format_stall(&snap, &current, base_ref, snap.since_ms));
                reported_since = Some(snap.since_ms);
                last_report_ms = now_ms;
            }
        });
    let handle = match handle {
        Ok(handle) => Some(handle),
        Err(err) => {
            eprintln!("relay: stall watchdog thread did not start: {err}");
            None
        }
    };
    Watchdog {
        stop: Some(stop_tx),
        handle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_meminfo_psi_and_vmstat_fixtures() {
        let meminfo = "MemTotal:       4123456 kB\nMemFree:          12345 kB\nMemAvailable:     67890 kB\nCached:          111 kB\n";
        assert_eq!(parse_mem_available_kib(meminfo), Some(67_890));
        assert_eq!(parse_mem_available_kib("MemTotal: 1 kB\n"), None);

        let psi = "some avg10=12.34 avg60=1.00 avg300=0.10 total=12345\nfull avg10=5.67 avg60=0.20 avg300=0.00 total=6789\n";
        assert_eq!(parse_psi_full_avg10(psi), Some("5.67".to_owned()));
        assert_eq!(parse_psi_full_avg10("some avg10=1.00 total=1\n"), None);

        let vmstat = "pgpgin 10\npgscan_direct 4242\npswpout 777\n";
        assert_eq!(parse_vmstat_counter(vmstat, "pgscan_direct"), Some(4242));
        assert_eq!(parse_vmstat_counter(vmstat, "pswpout"), Some(777));
        assert_eq!(parse_vmstat_counter(vmstat, "pswpin"), None);
    }

    #[test]
    fn parses_thread_stat_with_spaces_and_parens_in_comm() {
        // After (comm): fields 3..13 = `D` plus ten numbers, then 14 utime, 15 stime.
        let line = "1234 (cang guest) relay) D 1 2 3 4 5 6 7 8 9 10 400 17 0 0 0 0 0 0";
        let (state, ticks) = parse_thread_stat(line).expect("stat line");
        assert_eq!(state, 'D');
        assert_eq!(ticks, 417);
        assert_eq!(parse_thread_stat("123 broken"), None);
    }

    #[test]
    fn cadence_ignores_idle_and_rate_limits_same_frame() {
        let mut snap = BusySnapshot {
            busy: false,
            stage: STAGE_IDLE,
            opcode: 15,
            unique: 1,
            since_ms: 0,
            tid: 1234,
        };
        assert!(!should_report(&snap, 100_000, None, 0));
        snap.busy = true;
        snap.stage = STAGE_HANDLE;
        assert!(!should_report(&snap, STALL_FIRST_MS - 1, None, 0));
        assert!(should_report(&snap, STALL_FIRST_MS, None, 0));
        assert!(!should_report(
            &snap,
            STALL_FIRST_MS + STALL_REPEAT_MS - 1,
            Some(0),
            STALL_FIRST_MS
        ));
        assert!(should_report(
            &snap,
            STALL_FIRST_MS + STALL_REPEAT_MS,
            Some(0),
            STALL_FIRST_MS
        ));
    }

    #[test]
    fn busy_guard_returns_to_idle_on_drop() {
        let progress = ServeProgress::default();
        {
            let guard = BusyGuard::new(&progress, 35, 99);
            let s = progress.snapshot();
            assert!(s.busy && s.stage == STAGE_HANDLE && s.opcode == 35 && s.unique == 99);
            guard.set_stage(STAGE_WRITE);
            let s = progress.snapshot();
            assert_eq!(s.stage, STAGE_WRITE);
            assert!(s.since_ms > 0);
        }
        assert!(!progress.snapshot().busy);
        assert_eq!(progress.snapshot().stage, STAGE_IDLE);
    }

    #[test]
    fn stall_line_separates_spin_from_reclaim_numbers() {
        let snap = BusySnapshot {
            busy: true,
            stage: STAGE_HANDLE,
            opcode: 15,
            unique: 77,
            since_ms: 1_000,
            tid: 1234,
        };
        let base = Sample {
            at_ms: 6_000,
            avail_kib: Some(50_000),
            psi_full_avg10: Some("0.00".to_owned()),
            pgscan_direct: Some(1_000),
            pswpout: Some(200),
            thread_state: Some('R'),
            thread_ticks: Some(100),
            wchan: "0".to_owned(),
        };
        let now = Sample {
            at_ms: 21_000,
            avail_kib: Some(60_000),
            psi_full_avg10: Some("0.01".to_owned()),
            pgscan_direct: Some(1_005),
            pswpout: Some(200),
            thread_state: Some('R'),
            thread_ticks: Some(1_500),
            wchan: "0".to_owned(),
        };
        let line = format_stall(&snap, &now, &base, snap.since_ms);
        assert!(
            line.contains("stage=handle op=READ(15) unique=77"),
            "{line}"
        );
        assert!(line.contains("elapsed_ms=20000 window_ms=15000"), "{line}");
        assert!(line.contains("thread_state=R d_ticks=1400"), "{line}");
        assert!(line.contains("psi_full_avg10=0.01"), "{line}");
        assert!(line.contains("d_pgscan_direct=5 d_pswpout=0"), "{line}");

        // Missing counters render `?`, never 0.
        let missing = Sample {
            pgscan_direct: None,
            pswpout: None,
            ..now
        };
        let line2 = format_stall(&snap, &missing, &base, snap.since_ms);
        assert!(line2.contains("d_pgscan_direct=? d_pswpout=?"), "{line2}");
    }
}
