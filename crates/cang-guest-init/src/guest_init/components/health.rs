//! Read-only guest health sampling for host balloon decisions.
//!
//! The host sends a bounded `HealthQuery` over its own exec-listener connection
//! and receives one `GuestHealthReport` sampled after the query arrives. Every
//! source is a real Linux procfs/sysfs interface; the query carries no path,
//! shell command, target or authorization and cannot change guest state.

use anyhow::{Context, Result, anyhow, bail};
use cang_exec_protocol::GuestHealthReport;
use std::fs;

use crate::guest_init::components::responsive::{self, EarlyResponderIdentity};

const MEMINFO_PATH: &str = "/proc/meminfo";
const PRESSURE_MEMORY_PATH: &str = "/proc/pressure/memory";
const ZRAM_MM_STAT_PATH: &str = "/sys/block/zram0/mm_stat";
const SWAPS_PATH: &str = "/proc/swaps";
const ZRAM_IO_STAT_PATH: &str = "/sys/block/zram0/io_stat";
const VMSTAT_PATH: &str = "/proc/vmstat";
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";
const EARLYOOM_LOG_PATH: &str = responsive::EARLYOOM_LOG_PATH;
const ZRAM_DEVICE: &str = "/dev/zram0";
const PAGE_BYTES: u64 = 4096;
const MAX_BOOT_ID_LEN: usize = 64;
const RESPONDER_COMM: &str = "earlyoom";
const RESPONDER_OOM_SCORE: &str = "-1000";

/// The procfs/sysfs reads a health sample needs, split out so tests can feed
/// synthetic kernel files without a guest or root.
pub(in crate::guest_init) trait HealthBackend {
    fn read(&self, path: &str) -> Result<String>;
    fn early_responder(&self) -> Option<EarlyResponderIdentity>;
}

/// The live guest backend.
pub(in crate::guest_init) struct SystemHealthBackend;

impl HealthBackend for SystemHealthBackend {
    fn read(&self, path: &str) -> Result<String> {
        fs::read_to_string(path).with_context(|| format!("failed to read {path}"))
    }

    fn early_responder(&self) -> Option<EarlyResponderIdentity> {
        responsive::early_responder_identity()
    }
}

const DISCOVERY_MARKER_PATH: &str = "/run/cang/balloon-health.status";

/// Publish the bounded, versioned health-query discovery marker in the existing
/// guest status channel. The host treats it as an untrusted hint only.
pub(in crate::guest_init) fn write_discovery_marker() -> Result<()> {
    crate::guest_init::fs::write_file(
        std::path::Path::new(DISCOVERY_MARKER_PATH),
        "version=1
protocol=health-v1
",
        0o644,
    )
}

