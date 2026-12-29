//! Guest swap on a zram device.
//!
//! Guest RAM is fixed for the life of the VM: libkrun has no balloon inflate
//! (the attached balloon only lets the host reclaim pages the guest has already
//! freed) and the pinned guest kernel has no virtio-mem, so a workload that
//! outgrows `--mem` can only be relieved by putting cold anonymous pages
//! somewhere else.
//! Without swap the guest OOM killer is the first responder, and because the
//! image entrypoint is a child of libkrun's init rather than PID 1, losing it
//! reboots the microVM. A zram device gives the kernel a RAM-backed device that
//! stores those pages compressed, which turns a sudden VM death into slower
//! progress.
//!
//! The pinned libkrunfw kernel is built with `CONFIG_SWAP` and `CONFIG_ZRAM`.
//! A kernel without them reports `state=unavailable` and leaves the guest
//! alone, because guest swap is a resilience feature rather than a boot
//! requirement.
//!
//! Activation costs 0.6-1.2 s of the guest's own boot: writing the device size
//! makes zram allocate metadata for the whole capacity (measured in a 12.7 GiB
//! guest: 1.41 s for `disksize`, 0.18 s for `mem_limit`, 0.10 s for `mkswap`,
//! 0.20 s for `swapon`). `cang enter` therefore does not do it: it starts this
//! module's worker (`cang-guest-init internal swap ensure --after-exec`), then
//! execs the workload.
//!
//! The worker does not start working at the spawn: it waits on the pipe `cang
//! enter` gave it, whose write end closes when the enter process `exec`s
//! (`--after-exec`). That is the whole point - the sizing is CPU-bound, and
//! measured beside the enter path it slowed that path by its own 0.9 s
//! one-for-one (four vCPUs, two CPU-bound threads). After the exec the enter
//! path is over: the shell or command runs and the worker takes a vCPU it is
//! not competing for.
//!
//! [`ensure`] stays idempotent - a second boot of the same guest, or a second
//! `enter`, reads the active device back instead of resizing it.
//!
//! # Optional host overflow disk
//!
//! When the host attaches a writable raw disk whose virtio-blk serial is exactly
//! `cang-swap`, the worker discovers it only through `/sys/block/vd*/serial`,
//! validates that the matched `/dev/vdX` node is that block device, writable,
//! non-empty and unmounted, then signs and activates it at priority 10. Only a
//! disk that actually activated reduces zram's logical capacity from 100% of
//! guest RAM to zram's 25% physical budget, leaving room for disk overflow
//! without letting zram's compressed pages crowd host and guest RAM. Without such
//! a disk, discovery finds nothing and the default geometry and status file stay
//! unchanged.

use anyhow::{Context, Result, anyhow};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, stdin};
use std::os::unix::io::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::guest_init::command;
use crate::guest_init::components::env::SWAP_STATUS_PATH;
use crate::guest_init::fs as guest_fs;

/// The worker's log, beside the status file it writes.
pub(in crate::guest_init) const SWAP_LOG_PATH: &str = "/run/cang/swap.log";

