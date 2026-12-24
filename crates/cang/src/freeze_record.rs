//! `--freeze-record`: pre-positioned host freeze recorder for a target machine
//! that freezes **completely** (SSH, console and guest PTY all dead).
//!
//! Nothing on the target can be run by an operator *during* such a freeze, and
//! a userspace journal is not flushed on a hard reset. This guard therefore runs
//! inside the `cang` parent process from just before VM start, samples once per
//! second and **syncs its own file to storage after every sample**
//! (`sync_all` on create, `sync_data` per record). A hard target freeze or reset
//! leaves every sample up to the freeze on `<task_dir>/freeze-record.log`.
//!
//! Two rules keep the recorder from becoming part of the hang:
//!
//! * **No child processes and no locks shared with VM threads.** Sampling only
//!   reads `/proc` and small status files with pure Rust. It never runs `ps` or
//!   `sh` per tick and never talks to the guest. `Drop` drops the stop channel
//!   and detaches the thread (`JoinHandle` dropped, never `join`ed in `Drop`) so
//!   launch teardown cannot hang even if the recorder's `sync_data` is blocked
//!   in a stalled block device.
//! * **Kernel evidence is mirrored into our synced file.** The guest kernel
//!   printk stream is already written by the helper to `helper.stderr.log`,
//!   which the kernel does not fsync for us. Each tick mirrors new kernel alert
//!   lines (and guest relay stall/bracket lines) into `freeze-record.log` before
//!   `sync_data`, so the guest's own last OOM/lockup/stall words are on storage
//!   even if journald's buffer was lost.
//!
//! `up_s` is `/proc/uptime` (guest-independent host uptime), which uses the same
//! clock as guest/kernel printk bracket timestamps. vmstat fields are recorded
//! as raw cumulative counters; differences between two rows give deltas.
//! Unavailable fields print `?`, never `0`.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use crate::runtime::session::task_control::read_registered_task;

const FILE_NAME: &str = "freeze-record.log";
const DEFAULT_INTERVAL: Duration = Duration::from_secs(1);
const MAX_KMSG_READ_PER_TICK: u64 = 64 * 1024;

pub(crate) struct FreezeRecorder {
    stop: Option<mpsc::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for FreezeRecorder {
    fn drop(&mut self) {
        // Deliberately never join here: the sampler may be inside sync_data on a
        // stuck block device, and launch teardown must not wait on it.
        drop(self.stop.take());
        drop(self.handle.take());
    }
}

impl FreezeRecorder {
    pub(crate) fn start(task_dir: &Path) -> Self {
        Self::start_with_roots(task_dir, Path::new("/proc"), DEFAULT_INTERVAL)
    }

    fn start_with_roots(task_dir: &Path, proc_root: &Path, interval: Duration) -> Self {
        let path = task_dir.join(FILE_NAME);
        let task_dir_owned = task_dir.to_path_buf();
        let proc_root_owned = proc_root.to_path_buf();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let handle = std::thread::Builder::new()
            .name("cang-freeze-recorder".to_owned())
            .spawn(move || {
                if let Err(err) =
                    run_loop(&path, &task_dir_owned, &proc_root_owned, interval, &stop_rx)
                {
                    eprintln!(
                        "cang: freeze recorder stopped on '{}': {err:#}",
                        path.display()
                    );
                }
            })
            .ok();
        Self {
            stop: Some(stop_tx),
            handle,
        }
    }

