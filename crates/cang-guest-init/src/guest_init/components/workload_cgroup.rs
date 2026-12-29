//! Shared guest cgroup for `--swap-disk` workloads.
//!
//! A `--swap-disk` launch puts its explicit trailing command and every
//! `cang exec` job in one cgroup v2 subtree at
//! `/sys/fs/cgroup/cang-workload` with `memory.high` set to nine sixteenths (56.25%)
//! of the launch's configured guest RAM. The threshold makes Linux throttle and
//! reclaim the workload as a group before it pushes the guest into swap; it is
//! not a hard cap. The default interactive shell and guest services stay in
//! the root cgroup.
//!
//! The host sends the configured guest RAM size, never a free-memory reading,
//! and only when it attached the swap overflow disk. The guest therefore does
//! not derive the threshold from `/proc/meminfo` or `/proc/swaps`.

use anyhow::{Context, Result, anyhow, bail};
use std::fs;
use std::path::{Path, PathBuf};

/// Host-to-guest contract: configured guest RAM in bytes, set only for a
/// `--swap-disk` launch.
pub(in crate::guest_init) const WORKLOAD_CGROUP_RAM_BYTES_ENV: &str =
    "CANG_WORKLOAD_CGROUP_RAM_BYTES";
/// Host-to-guest marker: the launch command is the explicit command after
/// `--`, so it belongs in the workload cgroup.
pub(in crate::guest_init) const WORKLOAD_CGROUP_LAUNCH_COMMAND_ENV: &str =
    "CANG_WORKLOAD_CGROUP_LAUNCH_COMMAND";

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const WORKLOAD_CGROUP_NAME: &str = "cang-workload";
const CGROUP_CONTROL_FILE: &str = "cgroup.subtree_control";
const CGROUP_PROCS_FILE: &str = "cgroup.procs";
const MEMORY_HIGH_FILE: &str = "memory.high";
const WORKLOAD_MEMORY_HIGH_NUMERATOR: u64 = 9;
const WORKLOAD_MEMORY_HIGH_DENOMINATOR: u64 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::guest_init) struct WorkloadCgroupConfig {
    pub(in crate::guest_init) memory_high_bytes: u64,
    pub(in crate::guest_init) launch_command: bool,
}

impl WorkloadCgroupConfig {
    /// Parse the host contract. Absent RAM means no workload cgroup (the
    /// ordinary no-`--swap-disk` launch). A launch-command marker without the
    /// RAM contract is malformed rather than silently ignored.
    pub(in crate::guest_init) fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>> {
        let ram_bytes = lookup(WORKLOAD_CGROUP_RAM_BYTES_ENV);
        let launch_command = lookup(WORKLOAD_CGROUP_LAUNCH_COMMAND_ENV);
        let Some(ram_bytes) = ram_bytes else {
            if launch_command.is_some() {
                bail!(
                    "{WORKLOAD_CGROUP_LAUNCH_COMMAND_ENV} is set but {WORKLOAD_CGROUP_RAM_BYTES_ENV} is not"
                );
            }
            return Ok(None);
        };
        let configured_ram_bytes = ram_bytes.trim().parse::<u64>().with_context(|| {
            format!(
                "invalid configured guest RAM in {WORKLOAD_CGROUP_RAM_BYTES_ENV}: '{ram_bytes}'"
            )
        })?;
        let memory_high_bytes = memory_high_bytes_for_ram(configured_ram_bytes)?;
        let launch_command = match launch_command.as_deref() {
            None => false,
            Some("1") => true,
            Some(value) => {
                bail!("{WORKLOAD_CGROUP_LAUNCH_COMMAND_ENV} must be 1 when set, got '{value}'")
            }
        };
        Ok(Some(Self {
            memory_high_bytes,
            launch_command,
        }))
    }
}