/// Collect one sample from `backend`, echoing the request identity back.
pub(in crate::guest_init) fn sample_with(
    backend: &impl HealthBackend,
    launch_id: u64,
    request_id: u64,
) -> Result<GuestHealthReport> {
    let boot_id = backend.read(BOOT_ID_PATH)?;
    let boot_id = boot_id.trim().to_owned();
    validate_boot_id(&boot_id)?;

    let meminfo = parse_meminfo(&backend.read(MEMINFO_PATH)?)?;
    let psi_full_avg10_centipercent = parse_psi_full_avg10(&backend.read(PRESSURE_MEMORY_PATH)?)?;

    let swaps = backend.read(SWAPS_PATH)?;
    let (
        zram_active,
        zram_mem_used_total,
        zram_mem_limit,
        zram_swap_used_kib,
        zram_swap_total_kib,
        zram_failed_reads,
        zram_failed_writes,
    ) = match parse_active_zram_swap(&swaps)? {
        Some((swap_total_kib, swap_used_kib)) => {
            let (mem_used_total, mem_limit) = parse_mm_stat(&backend.read(ZRAM_MM_STAT_PATH)?)?;
            let (failed_reads, failed_writes) = parse_io_stat(&backend.read(ZRAM_IO_STAT_PATH)?)?;
            (
                swap_total_kib > 0 && mem_limit > 0,
                mem_used_total,
                mem_limit,
                swap_used_kib,
                swap_total_kib,
                failed_reads,
                failed_writes,
            )
        }
        None => (false, 0, 0, 0, 0, 0, 0),
    };

    let vmstat = backend.read(VMSTAT_PATH)?;
    let oom_kill_count = parse_vmstat_u64(&vmstat, "oom_kill")?
        .ok_or_else(|| anyhow!("{VMSTAT_PATH} has no oom_kill line"))?;
    let inflate_pages = parse_vmstat_u64(&vmstat, "balloon_inflate")?.unwrap_or(0);
    let deflate_pages = parse_vmstat_u64(&vmstat, "balloon_deflate")?.unwrap_or(0);
    // Protocol v3 has no separate emergency-deflation field and its fixed wire layout
    // cannot change. An OOM-triggered deflation is visible through the guest's
    // balloon_deflate counter reported here; the host correlates that counter delta
    // with guest pressure and OOM evidence rather than adding a wire field.
    let migration_pages = parse_vmstat_u64(&vmstat, "balloon_migrate")?.unwrap_or(0);
    let workload_progress = parse_vmstat_u64(&vmstat, "pgfault")?.unwrap_or(0);
    let balloon_counters_valid = meminfo.balloon_pages_kib.is_some()
        && parse_vmstat_u64(&vmstat, "balloon_inflate")?.is_some()
        && parse_vmstat_u64(&vmstat, "balloon_deflate")?.is_some()
        && parse_vmstat_u64(&vmstat, "balloon_migrate")?.is_some();
    let nr_balloon_pages = match meminfo.balloon_pages_kib {
        Some(kib) => kib_to_pages(kib, "Balloon")?,
        None => 0,
    };

    let (responder_present, responder_pid, responder_start_time, responder_actions) =
        sample_responder(backend);

    Ok(GuestHealthReport {
        launch_id,
        request_id,
        boot_id,
        mem_total_bytes: meminfo.mem_total_bytes,
        mem_available_bytes: meminfo.mem_available_bytes,
        anon_pages_bytes: meminfo.anon_pages_bytes,
        cache_bytes: meminfo.cache_bytes,
        psi_full_avg10_centipercent,
        zram_active,
        zram_mem_used_total,
        zram_mem_limit,
        zram_swap_used_kib,
        zram_swap_total_kib,
        zram_failed_reads,
        zram_failed_writes,
        responder_present,
        responder_pid,
        responder_start_time,
        responder_actions,
        oom_kill_count,
        balloon_counters_valid,
        nr_balloon_pages,
        inflate_pages,
        deflate_pages,
        migration_pages,
        workload_progress,
    })
}

struct Meminfo {
    mem_total_bytes: u64,
    mem_available_bytes: u64,
    anon_pages_bytes: u64,
    cache_bytes: u64,
    balloon_pages_kib: Option<u64>,
}

fn parse_meminfo(text: &str) -> Result<Meminfo> {
    let mut mem_total_kib = None;
    let mut mem_available_kib = None;
    let mut anon_pages_kib = None;
    let mut cached_kib = None;
    let mut sreclaimable_kib = None;
    let mut balloon_kib = None;
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "MemTotal" => mem_total_kib = Some(parse_kib_field(rest, "MemTotal")?),
            "MemAvailable" => mem_available_kib = Some(parse_kib_field(rest, "MemAvailable")?),
            "AnonPages" => anon_pages_kib = Some(parse_kib_field(rest, "AnonPages")?),
            "Cached" => cached_kib = Some(parse_kib_field(rest, "Cached")?),
            "SReclaimable" => sreclaimable_kib = Some(parse_kib_field(rest, "SReclaimable")?),
            "Balloon" => balloon_kib = Some(parse_kib_field(rest, "Balloon")?),
            _ => {}
        }
    }
    let mem_total_kib = required_meminfo(mem_total_kib, "MemTotal")?;
    let mem_available_kib = required_meminfo(mem_available_kib, "MemAvailable")?;
    let anon_pages_kib = required_meminfo(anon_pages_kib, "AnonPages")?;
    let cached_kib = required_meminfo(cached_kib, "Cached")?;
    let sreclaimable_kib = required_meminfo(sreclaimable_kib, "SReclaimable")?;
    let cache_kib = cached_kib
        .checked_add(sreclaimable_kib)
        .ok_or_else(|| anyhow!("{MEMINFO_PATH} Cached + SReclaimable overflows"))?;
    Ok(Meminfo {
        mem_total_bytes: kib_to_bytes(mem_total_kib, "MemTotal")?,
        mem_available_bytes: kib_to_bytes(mem_available_kib, "MemAvailable")?,
        anon_pages_bytes: kib_to_bytes(anon_pages_kib, "AnonPages")?,
        cache_bytes: kib_to_bytes(cache_kib, "Cached + SReclaimable")?,
        balloon_pages_kib: balloon_kib,
    })
}

