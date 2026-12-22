//! The VM worker's own cgroup: a swap budget for guest RAM, and cooperative
//! reclaim at the worker's own `memory.high`.
//!
//! Guest RAM is one anonymous mapping, and the host has no signal about which
//! page inside it is hot: KVM touches do not age the host's LRU, so the only
//! guest page the host ever sees a reference to is one that has already been
//! swapped out and faulted back in. Host-side victim selection inside guest RAM
//! is therefore blind, and every page it takes costs a major fault in a vCPU
//! thread - which is the freeze this module exists to prevent.
//!
//! The guest already owns a better answer: its own zram. So the worker is given
//! a cgroup with the host's swap kept away from it (`memory.swap.max`), and a
//! `memory.high` just above guest RAM so that a guest which outgrows it is
//! throttled and made to reclaim against a boundary, rather than expanding until
//! the host starts swapping everything. `memory.max` is deliberately never
//! written: the cgroup must not be able to kill the VM, only to slow it down.
//!
//! Placement needs a delegated cgroup v2 subtree - one whose directory the user
//! owns and whose parent lists `memory` in `cgroup.subtree_control` - because
//! cgroup v2 refuses to migrate a process out of a cgroup the writer cannot
//! write. On a host that has not arranged one, every step here fails and the
//! launch proceeds exactly as it did before: this is an optimisation for the
//! host's memory, not part of the boot contract.

use anyhow::{Context, Result, anyhow, bail};
use std::fs;
use std::path::{Path, PathBuf};

/// Where cgroup2 is mounted in the guest's host; the one place a probe starts
/// from when no explicit base is configured.
const CGROUP_MOUNT: &str = "/sys/fs/cgroup";

/// An explicit delegated base, for a host that has arranged one deliberately
/// (`DelegateSubgroup=` on the user scope, or a container's cgroup namespace).
const BASE_ENV: &str = "CANG_WORKER_CGROUP";

const SWAPS_PATH: &str = "/proc/swaps";
const PROC_SELF_CGROUP: &str = "/proc/self/cgroup";

/// Headroom above guest RAM for the VMM's own allocations: the virtio queues,
/// the console ring, the filesystem handles and the worker's own stack. The
/// worker's charging is guest RAM plus this, so the limit has to clear it or a
/// healthy launch sits against `memory.high` and throttles itself.
const VMM_HEADROOM_BYTES: u64 = 256 * 1024 * 1024;

/// Where the host's swap lives, which decides whether the worker may be swapped
/// at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwapBacking {
    /// No swap device: nothing could be swapped, so the budget is exactly zero.
    None,
    /// zram or another RAM-backed device: a swapped guest page is compressed in
    /// host RAM and faults back with a decompress, so keeping a small budget
    /// costs latency rather than a disk read.
    Ram,
    /// At least one disk-backed device: a swapped guest page becomes a disk read
    /// in the faulting vCPU thread, so the worker gets no swap at all.
    Disk,
}

/// The limits one launch writes into the worker's cgroup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkerLimits {
    pub(crate) swap_max_bytes: u64,
    /// `None` when the launch maps its own device memory: that window is up to a
    /// few GiB charged to the same cgroup, and a `memory.high` sized without it
    /// would throttle a healthy guest. The worker is still bounded on swap.
    pub(crate) memory_high_bytes: Option<u64>,
}

/// The worker's cgroup, alive for as long as the VM is.
#[derive(Debug)]
pub(crate) struct WorkerCgroup {
    path: PathBuf,
}

impl WorkerCgroup {
    /// The cgroup's own PSI file, so the reclaim watcher can attribute pressure
    /// to this guest instead of the whole host.
    pub(crate) fn pressure_path(&self) -> PathBuf {
        self.path.join("memory.pressure")
    }
}

impl Drop for WorkerCgroup {
    fn drop(&mut self) {
        // The worker is gone by the time this runs; an rmdir that still fails
        // (a leaked descendant) is not worth a warning at shutdown.
        let _ = fs::remove_dir(&self.path);
    }
}