/// Swap device the zram driver exposes once the kernel has it built in.
const DEVICE: &str = "/dev/zram0";
/// zram is faster than any disk-backed swap device, so it goes first.
const SWAP_PRIORITY: &str = "100";
/// Swap capacity as a percentage of guest RAM.
///
/// The capacity counts uncompressed bytes, and zram keeps a page resident in
/// compressed form, so this is the ceiling for pages the guest can park in
/// swap rather than the amount of memory the device costs.
const SWAP_CAPACITY_PERCENT: u64 = 100;
/// Compressed-memory budget for the device as a percentage of guest RAM.
///
/// zram stores an incompressible page uncompressed, so without a budget the
/// device would spend guest RAM at roughly 1:1 on such pages, buying nothing
/// while pushing the guest into thrash instead of a prompt failure. Capping
/// the budget keeps that cost bounded; once the cap is reached the device
/// refuses further pages and the kernel falls back to its normal reclaim
/// behaviour.
const SWAP_MEM_LIMIT_PERCENT: u64 = 25;
/// Floor so a small `--mem` still gets a device worth having.
const MIN_SWAP_BYTES: u64 = 256 * 1024 * 1024;
/// zram accepts a size only while the device is unused; the budget can change
/// at any time, including after the device is active.
const DEVICE_SIZE_PATH: &str = "/sys/block/zram0/disksize";
const MEM_LIMIT_PATH: &str = "/sys/block/zram0/mem_limit";
const SWAPS_PATH: &str = "/proc/swaps";
const MEMINFO_PATH: &str = "/proc/meminfo";
/// Swap priority for the host-attached overflow disk.
///
/// The zram device stays at priority 100: compressed RAM is faster than a disk
/// round trip, but only when the host supplied an overflow disk does zram's
/// logical capacity shrink to its physical budget.
const SWAP_DISK_PRIORITY: &str = "10";
/// Queue limits for the dedicated swap disk: 64 KiB max requests and depth 16
/// reduced worst-case terminal stalls in pressure trials compared with the
/// 4 MiB / depth-128 virtio-blk defaults.
const SWAP_DISK_MAX_SECTORS_KB: &str = "64";
const SWAP_DISK_NR_REQUESTS: &str = "16";
/// The exact virtio-blk serial the host attaches the overflow disk with.
///
/// Discovery is deliberately only `/sys/block/vd*/serial == cang-swap`: no
/// environment variable, label or device letter is trusted, because another
/// attached disk must never be signed or activated by mistake.
const SWAP_DISK_SERIAL: &str = "cang-swap";
const SYS_BLOCK_DIR: &str = "/sys/block";
const PROC_MOUNTS_PATH: &str = "/proc/mounts";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuestSwapState {
    /// The device is active: this call activated it, or an earlier one did.
    Ready,
    /// The booted kernel has no zram device to offer the guest.
    Unavailable,
    /// zram exists but could not be activated.
    Failed,
}

impl GuestSwapState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Unavailable => "unavailable",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GuestSwapReport {
    state: GuestSwapState,
    size_bytes: Option<u64>,
    mem_limit_bytes: Option<u64>,
    error: Option<String>,
    swap_disk: Option<SwapDiskReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwapDiskState {
    Ready,
    Failed,
}

impl SwapDiskState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
    }
}

/// The outcome for the host-attached overflow disk, when one matched the exact
/// serial. `None` on [`GuestSwapReport`] means no such disk is attached, which
/// must leave every default byte of the status file and zram geometry unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SwapDiskReport {
    state: SwapDiskState,
    device: Option<String>,
    size_bytes: Option<u64>,
    error: Option<String>,
}

/// Start the swap worker and return immediately.
///
/// The worker is this same executable (`internal swap ensure`), detached in its
/// own session so it survives `exec`, with its diagnostics in
/// [`SWAP_LOG_PATH`]. It writes [`SWAP_STATUS_PATH`] itself, exactly as the
/// in-process [`ensure`] does, so a guest whose swap failed says so on stderr
/// and in the status file either way.
pub(in crate::guest_init) fn start_background_ensure() -> Result<ExecGateHold> {
    let log_path = Path::new(SWAP_LOG_PATH);
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let current_exe = std::env::current_exe()
        .context("failed to resolve the guest-init executable for the swap worker")?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .with_context(|| format!("failed to open {}", log_path.display()))?;
    let log_err = log.try_clone()?;
    let exec_gate = exec_gate_pipe().context("failed to create the swap worker's exec gate")?;
    // SAFETY: `pre_exec` runs between `fork` and `exec` in the child, where the
    // only async-signal-safe work available is what it does: one `setsid` call.
    let _child = unsafe {
        Command::new(current_exe)
            .args(["internal", "swap", "ensure", "--after-exec"])
            .stdin(Stdio::from(exec_gate.worker_end))
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err))
            .pre_exec(|| {
                libc::setsid();
                Ok(())
            })
            .spawn()
    }
    .context("failed to spawn the guest swap worker")?;
    // Returning the write end is the whole contract: the worker stays blocked
    // while `cang enter` holds it, and `cang enter` must hold it until its own
    // work is done. The exec path needs no release at all - the descriptor is
    // `CLOEXEC`, so the `exec` closes it - while the managed-session path never
    // execs, and has to drop the hold at its own hand-off
    // ([`ExecGateHold::release`]).
    Ok(ExecGateHold {
        enter_end: exec_gate.enter_end,
    })
}

