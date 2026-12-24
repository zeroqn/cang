//! `cang doctor TASK`: read-only freeze triage for one active task.
//!
//! Built for a launch whose guest PTY or host FUSE view has stopped answering.
//! It combines three evidence sources that do not depend on the guest PTY:
//!
//! 1. Host task-directory state and kernel console log (`helper.stderr.log`,
//!    present on `--preserve-debug` or detached runs). Kernel printk reaches
//!    this file even when guest userspace is stuck, so OOM kills, zram write
//!    errors, lockups and panics are visible without running `dmesg` inside the
//!    guest (which `dmesg_restrict=1` forbids for the `dev` user `cang exec`
//!    runs as).
//! 2. Host `/proc` thread states and `wchan` for the VM worker and the relay
//!    pump. Both belong to the caller's host uid, so `wchan` is readable here
//!    (unlike root relay threads inside the guest, whose `wchan` reads `0` to a
//!    `dev` caller).
//! 3. One deadline-bounded exec probe reading only `/proc` and `/sys` (never
//!    `/workspace` or the host FUSE mount), sampling PSI, `vmstat` and zram
//!    counters 5 s apart, plus relay thread states and a `D`-state census. Both
//!    poll timeouts and read/write timeouts are capped by the remaining
//!    budget (`exec::exec_probe_bounded`), and the guest command also carries
//!    its own `timeout -k` so guest-side work is bounded too.
//!
//! Hints at the end are labelled `hint:`: they summarise evidence and name the
//! next discriminator, never a proven root cause. No VM or mount state is
//! modified. Exit status is 0 when triage completed (even on exec timeout) and
//! 1 when the task could not be resolved.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use cang_exec_protocol::PROTOCOL_VERSION;

use crate::runtime::session::exec::{ProbeExecStatus, exec_probe_bounded};
use crate::runtime::session::task_control::{list_records, resolve_task_selector};

pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 20;
const MAX_PROBE_OUTPUT: usize = 256 * 1024;
const MAX_LOG_TAIL_BYTES: u64 = 512 * 1024;
const MAX_STATUS_BYTES: u64 = 8 * 1024;