/// Places `worker_pid` in its own cgroup, or returns `None` when this host has
/// no delegated subtree to place it in.
///
/// Never fatal: the caller keeps the launch either way.
pub(crate) fn attach(
    worker_pid: libc::pid_t,
    ram_mib: u32,
    shared_memory_window: bool,
) -> Option<WorkerCgroup> {
    let backing = match fs::read_to_string(SWAPS_PATH) {
        Ok(swaps) => host_swap_backing(&swaps),
        Err(err) => {
            tracing::debug!("cang worker cgroup: {SWAPS_PATH} unreadable: {err}");
            return None;
        }
    };
    let limits = limits_for(ram_mib, backing, shared_memory_window);
    let base = match resolve_base() {
        Ok(base) => base,
        Err(err) => {
            tracing::debug!("cang worker cgroup: no delegated base: {err:#}");
            return None;
        }
    };
    let name = format!("cang-worker-{worker_pid}");
    match attach_at(&base, &name, worker_pid, limits) {
        Ok(path) => {
            adopt_descendants(&path, worker_pid);
            tracing::info!(
                cgroup = %path.display(),
                swap_max_bytes = limits.swap_max_bytes,
                memory_high_bytes = limits.memory_high_bytes,
                swap_backing = ?backing,
                "cang worker cgroup: guest RAM is bounded and the host's swap of it is budgeted"
            );
            Some(WorkerCgroup { path })
        }
        Err(err) => {
            tracing::debug!("cang worker cgroup: {err:#}");
            None
        }
    }
}

/// Creates `base/name`, writes the limits and moves `worker_pid` into it.
///
/// Split from [`attach`] so a test can drive it over a directory tree shaped like
/// a cgroup, which is all the kernel's interface is: files that take one value.
pub(crate) fn attach_at(
    base: &Path,
    name: &str,
    worker_pid: libc::pid_t,
    limits: WorkerLimits,
) -> Result<PathBuf> {
    let path = base.join(name);
    fs::create_dir(&path)
        .with_context(|| format!("failed to create cgroup '{}'", path.display()))?;
    let written = write_limits(&path, worker_pid, limits)
        .with_context(|| format!("cgroup '{}' is not usable", path.display()));
    if written.is_err() {
        let _ = fs::remove_dir(&path);
    }
    written.map(|()| path)
}

fn write_limits(path: &Path, worker_pid: libc::pid_t, limits: WorkerLimits) -> Result<()> {
    write_control(path, "memory.swap.max", &limits.swap_max_bytes.to_string())?;
    if let Some(high) = limits.memory_high_bytes {
        write_control(path, "memory.high", &high.to_string())?;
    }
    // Last, so a launch that fails to set a limit never leaves the worker
    // charged to a cgroup with no bounds.
    write_control(path, "cgroup.procs", &worker_pid.to_string())
}