/// The enter process's end of the swap worker's gate.
///
/// Dropping it (or [`ExecGateHold::release`]) lets the worker size the zram
/// device. Until then the worker is blocked, which is what keeps its CPU-bound
/// sizing off the enter path.
pub(in crate::guest_init) struct ExecGateHold {
    enter_end: File,
}

impl ExecGateHold {
    /// Release the worker. The managed-session path calls this at its hand-off
    /// because it never execs, so no `CLOEXEC` fires.
    pub(in crate::guest_init) fn release(self) {
        drop(self.enter_end);
    }
}

/// The pipe that keeps the worker idle until this process `exec`s.
struct ExecGate {
    /// Read end, handed to the worker as its stdin.
    worker_end: File,
    /// Write end, held (never written) by this process until it `exec`s.
    enter_end: File,
}

fn exec_gate_pipe() -> Result<ExecGate> {
    let mut fds = [0i32; 2];
    // SAFETY: `pipe2` writes two descriptors into the array it is given, and the
    // flags it is passed only set `CLOEXEC`, so both ends close at `exec`
    // instead of being inherited by the guest command.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("failed to create a pipe");
    }
    // SAFETY: both descriptors are just returned by `pipe2`, are owned by nobody
    // else, and are not `CLOEXEC` where it matters: the worker's ends are
    // duplicated onto its stdio in the child, which clears that flag on the new
    // descriptor.
    Ok(unsafe {
        ExecGate {
            worker_end: File::from_raw_fd(fds[0]),
            enter_end: File::from_raw_fd(fds[1]),
        }
    })
}

/// Block until the enter process closes the gate (it `exec`s, or it dies).
fn wait_for_parent_exec() {
    // A read returning 0 is EOF; a read returning an error is a descriptor the
    // worker never got, and proceeding without swap is better than hanging.
    let mut stdin = stdin();
    let mut byte = [0u8; 1];
    while let Ok(read) = stdin.read(&mut byte) {
        if read == 0 {
            break;
        }
    }
}

/// Adds guest swap if the booted kernel offers a zram device.
///
/// Never fails the session: swap is worth having, but a guest without it must
/// still boot. The outcome is recorded in `SWAP_STATUS_PATH` and, when the
/// device could not be activated, written to guest-init stderr.
pub(in crate::guest_init) fn ensure() {
    ensure_gated(&SystemSwapBackend, || {});
}

/// Activate swap only once the enter process has `exec`ed, which is what
/// `--after-exec` means: the worker this module spawns is released by
/// [`wait_for_parent_exec`], not by the spawn.
pub(in crate::guest_init) fn ensure_after_exec() {
    ensure_gated(&SystemSwapBackend, wait_for_parent_exec);
}

fn ensure_gated(backend: &impl SwapBackend, before_activation: impl FnOnce()) {
    before_activation();
    let report = match activate_with(backend) {
        Ok(report) => report,
        Err(err) => {
            eprintln!("cang-guest-init: guest zram swap not active: {err:#}");
            GuestSwapReport::failed(&err)
        }
    };
    if let Some(error) = report
        .swap_disk
        .as_ref()
        .and_then(|disk| disk.error.as_deref())
    {
        eprintln!("cang-guest-init: guest swap disk not active: {error}");
    }
    backend.record_status(&report.render());
}