fn required_meminfo(value: Option<u64>, key: &str) -> Result<u64> {
    value.ok_or_else(|| anyhow!("{MEMINFO_PATH} has no {key} line"))
}

fn parse_kib_field(rest: &str, key: &str) -> Result<u64> {
    let mut parts = rest.split_whitespace();
    let value = parts
        .next()
        .ok_or_else(|| anyhow!("{MEMINFO_PATH} {key} has no value"))?;
    let unit = parts
        .next()
        .ok_or_else(|| anyhow!("{MEMINFO_PATH} {key} has no unit"))?;
    if unit != "kB" {
        bail!("{MEMINFO_PATH} {key} is not reported in kB");
    }
    if parts.next().is_some() {
        bail!("{MEMINFO_PATH} {key} has trailing fields");
    }
    parse_u64_text(value, &format!("{MEMINFO_PATH} {key}"))
}

fn kib_to_bytes(kib: u64, what: &str) -> Result<u64> {
    kib.checked_mul(1024)
        .ok_or_else(|| anyhow!("{what} bytes overflow u64"))
}

fn kib_to_pages(kib: u64, what: &str) -> Result<u64> {
    Ok(kib_to_bytes(kib, what)? / PAGE_BYTES)
}

fn parse_u64_text(value: &str, what: &str) -> Result<u64> {
    let value = value.trim();
    if value.is_empty() {
        bail!("{what} is empty");
    }
    value
        .parse::<u64>()
        .with_context(|| format!("{what} '{value}' is not a number"))
}

fn parse_psi_full_avg10(text: &str) -> Result<u32> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() != Some("full") {
            continue;
        }
        for token in parts {
            if let Some(value) = token.strip_prefix("avg10=") {
                return parse_centipercent(value);
            }
        }
        bail!("{PRESSURE_MEMORY_PATH} full line has no avg10");
    }
    bail!("{PRESSURE_MEMORY_PATH} has no full line")
}

fn parse_centipercent(value: &str) -> Result<u32> {
    let (whole, fraction) = match value.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (value, None),
    };
    if whole.is_empty() || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("pressure avg10 '{value}' is not a percentage");
    }
    let fraction_hundredths = match fraction {
        None => 0,
        Some(fraction) => {
            if fraction.is_empty()
                || fraction.len() > 2
                || !fraction.bytes().all(|byte| byte.is_ascii_digit())
            {
                bail!("pressure avg10 '{value}' has an invalid fraction");
            }
            let mut digits = fraction.bytes().map(|byte| u32::from(byte - b'0'));
            let first = digits.next().unwrap_or(0);
            let second = digits.next().unwrap_or(0);
            if fraction.len() == 1 {
                first * 10
            } else {
                first * 10 + second
            }
        }
    };
    let whole: u32 = whole
        .parse()
        .with_context(|| format!("pressure avg10 '{value}' is out of range"))?;
    let centipercent = whole
        .checked_mul(100)
        .and_then(|value| value.checked_add(fraction_hundredths))
        .ok_or_else(|| anyhow!("pressure avg10 '{value}' overflows centipercent"))?;
    if centipercent > 10_000 {
        bail!("pressure avg10 '{value}' exceeds 100%");
    }
    Ok(centipercent)
}

fn parse_active_zram_swap(text: &str) -> Result<Option<(u64, u64)>> {
    let mut found = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some(ZRAM_DEVICE) {
            continue;
        }
        fields
            .next()
            .ok_or_else(|| anyhow!("{SWAPS_PATH} {ZRAM_DEVICE} line has no type"))?;
        let size = fields
            .next()
            .ok_or_else(|| anyhow!("{SWAPS_PATH} {ZRAM_DEVICE} line has no size"))?;
        let used = fields
            .next()
            .ok_or_else(|| anyhow!("{SWAPS_PATH} {ZRAM_DEVICE} line has no used field"))?;
        let size = parse_u64_text(size, &format!("{SWAPS_PATH} {ZRAM_DEVICE} size"))?;
        let used = parse_u64_text(used, &format!("{SWAPS_PATH} {ZRAM_DEVICE} used"))?;
        if found.is_some() {
            bail!("{SWAPS_PATH} lists {ZRAM_DEVICE} more than once");
        }
        found = Some((size, used));
    }
    Ok(found)
}