/// `memory.high` for configured guest RAM: exactly nine sixteenths of the RAM
/// bytes. Host configured RAM is whole MiB, but floor 5/8 for any byte value
/// and reject a threshold that would round to zero.
pub(in crate::guest_init) fn memory_high_bytes_for_ram(configured_ram_bytes: u64) -> Result<u64> {
    if configured_ram_bytes == 0 {
        bail!("configured guest RAM must be nonzero");
    }
    let memory_high_bytes = configured_ram_bytes
        .checked_mul(WORKLOAD_MEMORY_HIGH_NUMERATOR)
        .context("configured guest RAM overflows the workload memory.high calculation")?
        / WORKLOAD_MEMORY_HIGH_DENOMINATOR;
    if memory_high_bytes == 0 {
        bail!("configured guest RAM {configured_ram_bytes} is too small for a nonzero memory.high");
    }
    Ok(memory_high_bytes)
}

/// Handle to the guest's shared workload cgroup. Cloning it is just copying
/// the directory path so the exec listener and session hand-off share it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct WorkloadCgroup {
    path: PathBuf,
}

impl WorkloadCgroup {
    /// Enable the memory controller and create/configure the shared cgroup.
    pub(in crate::guest_init) fn configure(config: WorkloadCgroupConfig) -> Result<Self> {
        configure_at(Path::new(CGROUP_ROOT), config.memory_high_bytes)
    }

    /// Move this process into the shared cgroup before it becomes the
    /// workload. The caller runs unprivileged credential drops only after
    /// this, so the cgroup write happens as root.
    pub(in crate::guest_init) fn join_current_process(&self) -> Result<()> {
        self.join_pid(std::process::id())
    }

    pub(in crate::guest_init) fn open_procs(&self) -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .write(true)
            .open(self.path.join(CGROUP_PROCS_FILE))
    }

    fn join_pid(&self, pid: u32) -> Result<()> {
        join_pid_at(&self.path, pid)
    }

    #[cfg(test)]
    pub(in crate::guest_init) fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
pub(in crate::guest_init) fn configure_for_test(
    root: &Path,
    memory_high_bytes: u64,
) -> Result<WorkloadCgroup> {
    configure_at(root, memory_high_bytes)
}

fn configure_at(root: &Path, memory_high_bytes: u64) -> Result<WorkloadCgroup> {
    let control = root.join(CGROUP_CONTROL_FILE);
    if !control.exists() {
        bail!(
            "cgroup v2 control file '{}' is missing; the guest cgroup mount is not usable",
            control.display()
        );
    }
    fs::write(&control, "+memory").with_context(|| {
        format!(
            "failed to enable the memory controller through '{}'",
            control.display()
        )
    })?;
    let path = root.join(WORKLOAD_CGROUP_NAME);
    match fs::create_dir(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(anyhow!(
                "workload cgroup '{}' exists but is not a directory",
                path.display()
            ));
        }
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to create workload cgroup '{}'", path.display()));
        }
    }
    let memory_high = path.join(MEMORY_HIGH_FILE);
    fs::write(&memory_high, memory_high_bytes.to_string()).with_context(|| {
        format!(
            "failed to write {memory_high_bytes} to workload cgroup '{}'",
            memory_high.display()
        )
    })?;
    Ok(WorkloadCgroup { path })
}