fn activate_with(backend: &impl SwapBackend) -> Result<GuestSwapReport> {
    if !backend.path_exists(Path::new(DEVICE_SIZE_PATH)) {
        return Ok(GuestSwapReport::unavailable());
    }

    let swaps = backend
        .read(Path::new(SWAPS_PATH))
        .context("failed to read active swap devices")?;
    if swap_active(&swaps, DEVICE) {
        // An active device is left exactly as it is; the report reads back the
        // geometry whoever configured it, so the status file stays truthful.
        return Ok(GuestSwapReport::ready(
            read_size(backend, DEVICE_SIZE_PATH),
            read_size(backend, MEM_LIMIT_PATH),
        ));
    }

    let meminfo = backend
        .read(Path::new(MEMINFO_PATH))
        .context("failed to read guest memory size before sizing swap")?;
    let mem_total_bytes = parse_mem_total(&meminfo)?;

    // A host-attached overflow disk is activated before zram is sized: only a
    // disk that actually validated and activated justifies shrinking zram's
    // logical capacity, and a disk failure must not take the default guest swap
    // away with it.
    let swap_disk = match activate_swap_disk(backend, &swaps) {
        Ok(report) => report,
        Err(err) => Some(SwapDiskReport::failed(None, format!("{err:#}"))),
    };
    let has_swap_disk = swap_disk
        .as_ref()
        .is_some_and(|disk| disk.state == SwapDiskState::Ready);
    let mem_limit_bytes = plan_mem_limit(mem_total_bytes);
    let size_bytes = if has_swap_disk {
        plan_swap_capacity_with_disk(mem_total_bytes)
    } else {
        plan_swap_capacity(mem_total_bytes)
    };

    backend
        .write(Path::new(DEVICE_SIZE_PATH), &format!("{size_bytes}\n"))
        .with_context(|| format!("failed to set the {DEVICE} size to {size_bytes} bytes"))?;
    backend
        .write(Path::new(MEM_LIMIT_PATH), &format!("{mem_limit_bytes}\n"))
        .with_context(|| {
            format!("failed to bound the {DEVICE} memory use to {mem_limit_bytes} bytes")
        })?;
    backend
        .run("mkswap", &[DEVICE])
        .with_context(|| format!("failed to write a swap signature to {DEVICE}"))?;
    backend
        .run("swapon", &["-p", SWAP_PRIORITY, DEVICE])
        .with_context(|| format!("failed to activate {DEVICE} as swap"))?;
    Ok(GuestSwapReport::ready(Some(size_bytes), Some(mem_limit_bytes)).with_swap_disk(swap_disk))
}

/// The outcome of looking for the exact serial among `/sys/block/vd*`.
#[derive(Debug, PartialEq, Eq)]
enum SwapDiskLookup {
    Absent,
    Unique(String),
    Ambiguous(Vec<String>),
}

fn find_swap_disk(backend: &impl SwapBackend) -> Result<SwapDiskLookup> {
    let mut matches = Vec::new();
    for name in backend.vd_block_names()? {
        if !is_vd_block_name(&name) {
            continue;
        }
        let serial_path = format!("{SYS_BLOCK_DIR}/{name}/serial");
        // A block device without a readable serial cannot be the exact match;
        // ignore it rather than letting one unrelated disk fail guest swap.
        if let Ok(serial) = backend.read(Path::new(&serial_path))
            && serial.trim() == SWAP_DISK_SERIAL
        {
            matches.push(name);
        }
    }
    match matches.len() {
        0 => Ok(SwapDiskLookup::Absent),
        1 => Ok(SwapDiskLookup::Unique(matches.remove(0))),
        _ => Ok(SwapDiskLookup::Ambiguous(matches)),
    }
}