fn parse_numeric_fields(text: &str, what: &str) -> Result<Vec<u64>> {
    let fields = text.split_whitespace().collect::<Vec<_>>();
    if fields.is_empty() {
        bail!("{what} is empty");
    }
    fields
        .into_iter()
        .map(|field| parse_u64_text(field, what))
        .collect()
}

fn parse_mm_stat(text: &str) -> Result<(u64, u64)> {
    let values = parse_numeric_fields(text, ZRAM_MM_STAT_PATH)?;
    if values.len() < 4 {
        bail!("{ZRAM_MM_STAT_PATH} has fewer than 4 fields");
    }
    Ok((values[2], values[3]))
}

fn parse_io_stat(text: &str) -> Result<(u64, u64)> {
    let values = parse_numeric_fields(text, ZRAM_IO_STAT_PATH)?;
    if values.len() < 2 {
        bail!("{ZRAM_IO_STAT_PATH} has fewer than 2 fields");
    }
    Ok((values[0], values[1]))
}

fn parse_vmstat_u64(text: &str, key: &str) -> Result<Option<u64>> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() != Some(key) {
            continue;
        }
        let value = parts
            .next()
            .ok_or_else(|| anyhow!("{VMSTAT_PATH} {key} has no value"))?;
        return parse_u64_text(value, &format!("{VMSTAT_PATH} {key}")).map(Some);
    }
    Ok(None)
}

fn sample_responder(backend: &impl HealthBackend) -> (bool, u32, u64, u64) {
    let Some(identity) = backend.early_responder() else {
        return (false, 0, 0, 0);
    };
    if identity.pid == 0 || identity.start_time == 0 {
        return (false, 0, 0, 0);
    }
    let comm_path = format!("/proc/{}/comm", identity.pid);
    let Ok(comm) = backend.read(&comm_path) else {
        return (false, 0, 0, 0);
    };
    if comm.trim() != RESPONDER_COMM {
        return (false, 0, 0, 0);
    }
    let stat_path = format!("/proc/{}/stat", identity.pid);
    let Ok(stat) = backend.read(&stat_path) else {
        return (false, 0, 0, 0);
    };
    if responsive::parse_stat_start_time(&stat) != Some(identity.start_time) {
        return (false, 0, 0, 0);
    }
    match responsive::parse_stat_state(&stat) {
        Some('Z') | Some('X') | Some('x') | None => return (false, 0, 0, 0),
        Some(_) => {}
    }
    let score_path = format!("/proc/{}/oom_score_adj", identity.pid);
    let Ok(score) = backend.read(&score_path) else {
        return (false, 0, 0, 0);
    };
    if score.trim() != RESPONDER_OOM_SCORE {
        return (false, 0, 0, 0);
    }
    let Ok(log) = backend.read(EARLYOOM_LOG_PATH) else {
        return (false, 0, 0, 0);
    };
    let actions = parse_responder_actions(&log);
    (true, identity.pid, identity.start_time, actions)
}

fn parse_responder_actions(log: &str) -> u64 {
    log.lines()
        .filter(|line| {
            let line = line.trim_start();
            line.starts_with("sending SIGTERM to process")
                || line.starts_with("sending SIGKILL to process")
        })
        .count() as u64
}