fn join_pid_at(path: &Path, pid: u32) -> Result<()> {
    if pid == 0 {
        bail!("cannot place pid 0 in the workload cgroup");
    }
    let procs = path.join(CGROUP_PROCS_FILE);
    fs::write(&procs, pid.to_string()).with_context(|| {
        format!(
            "failed to place pid {pid} in workload cgroup '{}'",
            path.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_GIB: u64 = 2 * 1024 * 1024 * 1024;

    #[test]
    fn memory_high_is_nine_sixteenths_of_configured_ram() {
        assert_eq!(
            memory_high_bytes_for_ram(TWO_GIB).unwrap(),
            1152 * 1024 * 1024
        );
        assert_eq!(
            memory_high_bytes_for_ram(1024 * 1024 * 1024).unwrap(),
            576 * 1024 * 1024
        );
        assert_eq!(
            memory_high_bytes_for_ram(13 * 1024 * 1024 * 1024).unwrap(),
            7488 * 1024 * 1024
        );
    }

    #[test]
    fn configured_ram_is_validated_and_overflow_is_refused() {
        assert!(memory_high_bytes_for_ram(0).is_err());
        assert!(memory_high_bytes_for_ram(1).is_err());
        assert!(memory_high_bytes_for_ram(u64::MAX).is_err());
    }

    #[test]
    fn contract_is_absent_without_ram_and_rejects_half_or_bad_values() {
        assert_eq!(WorkloadCgroupConfig::from_lookup(|_| None).unwrap(), None);
        assert!(
            WorkloadCgroupConfig::from_lookup(|name| {
                (name == WORKLOAD_CGROUP_LAUNCH_COMMAND_ENV).then(|| "1".to_owned())
            })
            .is_err(),
            "a launch marker without configured RAM is malformed"
        );
        assert!(
            WorkloadCgroupConfig::from_lookup(|name| {
                (name == WORKLOAD_CGROUP_RAM_BYTES_ENV).then(|| "not-a-number".to_owned())
            })
            .is_err()
        );
        assert!(
            WorkloadCgroupConfig::from_lookup(|name| {
                (name == WORKLOAD_CGROUP_RAM_BYTES_ENV).then(|| "0".to_owned())
            })
            .is_err()
        );
        assert!(
            WorkloadCgroupConfig::from_lookup(|name| match name {
                WORKLOAD_CGROUP_RAM_BYTES_ENV => Some(TWO_GIB.to_string()),
                WORKLOAD_CGROUP_LAUNCH_COMMAND_ENV => Some("yes".to_owned()),
                _ => None,
            })
            .is_err()
        );

        let interactive = WorkloadCgroupConfig::from_lookup(|name| {
            (name == WORKLOAD_CGROUP_RAM_BYTES_ENV).then(|| TWO_GIB.to_string())
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            interactive,
            WorkloadCgroupConfig {
                memory_high_bytes: 1152 * 1024 * 1024,
                launch_command: false,
            }
        );

        let explicit = WorkloadCgroupConfig::from_lookup(|name| match name {
            WORKLOAD_CGROUP_RAM_BYTES_ENV => Some(TWO_GIB.to_string()),
            WORKLOAD_CGROUP_LAUNCH_COMMAND_ENV => Some("1".to_owned()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        assert!(explicit.launch_command);
    }

    #[test]
    fn configure_enables_memory_creates_shared_cgroup_and_writes_memory_high() {
        let temp = tempfile::tempdir().expect("tempdir");
        let control = temp.path().join(CGROUP_CONTROL_FILE);
        fs::write(&control, "").expect("subtree control fixture");

        let cgroup = configure_for_test(temp.path(), 1280 * 1024 * 1024).expect("configure");
        assert_eq!(cgroup.path(), temp.path().join("cang-workload"));
        assert_eq!(
            fs::read_to_string(&control).expect("control readback"),
            "+memory"
        );
        assert_eq!(
            fs::read_to_string(temp.path().join("cang-workload/memory.high")).expect("high"),
            (1280 * 1024 * 1024).to_string()
        );

        // A second enter updates the existing shared cgroup's limit instead of
        // failing on the directory.
        let updated = configure_for_test(temp.path(), 640 * 1024 * 1024).expect("reconfigure");
        assert_eq!(updated.path(), cgroup.path());
        assert_eq!(
            fs::read_to_string(temp.path().join("cang-workload/memory.high")).expect("high"),
            (640 * 1024 * 1024).to_string()
        );
    }

    #[test]
    fn configure_reports_missing_control_and_non_directory_collision() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert!(
            configure_for_test(temp.path(), 1024).is_err(),
            "missing cgroup.subtree_control must fail rather than silently skip limits"
        );

        fs::write(temp.path().join(CGROUP_CONTROL_FILE), "").expect("control");
        fs::write(temp.path().join("cang-workload"), "not a dir").expect("blocker");
        let err = configure_for_test(temp.path(), 1024).expect_err("file collision must fail");
        assert!(format!("{err:#}").contains("not a directory"), "{err:#}");
    }

    #[test]
    fn join_pid_writes_the_process_id_to_cgroup_procs() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(temp.path().join(CGROUP_CONTROL_FILE), "").expect("control");
        let cgroup = configure_for_test(temp.path(), 1024).expect("configure");
        let procs = temp.path().join("cang-workload/cgroup.procs");
        fs::write(&procs, "").expect("procs fixture");

        cgroup.join_pid(4321).expect("join");
        assert_eq!(fs::read_to_string(&procs).expect("procs readback"), "4321");
        assert!(cgroup.join_pid(0).is_err());
    }
}