fn activate_swap_disk(backend: &impl SwapBackend, swaps: &str) -> Result<Option<SwapDiskReport>> {
    let name = match find_swap_disk(backend)? {
        SwapDiskLookup::Absent => return Ok(None),
        SwapDiskLookup::Unique(name) => name,
        SwapDiskLookup::Ambiguous(names) => {
            let error = format!(
                "multiple vd devices carry the {SWAP_DISK_SERIAL} serial ({names:?}); refusing to touch any disk"
            );
            return Ok(Some(SwapDiskReport::failed(None, error)));
        }
    };
    let device = format!("/dev/{name}");
    match activate_named_swap_disk(backend, &name, &device, swaps) {
        Ok(size_bytes) => Ok(Some(SwapDiskReport::ready(Some(device), Some(size_bytes)))),
        Err(err) => Ok(Some(SwapDiskReport::failed(
            Some(device),
            format!("{err:#}"),
        ))),
    }
}

fn activate_named_swap_disk(
    backend: &impl SwapBackend,
    name: &str,
    device: &str,
    swaps: &str,
) -> Result<u64> {
    let size_bytes = validate_swap_disk(backend, name, device)?;
    let max_sectors_kb_path = format!("{SYS_BLOCK_DIR}/{name}/queue/max_sectors_kb");
    backend
        .write(Path::new(&max_sectors_kb_path), SWAP_DISK_MAX_SECTORS_KB)
        .with_context(|| {
            format!("failed to write {SWAP_DISK_MAX_SECTORS_KB} to {max_sectors_kb_path}")
        })?;
    let nr_requests_path = format!("{SYS_BLOCK_DIR}/{name}/queue/nr_requests");
    backend
        .write(Path::new(&nr_requests_path), SWAP_DISK_NR_REQUESTS)
        .with_context(|| {
            format!("failed to write {SWAP_DISK_NR_REQUESTS} to {nr_requests_path}")
        })?;
    if !swap_active(swaps, device) {
        backend
            .run("mkswap", &[device])
            .with_context(|| format!("failed to write a swap signature to {device}"))?;
        backend
            .run("swapon", &["-p", SWAP_DISK_PRIORITY, device])
            .with_context(|| {
                format!("failed to activate {device} as swap at priority {SWAP_DISK_PRIORITY}")
            })?;
    }
    Ok(size_bytes)
}

/// Validate everything a destructive `mkswap` depends on before it runs: the
/// name is a plain virtio-blk device name, `/dev/<name>` is the block device
/// the matching sysfs entry describes, the disk is writable and non-empty, and
/// nothing has it mounted.
fn validate_swap_disk(backend: &impl SwapBackend, name: &str, device: &str) -> Result<u64> {
    if !is_vd_block_name(name) {
        return Err(anyhow!("{name:?} is not a virtio block device name"));
    }

    let sysfs_dev = format!("{SYS_BLOCK_DIR}/{name}/dev");
    let expected = parse_sysfs_dev(&backend.read(Path::new(&sysfs_dev))?)
        .with_context(|| format!("failed to parse {sysfs_dev}"))?;
    let actual = backend
        .block_device_rdev(Path::new(device))
        .ok_or_else(|| {
            anyhow!("{device} is not an existing block device for serial {SWAP_DISK_SERIAL}")
        })?;
    if actual != expected {
        return Err(anyhow!(
            "{device} is block device {}:{}, but {sysfs_dev} reports {}:{}",
            actual.0,
            actual.1,
            expected.0,
            expected.1
        ));
    }

    let ro_path = format!("{SYS_BLOCK_DIR}/{name}/ro");
    let ro = backend.read(Path::new(&ro_path))?;
    if ro.trim() != "0" {
        return Err(anyhow!(
            "{device} is read-only ({ro_path} is {:?})",
            ro.trim()
        ));
    }

    let size_path = format!("{SYS_BLOCK_DIR}/{name}/size");
    let size_sectors = backend
        .read(Path::new(&size_path))?
        .trim()
        .parse::<u64>()
        .with_context(|| format!("failed to parse sector count from {size_path}"))?;
    let size_bytes = size_sectors
        .checked_mul(512)
        .ok_or_else(|| anyhow!("{size_path} sector count overflows bytes"))?;
    if size_bytes == 0 {
        return Err(anyhow!("{device} has zero capacity"));
    }

    let mounts = backend.read(Path::new(PROC_MOUNTS_PATH))?;
    if device_is_mounted(&mounts, device) {
        return Err(anyhow!(
            "{device} or one of its partitions is mounted; refusing to run mkswap"
        ));
    }

    Ok(size_bytes)
}