/// Guest probe: one 5 s window over PSI, vmstat, zram and thread states.
/// Reads only `/proc` and `/sys`. `cang-guest-rel*` matches the 15-byte
/// `TASK_COMM_LEN` truncation of `cang-guest-relay`.
const GUEST_PROBE_SCRIPT: &str = r#"rt() {
  for c in /proc/[0-9]*/comm; do
    n=$(cat "$c" 2>/dev/null) || continue
    case "$n" in cang-guest-rel*)
      p=${c%/comm}
      for t in "$p"/task/*; do
        st=$(cat "$t/stat" 2>/dev/null) || continue; r=${st##*) }; set -- $r
        w=$(cat "$t/wchan" 2>/dev/null); echo "tid=${t##*/} st=$1 u=${12} s=${13} w=$w"
      done;;
    esac
  done
}
echo "== uptime"; cat /proc/uptime; cat /proc/sys/kernel/dmesg_restrict
echo "== psi1"; cat /proc/pressure/memory
echo "== mem1"; grep -E "^(MemAvailable|SwapFree):" /proc/meminfo
echo "== zram1"; cat /sys/block/zram0/mm_stat 2>/dev/null
echo "== vm1"; grep -E "^(pgscan_direct|pgsteal_direct|pswpout|pswpin|allocstall_normal) " /proc/vmstat
echo "== rt1"; rt
echo "== dstate"; for s in /proc/[0-9]*/stat; do
  st=$(cat "$s" 2>/dev/null) || continue; r=${st##*) }; set -- $r
  [ "$1" = "D" ] || continue
  d=${s%/stat}; w=$(cat "$d/wchan" 2>/dev/null); c=${st#*(}; c=${c%)*}
  echo "pid=${d#/proc/} w=$w c=$c"
done
sleep 5
echo "== psi2"; cat /proc/pressure/memory
echo "== vm2"; grep -E "^(pgscan_direct|pgsteal_direct|pswpout|pswpin|allocstall_normal) " /proc/vmstat
echo "== rt2"; rt
"#;

pub(crate) fn run(task_selector: &str, timeout_secs: u64) -> ExitCode {
    match run_triage(task_selector, timeout_secs) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("cang: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn run_triage(task_selector: &str, timeout_secs: u64) -> anyhow::Result<()> {
    let app_dir = crate::runtime::session::app_dir_for_current_workspace()?;
    let records = list_records(&app_dir)?;
    let record = resolve_task_selector(&records, task_selector)?;

    let proc_root = Path::new("/proc");
    println!(
        "cang doctor: guest freeze triage for task '{}'",
        record.task_id
    );
    println!(
        "task_dir={} worker_pid={}",
        record.task_dir.display(),
        record.process.pid
    );
    println!(
        "resolution rule matches `cang exec` (workspace state layout: {})",
        app_dir.display()
    );

    println!("\n== task status files ==");
    for name in ["relay-pump.state", "balloon.status"] {
        let path = record.task_dir.join(name);
        match read_capped(&path, MAX_STATUS_BYTES) {
            Ok(text) => println!("{name}:\n{}", text.trim_end()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                println!("{name}: absent");
            }
            Err(err) => println!("{name}: unreadable ({err})"),
        }
    }

    println!("\n== kernel console log ==");
    let log_scan = match find_helper_logs(&record.task_dir).first() {
        Some(path) => match tail_of_file(path, MAX_LOG_TAIL_BYTES) {
            Ok(text) => {
                let scan = scan_kernel_log(&text);
                println!(
                    "log={} scanned_last_bytes={} counts panic={} soft_lockup={} hard_lockup={} \
                     rcu_stall={} hung_task={} oom={} swap_write_error={} bug={}",
                    path.display(),
                    text.len(),
                    scan.counts.panic,
                    scan.counts.soft_lockup,
                    scan.counts.hard_lockup,
                    scan.counts.rcu_stall,
                    scan.counts.hung_task,
                    scan.counts.oom,
                    scan.counts.swap_write_error,
                    scan.counts.bug
                );
                if !scan.matched_tail.is_empty() {
                    println!("last matching lines:");
                    for line in &scan.matched_tail {
                        println!("  {line}");
                    }
                }
                println!("last non-empty log lines:");
                for line in &scan.last_lines {
                    println!("  {line}");
                }
                Some(scan)
            }
            Err(err) => {
                println!("could not read '{}': {err}", path.display());
                None
            }
        },
        None => {
            println!(
                "no helper.stderr.log in '{}'; normal foreground launches mediate or delete helper \
                 stderr. Use `cang --preserve-debug` next run and check launch stderr for relay-pump STALL lines.",
                record.task_dir.display()
            );
            None
        }
    };

    let record_log = record.task_dir.join("freeze-record.log");
    if record_log.exists() {
        println!("\n== freeze-record.log tail ==");
        match tail_of_file(&record_log, 32 * 1024) {
            Ok(text) => {
                let lines: Vec<&str> = text.lines().collect();
                let start = lines.len().saturating_sub(20);
                for line in &lines[start..] {
                    println!("{line}");
                }
            }
            Err(err) => println!("could not read '{}': {err}", record_log.display()),
        }
    }

    println!("\n== host process thread states ==");
    let worker_threads = read_threads(proc_root, record.process.pid);
    if worker_threads.is_empty() {
        println!(
            "worker pid {} has no readable threads (exited or /proc inaccessible)",
            record.process.pid
        );
    } else {
        println!(
            "worker pid {} thread groups (state/wchan):",
            record.process.pid
        );
        for line in group_thread_states(&worker_threads, 12) {
            println!("  {line}");
        }
    }

    let state_file = record.task_dir.join("relay-pump.state");
    let pump_pids = find_pump_pids(proc_root, &state_file);
    if pump_pids.is_empty() {
        println!(
            "no relay-pump process matched state-file arg '{}' (not a relay launch, or pump exited)",
            state_file.display()
        );
    }
    for pid in pump_pids {
        let threads = read_threads(proc_root, pid);
        println!("relay-pump pid {pid} threads:");
        for thread in threads.iter().take(64) {
            println!(
                "  tid={} comm={} state={} wchan={} ticks={}",
                thread.tid, thread.comm, thread.state, thread.wchan, thread.ticks
            );
        }
    }

    println!("\n== guest exec probe ==");
    let budget = Duration::from_secs(timeout_secs.max(3));
    let mut probe_status = None;
    let mut probe_summary = None;
    match &record.exec {
        None => println!("task has no exec socket; relaunch with a current cang version"),
        Some(exec) if exec.protocol_version != PROTOCOL_VERSION => {
            println!(
                "exec protocol mismatch: host {PROTOCOL_VERSION} vs task {}",
                exec.protocol_version
            );
        }
        Some(exec) => {
            let inner_timeout = timeout_secs.max(6).saturating_sub(4).max(2);
            let argv = vec![
                "timeout".to_owned(),
                "-k".to_owned(),
                "2".to_owned(),
                inner_timeout.to_string(),
                "sh".to_owned(),
                "-c".to_owned(),
                GUEST_PROBE_SCRIPT.to_owned(),
            ];
            let result = exec_probe_bounded(
                &exec.socket,
                PROTOCOL_VERSION,
                argv,
                budget,
                MAX_PROBE_OUTPUT,
            );
            let status_name = match result.status {
                ProbeExecStatus::Finished => "finished",
                ProbeExecStatus::TimedOut => "timed-out",
                ProbeExecStatus::Closed => "closed",
                ProbeExecStatus::Error => "error",
            };
            println!(
                "status={status_name} elapsed_ms={} exit_code={} truncated={}",
                result.elapsed_ms,
                result
                    .exit_code
                    .map_or_else(|| "?".to_owned(), |c| c.to_string()),
                result.truncated
            );
            if let Some(message) = &result.message {
                println!("message={message}");
            }
            if !result.stdout.is_empty() {
                println!("stdout:\n{}", result.stdout.trim_end());
            }
            if !result.stderr.is_empty() {
                println!("stderr:\n{}", result.stderr.trim_end());
            }
            if result.status == ProbeExecStatus::Finished {
                probe_summary = Some(summarize_probe(&result.stdout));
            }
            probe_status = Some(result.status);
        }
    }

    println!("\n== triage hints ==");
    let hints = build_hints(
        probe_status.map(|status| (status, timeout_secs)),
        probe_summary.as_ref(),
        log_scan.as_ref(),
    );
    for hint in hints {
        println!("hint: {hint}");
    }
    Ok(())
}

fn read_capped(path: &Path, max: u64) -> std::io::Result<String> {
    let file = File::open(path)?;
    let mut limited = file.take(max);
    let mut buf = Vec::new();
    limited.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn tail_of_file(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len > max_bytes {
        file.seek(SeekFrom::End(-(max_bytes as i64)))?;
    }
    let mut buf = Vec::new();
    file.take(max_bytes).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn short_line(line: &str, max_chars: usize) -> String {
    let trimmed = line.trim_end();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

fn find_helper_logs(task_dir: &Path) -> Vec<PathBuf> {
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let Ok(entries) = fs::read_dir(task_dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let matches_name = name == "helper.stderr.log"
            || name.ends_with(".helper.stderr.log")
            || (name.contains("helper") && name.ends_with(".stderr.log"));
        if !matches_name || !path.is_file() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        candidates.push((mtime, path));
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    candidates.into_iter().map(|(_, p)| p).take(2).collect()
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct LogCounts {
    pub panic: usize,
    pub soft_lockup: usize,
    pub hard_lockup: usize,
    pub rcu_stall: usize,
    pub hung_task: usize,
    pub oom: usize,
    pub swap_write_error: usize,
    pub bug: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct LogScan {
    pub counts: LogCounts,
    pub matched_tail: Vec<String>,
    pub last_lines: Vec<String>,
}

/// Classify kernel printk lines. Categories can overlap on one line;
/// `matched_tail` holds the last 12 matching lines in input order.
pub(crate) fn scan_kernel_log(text: &str) -> LogScan {
    let mut scan = LogScan::default();
    let mut matched: VecDeque<String> = VecDeque::new();
    let mut last: VecDeque<String> = VecDeque::new();
    for line in text.lines() {
        let short = short_line(line, 220);
        if !short.is_empty() {
            if last.len() == 12 {
                last.pop_front();
            }
            last.push_back(short.clone());
        }
        let lower = line.to_ascii_lowercase();
        let mut is_match = false;
        if lower.contains("kernel panic") || lower.contains("panic - not syncing") {
            scan.counts.panic += 1;
            is_match = true;
        }
        if lower.contains("soft lockup") {
            scan.counts.soft_lockup += 1;
            is_match = true;
        }
        if lower.contains("hard lockup") {
            scan.counts.hard_lockup += 1;
            is_match = true;
        }
        if lower.contains("rcu") && (lower.contains("stall") || lower.contains("self-detected")) {
            scan.counts.rcu_stall += 1;
            is_match = true;
        }
        if lower.contains("hung task") || lower.contains("blocked for more than") {
            scan.counts.hung_task += 1;
            is_match = true;
        }
        if lower.contains("out of memory") || lower.contains("killed process") {
            scan.counts.oom += 1;
            is_match = true;
        }
        if lower.contains("write-error on swap") {
            scan.counts.swap_write_error += 1;
            is_match = true;
        }
        if lower.contains("bug:") {
            scan.counts.bug += 1;
            is_match = true;
        }
        if is_match {
            if matched.len() == 12 {
                matched.pop_front();
            }
            matched.push_back(short);
        }
    }
    scan.matched_tail = matched.into_iter().collect();
    scan.last_lines = last.into_iter().collect();
    scan
}

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct ProbeSummary {
    pub psi_full_1: Option<f64>,
    pub psi_full_2: Option<f64>,
    pub d_pgscan_direct: Option<u64>,
    pub d_pswpout: Option<u64>,
    pub zram_at_limit: bool,
    pub d_tasks: usize,
}

fn sections(stdout: &str) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for line in stdout.lines() {
        if let Some(title) = line.strip_prefix("== ") {
            out.push((title.trim().to_owned(), Vec::new()));
        } else if let Some((_, body)) = out.last_mut() {
            body.push(line.to_owned());
        }
    }
    out
}

fn parse_psi_full(lines: &[String]) -> Option<f64> {
    let line = lines.iter().find(|l| l.starts_with("full "))?;
    for token in line.split_whitespace() {
        if let Some(v) = token.strip_prefix("avg10=") {
            return v.parse().ok();
        }
    }
    None
}

fn parse_vm_counter(lines: &[String], key: &str) -> Option<u64> {
    for line in lines {
        let mut words = line.split_whitespace();
        if words.next() == Some(key) {
            return words.next()?.parse().ok();
        }
    }
    None
}

/// Columns of `/sys/block/zram0/mm_stat`: 1 orig, 2 compr, 3 `mem_used_total`,
/// 4 `mem_limit` in bytes. `limit == 0` means no limit configured.
fn zram_at_limit_line(line: &str) -> bool {
    let mut words = line.split_whitespace();
    let mut nums = Vec::new();
    for _ in 0..4 {
        match words.next().and_then(|w| w.parse::<u64>().ok()) {
            Some(n) => nums.push(n),
            None => return false,
        }
    }
    nums[3] > 0 && nums[2] >= nums[3]
}

pub(crate) fn summarize_probe(stdout: &str) -> ProbeSummary {
    let secs = sections(stdout);
    let find = |name: &str| {
        secs.iter()
            .find(|(t, _)| t == name)
            .map(|(_, b)| b.clone())
            .unwrap_or_default()
    };

    let psi_full_1 = parse_psi_full(&find("psi1"));
    let psi_full_2 = parse_psi_full(&find("psi2"));
    let vm1 = find("vm1");
    let vm2 = find("vm2");
    let d_pgscan_direct = parse_vm_counter(&vm1, "pgscan_direct")
        .zip(parse_vm_counter(&vm2, "pgscan_direct"))
        .map(|(a, b)| b.saturating_sub(a));
    let d_pswpout = parse_vm_counter(&vm1, "pswpout")
        .zip(parse_vm_counter(&vm2, "pswpout"))
        .map(|(a, b)| b.saturating_sub(a));
    let zram1 = find("zram1");
    let zram_at_limit = zram1.first().is_some_and(|l| zram_at_limit_line(l));
    let d_tasks = find("dstate")
        .iter()
        .filter(|l| !l.trim().is_empty())
        .count();

    ProbeSummary {
        psi_full_1,
        psi_full_2,
        d_pgscan_direct,
        d_pswpout,
        zram_at_limit,
        d_tasks,
    }
}

pub(crate) fn build_hints(
    exec: Option<(ProbeExecStatus, u64)>,
    probe: Option<&ProbeSummary>,
    log: Option<&LogScan>,
) -> Vec<String> {
    let mut hints = Vec::new();
    if let Some(scan) = log {
        if scan.counts.panic > 0
            || scan.counts.soft_lockup > 0
            || scan.counts.hard_lockup > 0
            || scan.counts.rcu_stall > 0
            || scan.counts.bug > 0
        {
            hints.push(
                "kernel console log has panic/lockup/BUG lines (matched lines above); read their stack traces for __send_control_msg or port_fops before blaming memory"
                    .to_owned(),
            );
        }
        if scan.counts.oom > 0 || scan.counts.swap_write_error > 0 {
            hints.push(
                "kernel console log has OOM kills or swap-device write errors, which is the zram mem_limit refusal signature"
                    .to_owned(),
            );
        }
    }

    match exec {
        None => hints.push(
            "guest exec probe did not run; rely on kernel console log and host thread states above"
                .to_owned(),
        ),
        Some((ProbeExecStatus::TimedOut, secs)) => hints.push(format!(
            "exec probe did not return within {secs}s; timeout alone does not prove a guest kernel freeze because the host exec transport can also stall - cross-check lockup/panic lines in the kernel log and pump thread states above"
        )),
        Some((ProbeExecStatus::Closed | ProbeExecStatus::Error, _)) => hints.push(
            "exec connection failed or closed early; check worker thread states and kernel console log above"
                .to_owned(),
        ),
        Some((ProbeExecStatus::Finished, _)) => {
            let pressure = probe.is_some_and(|p| {
                p.zram_at_limit
                    || p.psi_full_2.is_some_and(|v| v >= 5.0)
                    || p.d_pgscan_direct.is_some_and(|d| d >= 20_000)
            });
            hints.push("exec probe answered, so guest userspace still schedules".to_owned());
            if pressure {
                hints.push(
                    "probe window carries memory reclaim or zram-limit evidence (psi_full / d_pgscan_direct / zram_at_limit) - consistent with multi-second pressure stalls"
                        .to_owned(),
                );
            }
            match probe {
                Some(p) if p.d_tasks > 0 => hints.push(format!(
                    "{} guest task(s) sit in D state (== dstate above); shared w= wchan values name the kernel wait site",
                    p.d_tasks
                )),
                Some(_) => hints.push(
                    "no D-state task and no memory wall in the probe window; if PTY is still frozen, inspect the PTY/attach path on the host rather than guest RAM"
                        .to_owned(),
                ),
                None => {}
            }
        }
    }
    hints
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ThreadInfo {
    pub tid: u32,
    pub comm: String,
    pub state: char,
    pub ticks: u64,
    pub wchan: String,
}

fn parse_proc_stat(text: &str) -> Option<(char, u64)> {
    let close = text.rfind(')')?;
    let rest = text.get(close + 1..)?.trim();
    let parts: Vec<&str> = rest.split_whitespace().collect();
    let state = parts.first()?.chars().next()?;
    let utime: u64 = parts.get(11)?.parse().ok()?;
    let stime: u64 = parts.get(12)?.parse().ok()?;
    Some((state, utime.saturating_add(stime)))
}

fn read_threads(proc_root: &Path, pid: u32) -> Vec<ThreadInfo> {
    let task_dir = proc_root.join(pid.to_string()).join("task");
    let Ok(entries) = fs::read_dir(task_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(tid) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Some(stat) = fs::read_to_string(path.join("stat")).ok() else {
            continue;
        };
        let Some((state, ticks)) = parse_proc_stat(&stat) else {
            continue;
        };
        let comm = fs::read_to_string(path.join("comm"))
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|_| "?".to_owned());
        let wchan = fs::read_to_string(path.join("wchan"))
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|_| "?".to_owned());
        let wchan = if wchan.is_empty() {
            "0".to_owned()
        } else {
            wchan
        };
        out.push(ThreadInfo {
            tid,
            comm,
            state,
            ticks,
            wchan,
        });
    }
    out.sort_by_key(|t| t.tid);
    out
}

fn group_thread_states(threads: &[ThreadInfo], limit: usize) -> Vec<String> {
    let mut groups: BTreeMap<(char, String), Vec<u32>> = BTreeMap::new();
    for thread in threads {
        groups
            .entry((thread.state, thread.wchan.clone()))
            .or_default()
            .push(thread.tid);
    }
    let mut rows: Vec<((char, String), Vec<u32>)> = groups.into_iter().collect();
    rows.sort_by_key(|(_, tids)| std::cmp::Reverse(tids.len()));
    rows.into_iter()
        .take(limit)
        .map(|((state, wchan), tids)| {
            let examples: Vec<String> = tids.iter().take(6).map(|t| t.to_string()).collect();
            format!(
                "state={state} wchan={wchan} count={} example_tids={}",
                tids.len(),
                examples.join(",")
            )
        })
        .collect()
}

/// Match pump argv's `--state-file <task_dir>/relay-pump.state` pair. Unique
/// per task, and excludes this doctor process's own pid.
fn has_state_file_arg(cmdline: &[u8], state_file: &Path) -> bool {
    let target = state_file.as_os_str().as_bytes();
    let args: Vec<&[u8]> = cmdline
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .collect();
    args.windows(2)
        .any(|pair| pair[0] == b"--state-file" && pair[1] == target)
}

fn find_pump_pids(proc_root: &Path, state_file: &Path) -> Vec<u32> {
    let self_pid = std::process::id();
    let Ok(entries) = fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        if let Ok(cmdline) = fs::read(entry.path().join("cmdline"))
            && has_state_file_arg(&cmdline, state_file)
        {
            out.push(pid);
        }
    }
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_log_scan_counts_real_kernel_formats_and_keeps_tail() {
        let text = "[12:00:01.0 INFO init_or_kernel] boot ok\n\
                    [12:00:02.0 ERROR init_or_kernel] [   70.45] Write-error on swap-device (253:0:2187264)\n\
                    [12:00:04.0 ERROR init_or_kernel] [   72.08] Out of memory: Killed process 22619 (presser) total-vm:10493096kB\n\
                    [12:00:05.0 ERROR init_or_kernel] watchdog: BUG: soft lockup - CPU#3 stuck for 22s!\n\
                    [12:00:05.2 ERROR init_or_kernel] rcu: INFO: rcu_preempt self-detected stall on CPU\n";
        let scan = scan_kernel_log(text);
        assert_eq!(scan.counts.swap_write_error, 1);
        assert_eq!(scan.counts.oom, 1);
        assert_eq!(scan.counts.soft_lockup, 1);
        assert_eq!(scan.counts.rcu_stall, 1);
        assert_eq!(scan.counts.panic, 0);
        assert_eq!(scan.matched_tail.len(), 4);
        assert_eq!(scan.last_lines.len(), 5);
        assert!(scan.last_lines[0].contains("boot ok"));

        let many = "Out of memory: Killed process 1 (x)\n".repeat(30);
        let scan2 = scan_kernel_log(&many);
        assert_eq!(scan2.counts.oom, 30);
        assert_eq!(scan2.matched_tail.len(), 12);
    }

    #[test]
    fn probe_summary_parses_pressure_zram_and_dstate() {
        let stdout = "== uptime\n100.0 200.0\n1\n\
                      == psi1\nsome avg10=0.10 avg60=0.01 avg300=0.00 total=10\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n\
                      == zram1\n1282273280 1029930513 1031000064 1031000064 1031028736 58254 0 251003 251003\n\
                      == vm1\npgscan_direct 970912\npswpout 2209659\n\
                      == dstate\npid=10 w=0 c=x\npid=11 w=folio_wait_bit_common c=y\n\n\
                      == psi2\nsome avg10=9.00 avg60=2.00 avg300=0.10 total=20\nfull avg10=12.58 avg60=3.00 avg300=0.10 total=30\n\
                      == vm2\npgscan_direct 3170803\npswpout 5769355\n== rt2\n";
        let summary = summarize_probe(stdout);
        assert_eq!(summary.psi_full_1, Some(0.0));
        assert_eq!(summary.psi_full_2, Some(12.58));
        assert_eq!(summary.d_pgscan_direct, Some(3_170_803 - 970_912));
        assert_eq!(summary.d_pswpout, Some(5_769_355 - 2_209_659));
        assert!(summary.zram_at_limit);
        assert_eq!(summary.d_tasks, 2);

        assert!(!zram_at_limit_line("4096 64 20480 0 20480 0 0 0 0"));
    }

    #[test]
    fn hints_separate_lockup_timeout_pressure_and_clean_exec() {
        let lockup_log = LogScan {
            counts: LogCounts {
                soft_lockup: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let hints = build_hints(
            Some((ProbeExecStatus::TimedOut, 20)),
            None,
            Some(&lockup_log),
        );
        assert!(hints[0].contains("lockup"), "{hints:?}");
        assert!(
            hints[1].contains("does not prove a guest kernel freeze"),
            "{hints:?}"
        );

        let pressure = ProbeSummary {
            psi_full_2: Some(12.58),
            d_pgscan_direct: Some(2_199_891),
            zram_at_limit: true,
            d_tasks: 0,
            ..Default::default()
        };
        let hints = build_hints(Some((ProbeExecStatus::Finished, 20)), Some(&pressure), None);
        assert!(
            hints.iter().any(|h| h.contains("reclaim or zram-limit")),
            "{hints:?}"
        );
        assert!(
            hints.iter().any(|h| h.contains("no D-state task")),
            "{hints:?}"
        );

        let clean = ProbeSummary::default();
        let hints = build_hints(Some((ProbeExecStatus::Finished, 20)), Some(&clean), None);
        assert!(
            hints.iter().any(|h| h.contains("PTY/attach path")),
            "{hints:?}"
        );
    }

    #[test]
    fn procfs_thread_and_pump_parsers_handle_real_layouts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc_root = dir.path();
        for (tid, state, comm, wchan) in [
            (100u32, 'R', "vm-worker", "0"),
            (101u32, 'D', "kvm-vcpu-0", "folio_wait_bit_common"),
        ] {
            let tdir = proc_root.join("100/task").join(tid.to_string());
            fs::create_dir_all(&tdir).expect("mkdir");
            fs::write(
                tdir.join("stat"),
                format!("{tid} ({comm} extra) {state} 1 2 3 4 5 6 7 8 9 10 400 17 0\n"),
            )
            .expect("stat");
            fs::write(tdir.join("comm"), format!("{comm}\n")).expect("comm");
            fs::write(tdir.join("wchan"), format!("{wchan}\n")).expect("wchan");
        }
        let threads = read_threads(proc_root, 100);
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[1].state, 'D');
        assert_eq!(threads[1].ticks, 417);
        assert_eq!(threads[1].wchan, "folio_wait_bit_common");
        let groups = group_thread_states(&threads, 5);
        assert_eq!(groups.len(), 2);

        let task_dir = proc_root.join("task-1");
        let state_file = task_dir.join("relay-pump.state");
        let pump_cmdline = [
            "/nix/store/abc/bin/relay-pump",
            "--socket",
            "/tmp/wr.sock",
            "--state-file",
            state_file.to_str().expect("utf8"),
        ]
        .join("\0");
        let mut pump_bytes = pump_cmdline.into_bytes();
        pump_bytes.push(0);
        assert!(has_state_file_arg(&pump_bytes, &state_file));

        let bad_cmdline =
            format!("/bin/relay-pump\0--socket-file\0{}\0", state_file.display()).into_bytes();
        assert!(!has_state_file_arg(&bad_cmdline, &state_file));

        let pdir = proc_root.join("200");
        fs::create_dir_all(&pdir).expect("pump dir");
        fs::write(pdir.join("cmdline"), &pump_bytes).expect("write cmdline");
        assert_eq!(find_pump_pids(proc_root, &state_file), vec![200]);
    }
}