fn validate_boot_id(boot_id: &str) -> Result<()> {
    if boot_id.is_empty() || boot_id.len() > MAX_BOOT_ID_LEN {
        bail!("{BOOT_ID_PATH} must be 1..={MAX_BOOT_ID_LEN} bytes");
    }
    if !boot_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        bail!("{BOOT_ID_PATH} is not safe ascii");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct FakeBackend {
        files: HashMap<String, String>,
        responder: Option<EarlyResponderIdentity>,
    }

    impl HealthBackend for FakeBackend {
        fn read(&self, path: &str) -> Result<String> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| anyhow!("fake backend has no {path}"))
        }

        fn early_responder(&self) -> Option<EarlyResponderIdentity> {
            self.responder
        }
    }

    fn earlyoom_stat(pid: u32, start_time: u64) -> String {
        format!("{pid} (earlyoom) S {} {start_time} 0", "0 ".repeat(18))
    }

    fn valid_backend() -> FakeBackend {
        let mut files = HashMap::new();
        files.insert(
            MEMINFO_PATH.into(),
            "MemTotal:        6291456 kB\n\
             MemFree:         1000000 kB\n\
             MemAvailable:    3145728 kB\n\
             AnonPages:       1048576 kB\n\
             Cached:           204800 kB\n\
             SReclaimable:      51200 kB\n\
             Balloon:            1024 kB\n"
                .into(),
        );
        files.insert(
            PRESSURE_MEMORY_PATH.into(),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n\
             full avg10=0.50 avg60=0.20 avg300=0.10 total=123\n"
                .into(),
        );
        files.insert(
            SWAPS_PATH.into(),
            "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n\
             /dev/zram0                              partition\t1000\t\t800\t\t100\n"
                .into(),
        );
        files.insert(
            ZRAM_MM_STAT_PATH.into(),
            "0 0 7900 10000 0 0 0 0 0\n".into(),
        );
        files.insert(ZRAM_IO_STAT_PATH.into(), "3 4 0 7\n".into());
        files.insert(
            VMSTAT_PATH.into(),
            "nr_free_pages 100\n\
             oom_kill 7\n\
             balloon_inflate 12\n\
             balloon_deflate 5\n\
             balloon_migrate 2\n"
                .into(),
        );
        files.insert(
            BOOT_ID_PATH.into(),
            "123e4567-e89b-12d3-a456-426614174000\n".into(),
        );
        files.insert("/proc/1234/comm".into(), "earlyoom\n".into());
        files.insert("/proc/1234/stat".into(), earlyoom_stat(1234, 5678));
        files.insert("/proc/1234/oom_score_adj".into(), "-1000\n".into());
        files.insert(
            EARLYOOM_LOG_PATH.into(),
            "earlyoom 1.9.0\n\
             low memory! at or below SIGTERM limits\n\
             sending SIGTERM to process 1090 uid 1000 \"presser\"\n\
             kill_release: pid=1090\n\
             sending SIGKILL to process 1091 uid 1000 \"presser\"\n"
                .into(),
        );
        FakeBackend {
            files,
            responder: Some(EarlyResponderIdentity {
                pid: 1234,
                start_time: 5678,
            }),
        }
    }

    #[test]
    fn samples_all_real_interfaces_through_the_backend() {
        let report = sample_with(&valid_backend(), 11, 22).unwrap();
        assert_eq!(report.launch_id, 11);
        assert_eq!(report.request_id, 22);
        assert_eq!(report.boot_id, "123e4567-e89b-12d3-a456-426614174000");
        assert_eq!(report.mem_total_bytes, 6291456 * 1024);
        assert_eq!(report.mem_available_bytes, 3145728 * 1024);
        assert_eq!(report.anon_pages_bytes, 1048576 * 1024);
        assert_eq!(report.cache_bytes, (204800 + 51200) * 1024);
        assert_eq!(report.psi_full_avg10_centipercent, 50);
        assert!(report.zram_active);
        assert_eq!(report.zram_mem_used_total, 7900);
        assert_eq!(report.zram_mem_limit, 10000);
        assert_eq!(report.zram_swap_used_kib, 800);
        assert_eq!(report.zram_swap_total_kib, 1000);
        assert_eq!(report.zram_failed_reads, 3);
        assert_eq!(report.zram_failed_writes, 4);
        assert!(report.responder_present);
        assert_eq!(report.responder_pid, 1234);
        assert_eq!(report.responder_start_time, 5678);
        assert_eq!(report.responder_actions, 2);
        assert_eq!(report.oom_kill_count, 7);
        assert!(report.balloon_counters_valid);
        assert_eq!(report.nr_balloon_pages, 256);
        assert_eq!(report.inflate_pages, 12);
        assert_eq!(report.deflate_pages, 5);
        assert_eq!(report.migration_pages, 2);
    }

    #[test]
    fn psi_centipercent_keeps_the_one_percent_boundary() {
        assert_eq!(parse_centipercent("0.99").unwrap(), 99);
        assert_eq!(parse_centipercent("1").unwrap(), 100);
        assert_eq!(parse_centipercent("1.00").unwrap(), 100);
        assert_eq!(parse_centipercent("0").unwrap(), 0);
        assert_eq!(parse_centipercent("100").unwrap(), 10_000);
        for bad in ["", "-1", "0.999", "1.001", "1.", ".5", "abc", "100.01"] {
            assert!(parse_centipercent(bad).is_err(), "{bad:?} must be rejected");
        }
        let mut backend = valid_backend();
        backend.files.insert(
            PRESSURE_MEMORY_PATH.into(),
            "full avg10=0.99 avg60=0.00 avg300=0.00 total=1\n".into(),
        );
        assert_eq!(
            sample_with(&backend, 1, 2)
                .unwrap()
                .psi_full_avg10_centipercent,
            99
        );
        backend.files.insert(
            PRESSURE_MEMORY_PATH.into(),
            "full avg10=1.00 avg60=0.00 avg300=0.00 total=1\n".into(),
        );
        assert_eq!(
            sample_with(&backend, 1, 2)
                .unwrap()
                .psi_full_avg10_centipercent,
            100
        );
    }

    #[test]
    fn zram_reports_raw_usage_ratios_at_79_and_80_percent() {
        let mut backend = valid_backend();
        // 7900/10000 is 79% of the live compressed-store limit; 800/1000 is
        // 80% of the swap slots.
        let report = sample_with(&backend, 1, 2).unwrap();
        assert_eq!(report.zram_mem_used_total * 100, report.zram_mem_limit * 79);
        assert_eq!(
            report.zram_swap_used_kib * 100,
            report.zram_swap_total_kib * 80
        );

        backend.files.insert(
            ZRAM_MM_STAT_PATH.into(),
            "0 0 8000 10000 0 0 0 0 0\n".into(),
        );
        backend
            .files
            .insert(ZRAM_IO_STAT_PATH.into(), "0 0 0 0\n".into());
        let report = sample_with(&backend, 1, 2).unwrap();
        assert_eq!(report.zram_mem_used_total * 100, report.zram_mem_limit * 80);
        assert_eq!(report.zram_failed_reads, 0);
        assert_eq!(report.zram_failed_writes, 0);
    }

    #[test]
    fn missing_zram_reports_inactive_with_zero_fields() {
        let mut backend = valid_backend();
        backend.files.insert(
            SWAPS_PATH.into(),
            "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n".into(),
        );
        backend.files.remove(ZRAM_MM_STAT_PATH);
        backend.files.remove(ZRAM_IO_STAT_PATH);
        let report = sample_with(&backend, 1, 2).unwrap();
        assert!(!report.zram_active);
        assert_eq!(report.zram_mem_used_total, 0);
        assert_eq!(report.zram_mem_limit, 0);
        assert_eq!(report.zram_swap_used_kib, 0);
        assert_eq!(report.zram_swap_total_kib, 0);
        assert_eq!(report.zram_failed_reads, 0);
        assert_eq!(report.zram_failed_writes, 0);
    }

    #[test]
    fn missing_or_mismatched_responder_reports_absent() {
        let mut backend = valid_backend();
        backend.responder = None;
        let report = sample_with(&backend, 1, 2).unwrap();
        assert!(!report.responder_present);
        assert_eq!(report.responder_pid, 0);
        assert_eq!(report.responder_start_time, 0);
        assert_eq!(report.responder_actions, 0);

        let mut wrong_comm = valid_backend();
        wrong_comm
            .files
            .insert("/proc/1234/comm".into(), "sleep\n".into());
        assert!(!sample_with(&wrong_comm, 1, 2).unwrap().responder_present);

        let mut recycled_pid = valid_backend();
        recycled_pid
            .files
            .insert("/proc/1234/stat".into(), earlyoom_stat(1234, 9999));
        assert!(!sample_with(&recycled_pid, 1, 2).unwrap().responder_present);

        let mut unprotected = valid_backend();
        unprotected
            .files
            .insert("/proc/1234/oom_score_adj".into(), "-100\n".into());
        assert!(!sample_with(&unprotected, 1, 2).unwrap().responder_present);

        // An unreadable or missing oom_score_adj cannot verify protection.
        let mut missing_score = valid_backend();
        missing_score.files.remove("/proc/1234/oom_score_adj");
        assert!(!sample_with(&missing_score, 1, 2).unwrap().responder_present);

        let mut empty_score = valid_backend();
        empty_score
            .files
            .insert("/proc/1234/oom_score_adj".into(), "\n".into());
        assert!(!sample_with(&empty_score, 1, 2).unwrap().responder_present);

        // A zombie or dead responder still has the same comm and starttime.
        for state in ["Z", "X", "x"] {
            let mut dead = valid_backend();
            dead.files.insert(
                "/proc/1234/stat".into(),
                format!("1234 (earlyoom) {state} {} 5678 0", "0 ".repeat(18)),
            );
            assert!(!sample_with(&dead, 1, 2).unwrap().responder_present);
        }

        let mut missing_log = valid_backend();
        missing_log.files.remove(EARLYOOM_LOG_PATH);
        assert!(!sample_with(&missing_log, 1, 2).unwrap().responder_present);
    }

    #[test]
    fn zero_zram_limits_are_reported_as_inactive_protection() {
        let mut backend = valid_backend();
        backend
            .files
            .insert(ZRAM_MM_STAT_PATH.into(), "0 0 0 0 0 0 0 0 0\n".into());
        let report = sample_with(&backend, 1, 2).unwrap();
        assert!(!report.zram_active);
        assert_eq!(report.zram_mem_used_total, 0);
        assert_eq!(report.zram_mem_limit, 0);

        let mut zero_slots = valid_backend();
        zero_slots.files.insert(
            SWAPS_PATH.into(),
            "Filename Type Size Used Priority\n/dev/zram0 partition 0 0 100\n".into(),
        );
        let report = sample_with(&zero_slots, 1, 2).unwrap();
        assert!(!report.zram_active);
        assert_eq!(report.zram_swap_used_kib, 0);
        assert_eq!(report.zram_swap_total_kib, 0);
    }

    #[test]
    fn oom_kill_and_balloon_counters_report_unavailable_flag() {
        let mut backend = valid_backend();
        let meminfo = backend
            .files
            .get(MEMINFO_PATH)
            .unwrap()
            .replace("Balloon:            1024 kB\n", "");
        backend.files.insert(MEMINFO_PATH.into(), meminfo);
        let report = sample_with(&backend, 1, 2).unwrap();
        assert!(!report.balloon_counters_valid);
        assert_eq!(report.nr_balloon_pages, 0);
        assert_eq!(report.oom_kill_count, 7);

        let mut no_migrate = valid_backend();
        no_migrate.files.insert(
            VMSTAT_PATH.into(),
            "oom_kill 0\nballoon_inflate 1\nballoon_deflate 0\n".into(),
        );
        let report = sample_with(&no_migrate, 1, 2).unwrap();
        assert_eq!(report.oom_kill_count, 0);
        assert!(!report.balloon_counters_valid);
        assert_eq!(report.inflate_pages, 1);
        assert_eq!(report.migration_pages, 0);
    }

    #[test]
    fn malformed_files_are_rejected_instead_of_defaulting() {
        let mut missing_mem = valid_backend();
        let meminfo = missing_mem
            .files
            .get(MEMINFO_PATH)
            .unwrap()
            .replace("MemAvailable:    3145728 kB\n", "");
        missing_mem.files.insert(MEMINFO_PATH.into(), meminfo);
        assert!(
            format!("{:#}", sample_with(&missing_mem, 1, 2).unwrap_err()).contains("MemAvailable")
        );

        let mut bad_unit = valid_backend();
        bad_unit.files.insert(
            MEMINFO_PATH.into(),
            "MemTotal: 1 MB\nMemAvailable: 1 kB\nAnonPages: 1 kB\nCached: 1 kB\nSReclaimable: 1 kB\n"
                .into(),
        );
        assert!(sample_with(&bad_unit, 1, 2).is_err());

        let mut bad_psi = valid_backend();
        bad_psi
            .files
            .insert(PRESSURE_MEMORY_PATH.into(), "full avg10=oops\n".into());
        assert!(sample_with(&bad_psi, 1, 2).is_err());

        let mut bad_mm = valid_backend();
        bad_mm
            .files
            .insert(ZRAM_MM_STAT_PATH.into(), "0 0 7900\n".into());
        assert!(sample_with(&bad_mm, 1, 2).is_err());
        bad_mm
            .files
            .insert(ZRAM_MM_STAT_PATH.into(), "0 0 x 10000 0 0 0 0 0\n".into());
        assert!(sample_with(&bad_mm, 1, 2).is_err());

        let mut missing_io = valid_backend();
        missing_io.files.remove(ZRAM_IO_STAT_PATH);
        assert!(sample_with(&missing_io, 1, 2).is_err());

        let mut bad_swaps = valid_backend();
        bad_swaps.files.insert(
            SWAPS_PATH.into(),
            "Filename Type Size Used Priority\n/dev/zram0 partition nope 1 100\n".into(),
        );
        assert!(sample_with(&bad_swaps, 1, 2).is_err());

        let mut bad_boot = valid_backend();
        bad_boot
            .files
            .insert(BOOT_ID_PATH.into(), "bad/id\n".into());
        assert!(sample_with(&bad_boot, 1, 2).is_err());
        bad_boot.files.insert(BOOT_ID_PATH.into(), "\n".into());
        assert!(sample_with(&bad_boot, 1, 2).is_err());
        bad_boot.files.insert(BOOT_ID_PATH.into(), "x".repeat(65));
        assert!(sample_with(&bad_boot, 1, 2).is_err());

        let mut bad_vmstat = valid_backend();
        bad_vmstat
            .files
            .insert(VMSTAT_PATH.into(), "balloon_inflate 1\n".into());
        assert!(sample_with(&bad_vmstat, 1, 2).is_err());
        bad_vmstat
            .files
            .insert(VMSTAT_PATH.into(), "oom_kill nope\n".into());
        assert!(sample_with(&bad_vmstat, 1, 2).is_err());
    }
}