fn is_vd_block_name(name: &str) -> bool {
    name.len() >= 3 && name.starts_with("vd") && name[2..].chars().all(|ch| ch.is_ascii_lowercase())
}

fn parse_sysfs_dev(value: &str) -> Option<(u64, u64)> {
    let (major, minor) = value.trim().split_once(':')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn device_is_mounted(mounts: &str, device: &str) -> bool {
    mounts.lines().any(|line| {
        let Some(source) = line.split_whitespace().next() else {
            return false;
        };
        source == device
            || source
                .strip_prefix(device)
                .is_some_and(|rest| rest.chars().next().is_some_and(|ch| ch.is_ascii_digit()))
    })
}

/// A byte count the kernel reports in one of the device's sysfs attributes.
fn read_size(backend: &impl SwapBackend, path: &str) -> Option<u64> {
    backend
        .read(Path::new(path))
        .ok()
        .and_then(|value| value.trim().parse().ok())
}

/// Swap capacity for a guest with this much RAM, floored so a small `--mem`
/// still gets a device worth having.
///
/// Sized to guest RAM rather than to a fraction of it: the capacity is only
/// reachable by pages the device can compress, which cost a fraction of the
/// space they occupy, and [`plan_mem_limit`] bounds what the device may spend.
fn plan_swap_capacity(mem_total_bytes: u64) -> u64 {
    percent_of(mem_total_bytes, SWAP_CAPACITY_PERCENT).max(MIN_SWAP_BYTES)
}

/// Compressed-memory budget for the device, which always stays below the
/// capacity returned by [`plan_swap_capacity`].
/// Logical capacity when a host overflow disk is active: zram is a fast,
/// compressed tier whose logical size no longer needs to pretend to be the
/// whole guest RAM, only what its physical budget can hold.
fn plan_swap_capacity_with_disk(mem_total_bytes: u64) -> u64 {
    plan_mem_limit(mem_total_bytes)
}

fn plan_mem_limit(mem_total_bytes: u64) -> u64 {
    percent_of(mem_total_bytes, SWAP_MEM_LIMIT_PERCENT)
}

fn percent_of(mem_total_bytes: u64, percent: u64) -> u64 {
    mem_total_bytes * percent / 100
}

fn parse_mem_total(meminfo: &str) -> Result<u64> {
    let kib = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| anyhow!("{MEMINFO_PATH} has no parseable MemTotal line"))?;
    Ok(kib * 1024)
}

/// `/proc/swaps` lists the active devices in its first column, header aside.
fn swap_active(swaps: &str, device: &str) -> bool {
    swaps
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .any(|path| path == device)
}

impl GuestSwapReport {
    fn ready(size_bytes: Option<u64>, mem_limit_bytes: Option<u64>) -> Self {
        Self {
            state: GuestSwapState::Ready,
            size_bytes,
            mem_limit_bytes,
            error: None,
            swap_disk: None,
        }
    }

    fn with_swap_disk(mut self, swap_disk: Option<SwapDiskReport>) -> Self {
        self.swap_disk = swap_disk;
        self
    }

    fn unavailable() -> Self {
        Self {
            state: GuestSwapState::Unavailable,
            size_bytes: None,
            mem_limit_bytes: None,
            error: None,
            swap_disk: None,
        }
    }

    fn failed(error: &anyhow::Error) -> Self {
        Self {
            state: GuestSwapState::Failed,
            size_bytes: None,
            mem_limit_bytes: None,
            error: Some(format!("{error:#}")),
            swap_disk: None,
        }
    }

    fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "state={}", self.state.as_str());
        let _ = writeln!(out, "device={DEVICE}");
        if let Some(size_bytes) = self.size_bytes {
            let _ = writeln!(out, "size_bytes={size_bytes}");
        }
        if let Some(mem_limit_bytes) = self.mem_limit_bytes {
            let _ = writeln!(out, "mem_limit_bytes={mem_limit_bytes}");
        }
        let _ = writeln!(out, "priority={SWAP_PRIORITY}");
        if let Some(swap_disk) = &self.swap_disk {
            swap_disk.render_into(&mut out);
        }
        if let Some(error) = &self.error {
            let _ = writeln!(out, "error={error}");
        }
        out
    }
}

impl SwapDiskReport {
    fn ready(device: Option<String>, size_bytes: Option<u64>) -> Self {
        Self {
            state: SwapDiskState::Ready,
            device,
            size_bytes,
            error: None,
        }
    }

    fn failed(device: Option<String>, error: String) -> Self {
        Self {
            state: SwapDiskState::Failed,
            device,
            size_bytes: None,
            error: Some(error),
        }
    }

    fn render_into(&self, out: &mut String) {
        if let Some(device) = &self.device {
            let _ = writeln!(out, "swap_disk={device}");
        }
        let _ = writeln!(out, "swap_disk_state={}", self.state.as_str());
        if let Some(size_bytes) = self.size_bytes {
            let _ = writeln!(out, "swap_disk_size_bytes={size_bytes}");
        }
        let _ = writeln!(out, "swap_disk_priority={SWAP_DISK_PRIORITY}");
        if let Some(error) = &self.error {
            let _ = writeln!(out, "swap_disk_error={error}");
        }
    }
}

trait SwapBackend {
    fn path_exists(&self, path: &Path) -> bool;
    fn read(&self, path: &Path) -> Result<String>;
    fn write(&self, path: &Path, value: &str) -> Result<()>;
    fn run(&self, program: &str, args: &[&str]) -> Result<()>;
    fn record_status(&self, contents: &str);
    fn vd_block_names(&self) -> Result<Vec<String>>;
    fn block_device_rdev(&self, path: &Path) -> Option<(u64, u64)>;
}

struct SystemSwapBackend;

impl SwapBackend for SystemSwapBackend {
    fn path_exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn read(&self, path: &Path) -> Result<String> {
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))
    }

    fn write(&self, path: &Path, value: &str) -> Result<()> {
        fs::write(path, value).with_context(|| format!("failed to write {}", path.display()))
    }

    fn run(&self, program: &str, args: &[&str]) -> Result<()> {
        command::run(program, args)
    }

    /// Reporting must never fail a session, so a failed status write is dropped.
    fn record_status(&self, contents: &str) {
        let _ = guest_fs::write_file(Path::new(SWAP_STATUS_PATH), contents, 0o644);
    }

    fn vd_block_names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(SYS_BLOCK_DIR)
            .with_context(|| format!("failed to read {SYS_BLOCK_DIR}"))?
        {
            let entry =
                entry.with_context(|| format!("failed to read an entry in {SYS_BLOCK_DIR}"))?;
            let file_type = entry
                .file_type()
                .with_context(|| format!("failed to stat {}", entry.path().display()))?;
            // `/sys/block/vdX` is a symlink to the device directory; `file_type`
            // on the directory entry is a symlink, so check the target.
            let is_dir = if file_type.is_symlink() {
                fs::metadata(entry.path())
                    .map(|metadata| metadata.is_dir())
                    .unwrap_or(false)
            } else {
                file_type.is_dir()
            };
            if !is_dir {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if is_vd_block_name(&name) {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    fn block_device_rdev(&self, path: &Path) -> Option<(u64, u64)> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        let metadata = fs::metadata(path).ok()?;
        if !metadata.file_type().is_block_device() {
            return None;
        }
        let rdev = metadata.rdev();
        Some((libc::major(rdev) as u64, libc::minor(rdev) as u64))
    }
}

#[cfg(test)]
#[path = "zram_tests.rs"]
mod tests;