/// The worker process forks the sandboxed libkrun child that actually holds
/// guest RAM. If that fork happened before the supervisor was moved into the
/// cgroup, the child stays behind in the parent scope. Walk the worker's
/// descendant tree a few times and move any remaining children into the same
/// cgroup; descendants forked after the supervisor moved inherit it already.
fn adopt_descendants(path: &Path, root: libc::pid_t) {
    for _ in 0..5 {
        let mut stack = vec![root];
        let mut moved = false;
        while let Some(pid) = stack.pop() {
            let children = format!("/proc/{pid}/task/{pid}/children");
            let Ok(text) = fs::read_to_string(&children) else {
                continue;
            };
            for token in text.split_whitespace() {
                let Ok(child) = token.parse::<libc::pid_t>() else {
                    continue;
                };
                stack.push(child);
                match fs::write(path.join("cgroup.procs"), child.to_string()) {
                    Ok(()) => moved = true,
                    Err(err) => {
                        tracing::debug!(
                            cgroup = %path.display(),
                            child,
                            "cang worker cgroup: could not adopt descendant: {err}"
                        );
                    }
                }
            }
        }
        if !moved {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn write_control(dir: &Path, file: &str, value: &str) -> Result<()> {
    let path = dir.join(file);
    fs::write(&path, value).with_context(|| format!("failed to write '{}'", path.display()))?;
    Ok(())
}

/// Finds a directory a child cgroup can be created in and given the memory
/// controller.
///
/// `CANG_WORKER_CGROUP` wins when set; otherwise the helper's own cgroup is tried,
/// which is the arrangement a container's cgroup namespace or a `DelegateSubgroup`
/// scope already gives.
pub(crate) fn resolve_base() -> Result<PathBuf> {
    resolve_base_from(
        std::env::var(BASE_ENV).ok().as_deref(),
        &fs::read_to_string(PROC_SELF_CGROUP).unwrap_or_default(),
        Path::new(CGROUP_MOUNT),
    )
}

fn resolve_base_from(configured: Option<&str>, self_cgroup: &str, mount: &Path) -> Result<PathBuf> {
    if let Some(configured) = configured.map(str::trim).filter(|value| !value.is_empty()) {
        let path = PathBuf::from(configured);
        if !path.is_absolute() {
            bail!("{BASE_ENV} must be an absolute path, got '{configured}'");
        }
        if !path.is_dir() {
            bail!("{BASE_ENV} '{configured}' is not a directory");
        }
        return Ok(path);
    }
    let relative = parse_self_cgroup(self_cgroup)?;
    let path = mount.join(relative.trim_start_matches('/'));
    if !path.is_dir() {
        bail!(
            "the helper's own cgroup '{}' is not a directory",
            path.display()
        );
    }
    Ok(path)
}

/// The cgroup v2 line of `/proc/self/cgroup` is `0::<path>`.
fn parse_self_cgroup(self_cgroup: &str) -> Result<String> {
    self_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{PROC_SELF_CGROUP} has no cgroup v2 line"))
}

/// What the host's swap can do to a guest page.
pub(crate) fn host_swap_backing(swaps: &str) -> SwapBacking {
    let devices: Vec<&str> = swaps
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    if devices.is_empty() {
        return SwapBacking::None;
    }
    if devices.iter().all(|device| device.starts_with("/dev/zram")) {
        return SwapBacking::Ram;
    }
    SwapBacking::Disk
}

/// The limits for a guest of `ram_mib`, given where the host swaps and whether
/// the launch maps its own device memory.
pub(crate) fn limits_for(
    ram_mib: u32,
    backing: SwapBacking,
    shared_memory_window: bool,
) -> WorkerLimits {
    let guest_ram_bytes = u64::from(ram_mib) * 1024 * 1024;
    let swap_max_bytes = match backing {
        SwapBacking::None => 0,
        // Half of guest RAM, compressed: enough elasticity for a working set
        // that swings, cheap enough to fault back.
        SwapBacking::Ram => guest_ram_bytes / 2,
        SwapBacking::Disk => 0,
    };
    WorkerLimits {
        swap_max_bytes,
        memory_high_bytes: (!shared_memory_window)
            .then(|| guest_ram_bytes.saturating_add(VMM_HEADROOM_BYTES)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ram_backed_swap_keeps_a_compressed_budget_and_a_disk_swap_keeps_none() {
        let ram = limits_for(4096, SwapBacking::Ram, false);
        assert_eq!(ram.swap_max_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(
            ram.memory_high_bytes,
            Some(4 * 1024 * 1024 * 1024 + VMM_HEADROOM_BYTES)
        );

        assert_eq!(limits_for(4096, SwapBacking::Disk, false).swap_max_bytes, 0);
        assert_eq!(limits_for(4096, SwapBacking::None, false).swap_max_bytes, 0);
    }

    #[test]
    fn the_high_limit_stays_above_guest_ram_for_every_guest() {
        for ram_mib in [1024, 4096, 65536] {
            let high = limits_for(ram_mib, SwapBacking::Disk, false)
                .memory_high_bytes
                .expect("a guest without a device window is bounded above");
            assert!(high > u64::from(ram_mib) * 1024 * 1024);
        }
    }

    /// A launch with a virtio-gpu window is bounded on swap and left unbounded
    /// above, because the window it maps is larger than any headroom worth
    /// guessing and throttling it would be a fault, not a policy.
    #[test]
    fn a_launch_with_its_own_device_window_gets_no_high_limit() {
        let limits = limits_for(4096, SwapBacking::Disk, true);
        assert_eq!(limits.memory_high_bytes, None);
        assert_eq!(limits.swap_max_bytes, 0);
    }

    #[test]
    fn swap_backing_follows_the_swap_devices() {
        assert_eq!(
            host_swap_backing("Filename\tType\tSize\tUsed\tPriority\n"),
            SwapBacking::None
        );
        assert_eq!(
            host_swap_backing(
                "Filename\tType\tSize\tUsed\tPriority\n/dev/zram0 partition 16446256 82400 100\n"
            ),
            SwapBacking::Ram
        );
        assert_eq!(
            host_swap_backing(
                "Filename\tType\tSize\tUsed\tPriority\n/dev/nvme0n1p3 partition 8388604 0 -2\n"
            ),
            SwapBacking::Disk
        );
        // A host with both still risks the disk read, so it counts as disk.
        assert_eq!(
            host_swap_backing(
                "Filename\tType\tSize\tUsed\tPriority\n/dev/zram0 partition 8 0 100\n/swapfile file 8 0 -2\n"
            ),
            SwapBacking::Disk
        );
    }

    #[test]
    fn the_cgroup_v2_line_of_proc_self_cgroup_is_the_path() {
        assert_eq!(
            parse_self_cgroup("0::/user.slice/session-1.scope\n").unwrap(),
            "/user.slice/session-1.scope"
        );
        assert!(parse_self_cgroup("4::/legacy\n").is_err());
    }

    #[test]
    fn a_configured_base_must_be_an_absolute_existing_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().to_string_lossy().to_string();
        assert_eq!(
            resolve_base_from(Some(&dir), "", Path::new(CGROUP_MOUNT)).unwrap(),
            Path::new(&dir)
        );
        assert!(resolve_base_from(Some("relative/path"), "", Path::new(CGROUP_MOUNT)).is_err());
        assert!(
            resolve_base_from(
                Some("/nonexistent-cgroup-base"),
                "",
                Path::new(CGROUP_MOUNT)
            )
            .is_err()
        );
    }

    #[test]
    fn an_unset_base_falls_back_to_the_helpers_own_cgroup() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mount = temp.path().join("cgroup");
        std::fs::create_dir_all(mount.join("user.slice/session-1.scope")).expect("tree");
        assert_eq!(
            resolve_base_from(None, "0::/user.slice/session-1.scope\n", &mount).unwrap(),
            mount.join("user.slice/session-1.scope")
        );
    }

    /// A directory tree is the whole interface: the writes are the contract.
    #[test]
    fn attaching_creates_the_cgroup_and_writes_its_controls() {
        let temp = tempfile::tempdir().expect("tempdir");
        let limits = limits_for(2048, SwapBacking::Disk, false);
        let path = attach_at(temp.path(), "cang-worker-4242", 4242, limits).expect("attach");

        assert_eq!(path, temp.path().join("cang-worker-4242"));
        let read =
            |file: &str| std::fs::read_to_string(path.join(file)).expect("control should exist");
        assert_eq!(read("memory.swap.max"), "0");
        assert_eq!(
            read("memory.high"),
            limits.memory_high_bytes.unwrap().to_string().as_str()
        );
        assert_eq!(read("cgroup.procs"), "4242");
    }

    #[test]
    fn a_device_window_launch_writes_no_high_limit() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = attach_at(
            temp.path(),
            "cang-worker-5",
            5,
            limits_for(2048, SwapBacking::Ram, true),
        )
        .expect("attach");
        assert!(!path.join("memory.high").exists());
        assert_eq!(
            std::fs::read_to_string(path.join("memory.swap.max")).expect("swap max"),
            (1024 * 1024 * 1024).to_string()
        );
    }

    /// A host whose parent cgroup does not expose the memory controller has no
    /// `memory.high` to write. The launch must refuse the whole placement rather
    /// than leave the worker charged to a half-configured cgroup.
    #[test]
    fn a_missing_memory_control_refuses_the_placement() {
        let temp = tempfile::tempdir().expect("tempdir");
        // The fake tree's control files are real files, so a directory where a
        // control belongs is how one write is made to fail.
        std::fs::create_dir(temp.path().join("memory.high")).expect("blocker");

        let err = write_limits(temp.path(), 9, limits_for(1024, SwapBacking::Disk, false))
            .expect_err("a blocked control must fail the placement");
        let message = format!("{err:#}");
        assert!(message.contains("memory.high"), "{message}");
        // The earlier write landed; what matters is that the placement is refused
        // rather than silently half-applied.
        assert!(temp.path().join("memory.swap.max").exists());
    }

    /// A cgroup that already exists is somebody else's: it is not reused and not
    /// removed.
    #[test]
    fn a_pre_existing_cgroup_is_neither_reused_nor_removed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let name = "cang-worker-7";
        std::fs::create_dir(temp.path().join(name)).expect("pre-created");

        let err = attach_at(
            temp.path(),
            name,
            7,
            limits_for(1024, SwapBacking::Disk, false),
        )
        .expect_err("an existing cgroup must not be adopted");
        assert!(
            format!("{err:#}").contains("failed to create cgroup"),
            "{err:#}"
        );
        assert!(temp.path().join(name).exists());
    }

    #[test]
    fn the_pressure_path_is_the_cgroups_own_file() {
        let cgroup = WorkerCgroup {
            path: PathBuf::from("/sys/fs/cgroup/example/cang-worker-1"),
        };
        assert_eq!(
            cgroup.pressure_path(),
            Path::new("/sys/fs/cgroup/example/cang-worker-1/memory.pressure")
        );
    }

    /// A cgroup directory holds only kernel pseudo-files, so `remove_dir` is the
    /// whole cleanup; the fake tree's real files make the same call fail, which is
    /// why the shutdown path ignores its result.
    #[test]
    fn dropping_the_cgroup_only_ever_asks_for_the_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = attach_at(
            temp.path(),
            "cang-worker-11",
            11,
            limits_for(1024, SwapBacking::None, false),
        )
        .expect("attach");
        assert!(path.is_dir());
        drop(WorkerCgroup { path: path.clone() });
        // The kernel removes a cgroup's pseudo-files with it; a tree of real files
        // does not, and the drop must not panic either way.
        let _ = std::fs::remove_dir_all(&path);
    }
}