    #[cfg(test)]
    pub(crate) fn join_for_test(mut self) {
        drop(self.stop.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_loop(
    path: &Path,
    task_dir: &Path,
    proc_root: &Path,
    interval: Duration,
    stop_rx: &mpsc::Receiver<()>,
) -> std::io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    // Persist the directory entry before the loop's data-only syncs.
    file.sync_all()?;

    let header = format_header(proc_root, task_dir);
    writeln!(file, "{header}")?;
    file.sync_data()?;

    let mut worker_pid: Option<u32> = None;
    let mut kmsg_offset: u64 = 0;
    let mut last_balloon: Option<String> = None;
    let mut last_pump_state: Option<String> = None;

    loop {
        match stop_rx.recv_timeout(interval) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        if worker_pid.is_none()
            && let Ok(Some(record)) = read_registered_task(task_dir)
        {
            worker_pid = Some(record.process.pid);
        }

        let mut record = sample_line(proc_root, worker_pid);
        if let Ok(Some(balloon)) =
            read_status_if_changed(&task_dir.join("balloon.status"), &mut last_balloon)
        {
            record.push_str(&format!(" balloon={balloon}"));
        }
        if let Ok(Some(pump_state)) =
            read_status_if_changed(&task_dir.join("relay-pump.state"), &mut last_pump_state)
        {
            record.push_str(&format!(" pump_state={pump_state}"));
        }
        record.push('\n');
        file.write_all(record.as_bytes())?;

        // Mirror new alert lines from the guest kernel console into this file
        // *before* syncing, so one sync persists both this tick and the console
        // lines observed since the last tick.
        let kmsg_lines = read_new_alerts(&task_dir.join("helper.stderr.log"), &mut kmsg_offset);
        for line in kmsg_lines {
            writeln!(file, "KMSG {line}")?;
        }
        file.flush()?;
        let _ = file.sync_data();
    }
}

fn format_header(proc_root: &Path, task_dir: &Path) -> String {
    let read_trim = |path: &Path| {
        fs::read_to_string(path)
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|_| "?".to_owned())
    };
    format!(
        "HEADER freeze-record-v1 task_dir={} panic={} hung_timeout={} panic_on_oom={} \
         swappiness={} thp_enabled={} thp_defrag={} thp_shmem={} zram_disksize={} zram_mem_limit={}",
        task_dir.display(),
        read_trim(&proc_root.join("sys/kernel/panic")),
        read_trim(&proc_root.join("sys/kernel/hung_task_timeout_secs")),
        read_trim(&proc_root.join("sys/vm/panic_on_oom")),
        read_trim(&proc_root.join("sys/vm/swappiness")),
        read_trim(Path::new("/sys/kernel/mm/transparent_hugepage/enabled")),
        read_trim(Path::new("/sys/kernel/mm/transparent_hugepage/defrag")),
        read_trim(Path::new(
            "/sys/kernel/mm/transparent_hugepage/shmem_enabled"
        )),
        read_trim(Path::new("/sys/block/zram0/disksize")),
        read_trim(Path::new("/sys/block/zram0/mem_limit")),
    )
}

fn opt_str(v: Option<u64>) -> String {
    v.map_or_else(|| "?".to_owned(), |n| n.to_string())
}

fn sample_line(proc_root: &Path, worker_pid: Option<u32>) -> String {
    let read = |rel: &str| fs::read_to_string(proc_root.join(rel)).ok();

    let uptime = read("uptime")
        .and_then(|s| s.split_whitespace().next().map(str::to_owned))
        .unwrap_or_else(|| "?".to_owned());

    let meminfo = read("meminfo").unwrap_or_default();
    let ki = |key: &str| kv_kib(&meminfo, key);
    let avail_mib = ki("MemAvailable").map(|k| k / 1024);
    let free_mib = ki("MemFree").map(|k| k / 1024);
    let swap_total_mib = ki("SwapTotal").map(|k| k / 1024);
    let swap_free_mib = ki("SwapFree").map(|k| k / 1024);
    let dirty_mib = ki("Dirty").map(|k| k / 1024);
    let wb_mib = ki("Writeback").map(|k| k / 1024);

    let psi_mem = read("pressure/memory").unwrap_or_default();
    let psi_cpu = read("pressure/cpu").unwrap_or_default();
    let psi_io = read("pressure/io").unwrap_or_default();
    let psi = |text: &str, prefix: &str| -> String {
        text.lines()
            .find(|l| l.starts_with(prefix))
            .and_then(|l| l.split_whitespace().find_map(|t| t.strip_prefix("avg10=")))
            .unwrap_or("?")
            .to_owned()
    };

    let vmstat = read("vmstat").unwrap_or_default();
    let vm = |key: &str| -> String {
        vmstat
            .lines()
            .find_map(|l| {
                let mut w = l.split_whitespace();
                if w.next() == Some(key) {
                    w.next().map(str::to_owned)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "?".to_owned())
    };

    let mut line = format!(
        "SAMPLE up_s={uptime} avail_mib={} free_mib={} swap_total_mib={} swap_free_mib={} \
         dirty_mib={} wb_mib={} psi_mem_some={} psi_mem_full={} psi_cpu_some={} psi_io_some={} \
         scan_d={} steal_d={} swpin={} swpout={} astall={} cstall={} oom_kill={}",
        fmt_opt_mib(avail_mib),
        fmt_opt_mib(free_mib),
        fmt_opt_mib(swap_total_mib),
        fmt_opt_mib(swap_free_mib),
        fmt_opt_mib(dirty_mib),
        fmt_opt_mib(wb_mib),
        psi(&psi_mem, "some "),
        psi(&psi_mem, "full "),
        psi(&psi_cpu, "some "),
        psi(&psi_io, "some "),
        vm("pgscan_direct"),
        vm("pgsteal_direct"),
        vm("pswpin"),
        vm("pswpout"),
        vm("allocstall_normal"),
        vm("compact_stall"),
        vm("oom_kill"),
    );

    if let Some(pid) = worker_pid {
        let base = format!("{pid}");
        let rollup = read(&format!("{base}/smaps_rollup")).unwrap_or_default();
        let rss_kb = kv_kib(&rollup, "Rss");
        let anon_kb = kv_kib(&rollup, "Anonymous");
        let swap_kb = kv_kib(&rollup, "Swap");
        let huge_kb = kv_kib(&rollup, "AnonHugePages");

        let (th_d, th_r, th_n) = worker_thread_states(proc_root, pid);
        line.push_str(&format!(
            " w_pid={pid} w_rss_mib={} w_anon_mib={} w_swap_mib={} w_huge_mib={} th_n={th_n} th_D={th_d} th_R={th_r}",
            fmt_opt_mib(rss_kb.map(|k| k / 1024)),
            fmt_opt_mib(anon_kb.map(|k| k / 1024)),
            fmt_opt_mib(swap_kb.map(|k| k / 1024)),
            fmt_opt_mib(huge_kb.map(|k| k / 1024)),
        ));
    } else {
        line.push_str(" w_pid=?");
    }
    line
}

fn fmt_opt_mib(v: Option<u64>) -> String {
    opt_str(v)
}

fn kv_kib(text: &str, key: &str) -> Option<u64> {
    for line in text.lines() {
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        let Some(after_colon) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        if let Ok(value) = after_colon.split_whitespace().next()?.parse::<u64>() {
            return Some(value);
        }
    }
    None
}

fn worker_thread_states(proc_root: &Path, pid: u32) -> (usize, usize, usize) {
    let task_dir = proc_root.join(pid.to_string()).join("task");
    let mut d = 0usize;
    let mut r = 0usize;
    let mut total = 0usize;
    if let Ok(entries) = fs::read_dir(task_dir) {
        for entry in entries.flatten() {
            if let Ok(stat) = fs::read_to_string(entry.path().join("stat"))
                && let Some(state) = stat
                    .rfind(')')
                    .and_then(|i| stat.get(i + 1..))
                    .and_then(|s| s.trim_start().chars().next())
            {
                total += 1;
                if state == 'D' {
                    d += 1;
                } else if state == 'R' {
                    r += 1;
                }
            }
        }
    }
    (d, r, total)
}

fn read_status_if_changed(
    path: &Path,
    previous: &mut Option<String>,
) -> std::io::Result<Option<String>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            *previous = None;
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let compact: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(400)
        .collect();
    if previous.as_deref() == Some(compact.as_str()) {
        return Ok(None);
    }
    *previous = Some(compact.clone());
    Ok(Some(compact))
}

fn is_alert_line(lower: &str) -> bool {
    lower.contains("out of memory")
        || lower.contains("killed process")
        || lower.contains("oom-killer")
        || lower.contains("lockup")
        || lower.contains("rcu") && (lower.contains("stall") || lower.contains("self-detected"))
        || lower.contains("hung task")
        || lower.contains("blocked for more than")
        || lower.contains("panic")
        || lower.contains("write-error on swap")
        || lower.contains("bug:")
        || lower.contains("relay: stall")
        || lower.contains("closing console port")
        || lower.contains("calling open(")
}

fn read_new_alerts(path: &Path, offset: &mut u64) -> Vec<String> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len < *offset {
        *offset = 0;
    }
    if len == *offset {
        return Vec::new();
    }
    if file.seek(SeekFrom::Start(*offset)).is_err() {
        return Vec::new();
    }
    let mut limited = file.take(MAX_KMSG_READ_PER_TICK);
    let mut buf = Vec::new();
    if limited.read_to_end(&mut buf).is_err() || buf.is_empty() {
        return Vec::new();
    }
    *offset += buf.len() as u64;
    let text = String::from_utf8_lossy(&buf);
    let mut out = Vec::new();
    for line in text.lines() {
        if !is_alert_line(&line.to_ascii_lowercase()) {
            continue;
        }
        let mut short: String = line.trim().chars().take(240).collect();
        if line.trim().chars().count() > 240 {
            short.push_str("...");
        }
        out.push(short);
        if out.len() >= 200 {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_psi_and_smaps_parsers_read_fields() {
        let meminfo = "MemTotal: 52428800 kB\nMemFree: 3570688 kB\nMemAvailable: 7740520 kB\n";
        assert_eq!(kv_kib(meminfo, "MemAvailable"), Some(7_740_520));
        assert_eq!(kv_kib(meminfo, "SwapFree"), None);

        let rollup =
            "Rss:            40796160 kB\nAnonymous:      2097152 kB\nSwap:                 0 kB\n";
        assert_eq!(kv_kib(rollup, "Rss"), Some(40_796_160));
        assert_eq!(kv_kib(rollup, "Anonymous"), Some(2_097_152));
    }

    #[test]
    fn alert_filter_matches_kernel_and_relay_signals_only() {
        assert!(is_alert_line(
            "kernel: out of memory: killed process 1884"
                .to_ascii_lowercase()
                .as_str()
        ));
        assert!(is_alert_line("watchdog: bug: soft lockup - cpu#2 stuck"));
        assert!(is_alert_line(
            "relay: stall stage=handle op=15(15) unique=9"
        ));
        assert!(is_alert_line("relay: closing console port handles"));
        assert!(!is_alert_line("compiling serde v1.0"));
        assert!(!is_alert_line("guest boot complete"));
    }

    #[test]
    fn recorder_writes_and_syncs_samples_and_mirrors_new_alerts_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let task_dir = dir.path().join("task");
        let proc_root = dir.path().join("proc");
        fs::create_dir_all(&task_dir).expect("task dir");
        fs::create_dir_all(proc_root.join("pressure")).expect("pressure dir");
        fs::write(proc_root.join("uptime"), "123.45 678.90\n").expect("uptime");
        fs::write(
            proc_root.join("meminfo"),
            "MemAvailable: 7740520 kB\nMemFree: 3570688 kB\nSwapTotal: 33450 kB\nSwapFree: 33426 kB\n",
        )
        .expect("meminfo");
        fs::write(
            proc_root.join("pressure/memory"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=1\n",
        )
        .expect("psi mem");
        fs::write(
            proc_root.join("pressure/cpu"),
            "some avg10=12.50 avg60=5.0 avg300=1.0 total=1\n",
        )
        .expect("psi cpu");
        fs::write(
            proc_root.join("pressure/io"),
            "some avg10=3.25 avg60=1.0 avg300=0.2 total=1\n",
        )
        .expect("psi io");
        fs::write(
            proc_root.join("vmstat"),
            "pgscan_direct 123\npswpout 45\noom_kill 0\nallocstall_normal 2\ncompact_stall 7\n",
        )
        .expect("vmstat");
        fs::write(
            task_dir.join("helper.stderr.log"),
            "normal boot line\nkernel: Out of memory: Killed process 999 (presser)\n",
        )
        .expect("kmsg");

        let recorder =
            FreezeRecorder::start_with_roots(&task_dir, &proc_root, Duration::from_millis(80));
        std::thread::sleep(Duration::from_millis(350));
        // Drop detaches without blocking; file already has samples on disk.
        let path = task_dir.join(FILE_NAME);
        drop(recorder);
        std::thread::sleep(Duration::from_millis(150));

        let text = fs::read_to_string(&path).expect("freeze record readable");
        assert!(text.starts_with("HEADER freeze-record-v1"), "{text}");
        let sample_count = text.lines().filter(|l| l.starts_with("SAMPLE ")).count();
        assert!(sample_count >= 2, "expected multiple samples: {text}");
        assert!(text.contains("up_s=123.45"), "{text}");
        assert!(text.contains("avail_mib=7559"), "{text}");
        assert!(text.contains("psi_cpu_some=12.50"), "{text}");
        assert!(text.contains("scan_d=123"), "{text}");
        assert!(text.contains("oom_kill=0"), "{text}");

        let mirrored = text
            .lines()
            .filter(|l| l.starts_with("KMSG ") && l.contains("Killed process 999"))
            .count();
        assert_eq!(mirrored, 1, "alert must be mirrored once, got: {text}");
        assert!(
            !text.contains("normal boot line"),
            "non-alert line mirrored: {text}"
        );
    }

    #[test]
    fn real_proc_sampler_runs_without_vm_or_extra_processes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let recorder = FreezeRecorder::start_with_roots(
            dir.path(),
            Path::new("/proc"),
            Duration::from_millis(50),
        );
        std::thread::sleep(Duration::from_millis(220));
        recorder.join_for_test();
        let text = fs::read_to_string(dir.path().join(FILE_NAME)).expect("read log");
        let line = text
            .lines()
            .find(|l| l.starts_with("SAMPLE "))
            .expect("sample line");
        assert!(line.contains("psi_mem_full="), "{line}");
        assert!(line.contains("swpout="), "{line}");
        assert!(line.contains("cstall="), "{line}");
    }
}