/// Minimal valid fixture shared by the exec-listener tests.
#[cfg(test)]
pub(in crate::guest_init) mod test_fixture {
    use super::*;
    use std::collections::HashMap;

    pub(in crate::guest_init) struct FakeHealthBackend {
        files: HashMap<String, String>,
        responder: Option<EarlyResponderIdentity>,
    }

    impl HealthBackend for FakeHealthBackend {
        fn read(&self, path: &str) -> Result<String> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| anyhow!("fake backend has no {path}"))
        }

        fn early_responder(&self) -> Option<EarlyResponderIdentity> {
            self.responder
        }
    }

    pub(in crate::guest_init) fn valid_backend() -> FakeHealthBackend {
        let mut files = HashMap::new();
        files.insert(
            MEMINFO_PATH.into(),
            "MemTotal: 6291456 kB\nMemAvailable: 3145728 kB\nAnonPages: 1048576 kB\n\
             Cached: 204800 kB\nSReclaimable: 51200 kB\nBalloon: 1024 kB\n"
                .into(),
        );
        files.insert(
            PRESSURE_MEMORY_PATH.into(),
            "full avg10=0.50 avg60=0.00 avg300=0.00 total=1\n".into(),
        );
        files.insert(
            SWAPS_PATH.into(),
            "Filename Type Size Used Priority\n/dev/zram0 partition 1000 800 100\n".into(),
        );
        files.insert(
            ZRAM_MM_STAT_PATH.into(),
            "0 0 7900 10000 0 0 0 0 0\n".into(),
        );
        files.insert(ZRAM_IO_STAT_PATH.into(), "3 4 0 7\n".into());
        files.insert(
            VMSTAT_PATH.into(),
            "oom_kill 7\nballoon_inflate 12\nballoon_deflate 5\nballoon_migrate 2\n".into(),
        );
        files.insert(
            BOOT_ID_PATH.into(),
            "123e4567-e89b-12d3-a456-426614174000\n".into(),
        );
        files.insert("/proc/1234/comm".into(), "earlyoom\n".into());
        files.insert(
            "/proc/1234/stat".into(),
            format!("1234 (earlyoom) S {} 5678 0", "0 ".repeat(18)),
        );
        files.insert("/proc/1234/oom_score_adj".into(), "-1000\n".into());
        files.insert(
            EARLYOOM_LOG_PATH.into(),
            "sending SIGTERM to process 1090 uid 1000 \"presser\"\n".into(),
        );
        FakeHealthBackend {
            files,
            responder: Some(EarlyResponderIdentity {
                pid: 1234,
                start_time: 5678,
            }),
        }
    }
}
