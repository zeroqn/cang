//! Internal helper entrypoint and launch-config dispatch.

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use crate::logging::{self, LogSettings};
use crate::runtime::launch::config::{LaunchConfig, NetworkMode};
use crate::runtime::seccomp::{self, SeccompMode};
use crate::runtime::session::balloon::runtime::{self as balloon_runtime, AutoTarget};
use crate::runtime::session::balloon::{BalloonMode, BalloonState, BalloonStatus};
use crate::runtime::session::memory_reclaim::{MemoryReclaimGuard, ReclaimTargets};
use crate::runtime::session::profile::CangHostProfiler;
use crate::runtime::session::pulse_bridge::PulseBridge;
use crate::runtime::session::rootfs::task::{UnsharedBtrfsRootfsCommands, cleanup_task_rootfs_dir};
use crate::runtime::session::supervisor::identity;
use crate::runtime::session::supervisor::managed_exit_marker;
use crate::runtime::session::supervisor::managed_ready;
use crate::runtime::session::supervisor::readiness_pipe::HelperReadyWriter;
use crate::runtime::session::supervisor::render_server;
use crate::runtime::session::supervisor::rlimits;
use crate::runtime::session::supervisor::vm_child;
use crate::runtime::session::supervisor::{
    LIBKRUN_ENTER_HELPER_ARG, LIBKRUN_VM_WORKER_ARG, RENDER_SERVER_BOOTSTRAP_ARG,
};
use crate::runtime::session::task_control;
use crate::runtime::session::worker_cgroup;
use crate::runtime::vm::gpu::GpuMode;
use crate::runtime::vm::network::{NetworkManagerSession, PasstWorkerSession, status_exit_code};
use crate::runtime::vm::prepared_root;

pub(crate) fn run_internal(args: Vec<OsString>) -> Result<()> {
    let mut args = args.into_iter();
    let subcommand = args.next().ok_or_else(|| {
        anyhow!(
            "expected internal {LIBKRUN_ENTER_HELPER_ARG} <launch.conf>, {LIBKRUN_VM_WORKER_ARG} <launch.conf> <holder-pid> [passt-fd], or {RENDER_SERVER_BOOTSTRAP_ARG}, got 0 argument(s)"
        )
    })?;
    let subcommand_text = subcommand.to_string_lossy();
    match subcommand.to_str() {
        Some(LIBKRUN_ENTER_HELPER_ARG) => {
            let tail: Vec<_> = args.collect();
            let [config_path]: [OsString; 1] = tail.try_into().map_err(|tail: Vec<_>| {
                anyhow!(
                    "expected internal {LIBKRUN_ENTER_HELPER_ARG} <launch.conf>, got {} argument(s)",
                    tail.len() + 1
                )
            })?;
            run_helper(PathBuf::from(config_path).as_path())
        }
        Some(LIBKRUN_VM_WORKER_ARG) => vm_child::run_vm_worker_internal(args.collect()),
        Some(RENDER_SERVER_BOOTSTRAP_ARG) => {
            render_server::run_render_server_bootstrap(args.collect())
        }
        Some(crate::runtime::maintenance::MAINTENANCE_VM_ARG) => {
            let tail: Vec<_> = args.collect();
            let [config_path]: [OsString; 1] = tail.try_into().map_err(|tail: Vec<OsString>| {
                anyhow!(
                    "expected internal {} <launch.conf>, got {} argument(s)",
                    crate::runtime::maintenance::MAINTENANCE_VM_ARG,
                    tail.len() + 1
                )
            })?;
            crate::runtime::maintenance::run_maintenance_vm(Path::new(&config_path))
        }
        _ => bail!(
            "unknown cang internal command '{subcommand_text}'; expected {LIBKRUN_ENTER_HELPER_ARG}, {LIBKRUN_VM_WORKER_ARG}, or {RENDER_SERVER_BOOTSTRAP_ARG}"
        ),
    }
}

fn run_helper(config_path: &Path) -> Result<()> {
    let mut profiler = CangHostProfiler::from_env_started_now();
    profiler.record_metadata("profile_scope", "helper");
    profiler.record_metadata(
        "profile_launch_config_path",
        config_path.display().to_string(),
    );

    let result = run_helper_profiled(config_path, &mut profiler);
    profiler.finalize_result(result)
}

fn run_helper_profiled(config_path: &Path, profiler: &mut CangHostProfiler) -> Result<()> {
    let mut ready_writer = HelperReadyWriter::from_env()?;
    let result = run_helper_profiled_inner(config_path, profiler, &mut ready_writer);
    if let Err(err) = &result
        && let Some(writer) = ready_writer.take()
    {
        let _ = writer.send_error(&format!("{err:#}"));
    }
    result
}

fn run_helper_profiled_inner(
    config_path: &Path,
    profiler: &mut CangHostProfiler,
    ready_writer: &mut Option<HelperReadyWriter>,
) -> Result<()> {
    if logging::helper_pre_config_debug_enabled() {
        eprintln!(
            "cang internal: libkrun-network-enter starting config={}",
            config_path.display()
        );
    }
    let config = profiler.measure_result("helper_config_read", || {
        LaunchConfig::read_from(config_path)
    })?;
    profiler.measure_result("helper_tracing_init", || {
        logging::init_tracing(&LogSettings::for_internal_helper(config.log_level))
    })?;
    profiler.measure_result("helper_identity_configure", || {
        identity::configure_helper_filesystem_identity_for_launch(&config)
    })?;
    profiler.measure_result("helper_nofile_rlimit_raise", || {
        rlimits::raise_host_nofile_soft_limit()
    })?;
    let task_state_dir = task_state_dir_from_config_path(config_path)?;
    profiler.record_metadata(
        "profile_task_state_dir",
        task_state_dir.display().to_string(),
    );
    let auto_requested = config.balloon.is_auto();
    #[cfg(feature = "balloon-diagnostic")]
    let diagnostic_fd = {
        let raw = std::env::var(balloon_runtime::DIAGNOSTIC_FD_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<i32>().ok());
        match raw {
            Some(raw) => {
                if !auto_requested
                    || config.ram_mib != 6144
                    || config.gpu_mode != GpuMode::Off
                    || config.workspace_relay.is_some()
                    || !cfg!(all(target_os = "linux", target_arch = "x86_64"))
                    || unsafe { libc::sysconf(libc::_SC_PAGESIZE) } != 4096
                    || config.exec.is_none()
                {
                    anyhow::bail!(
                        "balloon diagnostic requires --balloon=auto, 6 GiB RAM, 4 KiB Linux x86_64, no GPU or workspace relay, and a guest exec channel"
                    );
                }
                let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
                if flags < 0
                    || unsafe { libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0
                {
                    anyhow::bail!("balloon diagnostic descriptor is not valid");
                }
                let status_flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
                if status_flags >= 0 {
                    unsafe { libc::fcntl(raw, libc::F_SETFL, status_flags | libc::O_NONBLOCK) };
                }
                // SAFETY: the inherited descriptor is owned by this helper.
                Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) })
            }
            None => None,
        }
    };
    #[cfg(not(feature = "balloon-diagnostic"))]
    let diagnostic_fd: Option<std::os::fd::OwnedFd> = None;
    let diagnostic_requested = diagnostic_fd.is_some();
    let launch_id = format!(
        "{}-{}",
        task_state_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("cang"),
        std::process::id()
    );
    let launch_numeric = launch_id.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    let host_uid = std::env::var(balloon_runtime::HOST_UID_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .or_else(|| identity::required_guest_config_u32(&config, "CANG_HOST_UID").ok())
        .unwrap_or_else(|| unsafe { libc::geteuid() });
    let mut balloon_coord_fd: Option<OwnedFd> = None;
    if auto_requested && !diagnostic_requested && !balloon_runtime::global_reclaim_disabled() {
        let coord_raw = std::env::var(balloon_runtime::COORD_FD_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<i32>().ok());
        if let Some(raw) = coord_raw {
            match balloon_runtime::adopt_coord_fd(raw, host_uid) {
                Ok(fd) => balloon_coord_fd = Some(fd),
                Err(err) => tracing::warn!("balloon coordination descriptor refused: {err:#}"),
            }
        }
    }
    tracing::debug!(
        mode = config.network_mode.as_config_value(),
        "cang internal: network manager starting"
    );
    let network_session = profiler.measure_result("helper_network_start", || {
        NetworkManagerSession::start(task_state_dir, config.network_mode, &config.publish)
    })?;
    let passt_session = if config.network_mode == NetworkMode::Passt {
        Some(profiler.measure_result("helper_passt_start", || {
            PasstWorkerSession::start(&config.publish)
        })?)
    } else {
        None
    };
    let passt_fd = passt_session.as_ref().map(PasstWorkerSession::fd);
    let _pulse_bridge = config
        .pulse_bridge
        .as_ref()
        .map(|bridge| PulseBridge::start(bridge.socket.clone(), bridge.host_port))
        .transpose()
        .context("failed to start cang host Pulse bridge")?;
    let mut balloon_fallback: Option<crate::runtime::session::balloon::FallbackReason> = None;
    let mut balloon_active = auto_requested;
    if auto_requested && !diagnostic_requested {
        if balloon_runtime::global_reclaim_disabled() {
            balloon_active = false;
            balloon_fallback = Some(crate::runtime::session::balloon::FallbackReason::GlobalOptOut);
        } else if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
            || unsafe { libc::sysconf(libc::_SC_PAGESIZE) } != 4096
        {
            balloon_active = false;
            balloon_fallback =
                Some(crate::runtime::session::balloon::FallbackReason::UnsupportedDevice);
        } else if config.exec.is_none() {
            balloon_active = false;
            balloon_fallback =
                Some(crate::runtime::session::balloon::FallbackReason::MissingGuestProtection);
        }
    }
    if auto_requested {
        let private = match std::fs::symlink_metadata(task_state_dir) {
            Ok(meta) if meta.file_type().is_dir() => std::fs::set_permissions(
                task_state_dir,
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            )
            .map_err(anyhow::Error::from),
            Ok(_) => Err(anyhow::anyhow!("task state path is not a directory")),
            Err(err) => Err(err.into()),
        };
        if let Err(err) = private {
            tracing::warn!("balloon task status directory refused: {err:#}");
            if balloon_active {
                balloon_active = false;
                balloon_fallback =
                    Some(crate::runtime::session::balloon::FallbackReason::UnavailableCoordination);
            }
        }
    }
    if auto_requested && !diagnostic_requested && balloon_active && balloon_coord_fd.is_none() {
        balloon_active = false;
        balloon_fallback =
            Some(crate::runtime::session::balloon::FallbackReason::UnavailableCoordination);
    }
    let mut balloon_helper_end: Option<OwnedFd> = None;
    let mut balloon_worker_end: Option<i32> = None;
    if balloon_active {
        let mut fds = [0i32; 2];
        // SAFETY: fds points at two writable integers.
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        if rc == 0 {
            let helper_end = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let flags = unsafe { libc::fcntl(helper_end.as_raw_fd(), libc::F_GETFD) };
            if flags >= 0 {
                unsafe {
                    libc::fcntl(
                        helper_end.as_raw_fd(),
                        libc::F_SETFD,
                        flags | libc::FD_CLOEXEC,
                    );
                }
            }
            balloon_helper_end = Some(helper_end);
            balloon_worker_end = Some(fds[1]);
        } else {
            tracing::warn!(
                "balloon control socketpair failed: {}",
                std::io::Error::last_os_error()
            );
            balloon_active = false;
            balloon_fallback =
                Some(crate::runtime::session::balloon::FallbackReason::UnsupportedDevice);
        }
    }
    let mut worker = profiler.measure_result("helper_vm_worker_start", || {
        vm_child::start_vm_worker(
            config_path,
            network_session.holder_pid(),
            passt_fd,
            &config.seccomp,
            balloon_worker_end,
            balloon_active.then_some(launch_id.as_str()),
        )
    })?;
    if let Some(fd) = balloon_worker_end {
        // SAFETY: the worker inherited its copy; close the helper's copy.
        unsafe { libc::close(fd) };
    }
    if auto_requested && !balloon_active {
        let status = BalloonStatus::new(&launch_id, BalloonMode::Auto)
            .with_state(BalloonState::Fallback)
            .with_reason(balloon_fallback);
        if let Err(err) = crate::runtime::session::balloon::write_status_for_uid(
            task_state_dir,
            &status,
            host_uid,
        ) {
            tracing::debug!("balloon fallback status could not be written: {err:#}");
        }
    }
    // The worker holds the guest's RAM mapping, and the host has no signal about
    // which page inside it is hot, so the host must not be the one choosing which
    // guest pages to swap. A cgroup bounds the worker at guest RAM and keeps the
    // host's swap away from it; the guest's own zram stays its escape valve.
    // Placement needs a delegated cgroup, so on a host without one this is a
    // no-op and the launch is exactly what it was.
    let worker_cgroup = profiler.measure_result("helper_worker_cgroup_attach", || {
        Ok::<_, anyhow::Error>(worker_cgroup::attach(
            worker.pid(),
            config.ram_mib,
            config.gpu_mode != GpuMode::Off,
        ))
    })?;
    if let Some(managed) = &config.managed_session
        && let Some(writer) = ready_writer.take()
    {
        match profiler.measure_result("helper_managed_attach_ready", || {
            managed_ready::wait_for_managed_attach_socket(
                managed,
                config.exec.as_ref(),
                &mut worker,
            )
        }) {
            Ok(()) => writer.send_ready()?,
            Err(err) => {
                let _ = writer.send_error(&format!("{err:#}"));
                worker.terminate();
                return finalize_helper_seccomp_audit(Err(err), &config.seccomp);
            }
        }
    }
    // Guest RAM is fixed for the life of the VM, so the only way the host gets
    // memory back from an idle guest is the guest freeing it. Watch the host's
    // own pressure and ask over the exec channel; the freed pages return through
    // the balloon's free-page reporting. cang's own page cache of the images it
    // attached goes first, because it is the same bytes the guest is caching and
    // dropping it needs no guest cooperation at all. This lives in the helper,
    // which outlives the launcher for a detached task, so a task left for
    // `cang attach` keeps releasing memory too.
    let attached_images: Vec<PathBuf> = config.disks.iter().map(|disk| disk.path.clone()).collect();
    let balloon_target = if balloon_active {
        Some(AutoTarget {
            helper_fd: balloon_helper_end
                .take()
                .expect("balloon helper socket exists"),
            exec_socket: config
                .exec
                .as_ref()
                .expect("balloon requires exec socket")
                .socket
                .clone(),
            task_dir: task_state_dir.to_path_buf(),
            host_uid,
            coord_fd: balloon_coord_fd.take(),
            launch_id: launch_id.clone(),
            launch_numeric,
            #[cfg(feature = "balloon-diagnostic")]
            diagnostic_fd,
        })
    } else {
        None
    };
    let _memory_reclaim = profiler.measure_result("helper_memory_reclaim_start", || {
        Ok::<_, anyhow::Error>(MemoryReclaimGuard::start(ReclaimTargets {
            exec_socket: config.exec.as_ref().map(|exec| exec.socket.as_path()),
            worker_pid: Some(worker.pid()),
            images: &attached_images,
            cgroup_pressure: worker_cgroup
                .as_ref()
                .map(worker_cgroup::WorkerCgroup::pressure_path),
            guest_ram_bytes: u64::from(config.ram_mib) * 1024 * 1024,
            balloon: balloon_target,
        }))
    })?;
    let (status, wait_duration) =
        profiler.measure_result_with_duration("helper_wait_vm_worker", || worker.wait())?;
    profiler.record_vm_worker_wait_details(task_state_dir, wait_duration);
    let observed_guest_exit_before_cleanup = config
        .managed_session
        .as_ref()
        .and_then(|_| managed_exit_marker::observed_guest_exit_code(task_state_dir));
    let cleanup_error = cleanup_managed_task_after_vm_exit(&config, task_state_dir).err();
    let worker_result =
        vm_worker_status_result(status, cleanup_error, observed_guest_exit_before_cleanup);
    finalize_helper_seccomp_audit(worker_result, &config.seccomp)
}

fn vm_worker_status_result(
    status: i32,
    cleanup_error: Option<anyhow::Error>,
    observed_guest_exit: Option<i32>,
) -> Result<()> {
    if let Some(code) = status_exit_code(status) {
        if code == 0 {
            if let Some(err) = cleanup_error {
                return Err(context_cleanup_after_guest_exit(err, observed_guest_exit));
            }
            return Ok(());
        }
        if let Some(err) = cleanup_error {
            return Err(context_cleanup_after_guest_exit(err, observed_guest_exit))
                .context(format!("cang VM worker exited with status {code}"));
        }
        if observed_guest_exit == Some(code) {
            return Ok(());
        }
        bail!("cang VM worker exited with status {code}");
    }
    if let Some(err) = cleanup_error {
        return Err(context_cleanup_after_guest_exit(err, observed_guest_exit))
            .context("cang VM worker exited due to signal");
    }
    bail!("cang VM worker exited due to signal")
}

fn context_cleanup_after_guest_exit(
    cleanup_error: anyhow::Error,
    observed_guest_exit: Option<i32>,
) -> anyhow::Error {
    match observed_guest_exit {
        Some(code) => cleanup_error.context(format!(
            "failed after managed guest exited with status {code}"
        )),
        None => cleanup_error,
    }
}

fn finalize_helper_seccomp_audit(run_result: Result<()>, seccomp_mode: &SeccompMode) -> Result<()> {
    let Some(trace_path) = seccomp_mode.audit_trace_path() else {
        return run_result;
    };
    let trace_result = seccomp::finalize_audit_trace_with_baseline(
        trace_path,
        seccomp_mode.audit_baseline_policy_path(),
    )
    .with_context(|| {
        format!(
            "failed to finalize cang seccomp audit trace '{}'",
            trace_path.display()
        )
    });
    match (run_result, trace_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(trace_error)) => Err(trace_error),
        (Err(run_error), Ok(())) => Err(run_error),
        (Err(run_error), Err(trace_error)) => Err(run_error.context(format!(
            "also failed to finalize cang seccomp audit trace: {trace_error:#}"
        ))),
    }
}

fn cleanup_managed_task_after_vm_exit(config: &LaunchConfig, task_state_dir: &Path) -> Result<()> {
    remove_ephemeral_swap_disks(config, task_state_dir);
    cleanup_managed_task_after_vm_exit_with(
        config,
        task_state_dir,
        || prepared_root::cleanup_existing(config, task_state_dir),
        || cleanup_task_rootfs_dir(task_state_dir, &UnsharedBtrfsRootfsCommands),
    )
}

/// A `--swap-disk` file is ephemeral even when the task rootfs is preserved or
/// the launcher already exited on a detached launch: once the VM worker is
/// gone, unlink it. The path is derived only from this launch's task state
/// directory, never from an arbitrary attached disk path.
fn remove_ephemeral_swap_disks(config: &LaunchConfig, task_state_dir: &Path) {
    if !config
        .disks
        .iter()
        .any(|disk| disk.id == crate::runtime::swap_disk::SWAP_DISK_ID)
    {
        return;
    }
    let path = task_state_dir.join(crate::runtime::swap_disk::SWAP_DISK_FILE_NAME);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!(
            path = %path.display(),
            "failed to remove ephemeral swap disk after VM exit: {err}"
        ),
    }
}

fn cleanup_managed_task_after_vm_exit_with<PreparedRootCleanup, TaskRootfsCleanup>(
    config: &LaunchConfig,
    task_state_dir: &Path,
    cleanup_prepared_root: PreparedRootCleanup,
    cleanup_task_rootfs: TaskRootfsCleanup,
) -> Result<()>
where
    PreparedRootCleanup: FnOnce() -> Result<()>,
    TaskRootfsCleanup: FnOnce() -> Result<()>,
{
    let Some(managed) = &config.managed_session else {
        return Ok(());
    };
    task_control::remove_active_task(task_state_dir)?;
    let _ = std::fs::remove_file(&managed.attach_socket);
    if managed.cleanup_task_rootfs_on_exit {
        cleanup_prepared_root()
            .context("failed to clean up cang prepared-root before managed task rootfs removal")?;
        cleanup_task_rootfs()?;
    }
    Ok(())
}

pub(crate) fn task_state_dir_from_config_path(config_path: &Path) -> Result<&Path> {
    config_path.parent().ok_or_else(|| {
        anyhow!(
            "cang launch config '{}' must live inside a task state directory",
            config_path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::LogLevel;
    use crate::runtime::launch::config::ManagedSessionConfig;
    use crate::runtime::seccomp::{AuditMode, raw_strace_path};
    use anyhow::anyhow;
    use std::cell::RefCell;
    use std::os::unix::net::UnixListener;

    #[test]
    fn managed_cleanup_runs_prepared_root_fallback_before_task_dir_removal() {
        let temp = tempfile::tempdir().expect("tempdir");
        let task_dir = temp.path().join("task");
        std::fs::create_dir_all(&task_dir).expect("task dir");
        let config = managed_config(&task_dir, true);
        let calls = RefCell::new(Vec::new());

        cleanup_managed_task_after_vm_exit_with(
            &config,
            &task_dir,
            || {
                calls.borrow_mut().push("prepared-root");
                Ok(())
            },
            || {
                calls.borrow_mut().push("task-rootfs");
                Ok(())
            },
        )
        .expect("managed cleanup should succeed");

        assert_eq!(calls.into_inner(), vec!["prepared-root", "task-rootfs"]);
    }

    #[test]
    fn managed_cleanup_skips_rootfs_cleanup_when_preserving_task_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let task_dir = temp.path().join("task");
        std::fs::create_dir_all(&task_dir).expect("task dir");
        let config = managed_config(&task_dir, false);
        let calls = RefCell::new(Vec::new());

        cleanup_managed_task_after_vm_exit_with(
            &config,
            &task_dir,
            || {
                calls.borrow_mut().push("prepared-root");
                Ok(())
            },
            || {
                calls.borrow_mut().push("task-rootfs");
                Ok(())
            },
        )
        .expect("managed cleanup should succeed");

        assert!(calls.into_inner().is_empty());
    }

    #[test]
    fn helper_cleanup_removes_only_the_task_dir_swap_file_even_when_preserving_task_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let task_dir = temp.path().join("task");
        std::fs::create_dir_all(&task_dir).expect("task dir");
        let swap_path = task_dir.join(crate::runtime::swap_disk::SWAP_DISK_FILE_NAME);
        std::fs::write(&swap_path, b"not really a swap disk").expect("swap file");
        let other_path = task_dir.join("other.raw");
        std::fs::write(&other_path, b"keep").expect("other disk");
        let arbitrary_path = temp.path().join("outside.raw");
        std::fs::write(&arbitrary_path, b"keep").expect("outside disk");
        let mut config = managed_config(&task_dir, false);
        config
            .disks
            .push(crate::runtime::launch::config::DiskAttachment {
                id: crate::runtime::swap_disk::SWAP_DISK_ID.to_owned(),
                path: arbitrary_path.clone(),
                read_only: false,
            });
        config
            .disks
            .push(crate::runtime::launch::config::DiskAttachment {
                id: "cang-other".to_owned(),
                path: other_path.clone(),
                read_only: false,
            });

        remove_ephemeral_swap_disks(&config, &task_dir);

        assert!(!swap_path.exists(), "the task-dir swap file is unlinked");
        assert!(
            arbitrary_path.exists(),
            "a disk.path outside task_state_dir is never unlinked"
        );
        assert!(
            other_path.exists(),
            "an ordinary attached disk is left alone"
        );
    }

    #[test]
    fn managed_cleanup_removes_only_external_attach_socket() {
        let temp = tempfile::tempdir().expect("tempdir");
        let task_dir = temp.path().join("task");
        let runtime_dir = temp.path().join("runtime");
        std::fs::create_dir_all(&task_dir).expect("task dir");
        std::fs::create_dir_all(&runtime_dir).expect("runtime dir");
        let attach_socket = runtime_dir.join("attach.sock");
        let unrelated_socket = runtime_dir.join("unrelated.sock");
        let attach_listener = UnixListener::bind(&attach_socket).expect("attach socket");
        let unrelated_listener = UnixListener::bind(&unrelated_socket).expect("unrelated socket");
        let mut config = managed_config(&task_dir, false);
        config.managed_session.as_mut().unwrap().attach_socket = attach_socket.clone();

        cleanup_managed_task_after_vm_exit_with(
            &config,
            &task_dir,
            || panic!("prepared-root cleanup should be skipped"),
            || panic!("task rootfs cleanup should be skipped"),
        )
        .expect("managed cleanup should succeed");

        drop(attach_listener);
        assert!(!attach_socket.exists());
        assert!(unrelated_socket.exists());
        drop(unrelated_listener);
    }

    #[test]
    fn vm_worker_status_contextualizes_cleanup_failure_after_observed_guest_exit() {
        let err = vm_worker_status_result(0, Some(anyhow!("cleanup failure")), Some(127))
            .expect_err("cleanup failure should surface");
        let message = format!("{err:#}");

        assert!(message.contains("cleanup failure"));
        assert!(message.contains("managed guest exited with status 127"));
    }

    #[test]
    fn vm_worker_status_keeps_nonzero_worker_failure_without_observed_guest_exit() {
        let err = vm_worker_status_result(127 << 8, None, None)
            .expect_err("nonzero worker status should fail");

        assert!(format!("{err:#}").contains("cang VM worker exited with status 127"));
    }

    #[test]
    fn vm_worker_status_accepts_nonzero_after_observed_managed_guest_exit() {
        vm_worker_status_result(1 << 8, None, Some(130))
            .expect_err("different worker status should not be explained by observed guest exit");

        vm_worker_status_result(130 << 8, None, Some(130))
            .expect("parent-observed managed guest exit should explain duplicate worker status");
    }

    #[test]
    fn vm_worker_status_combines_cleanup_and_worker_status_after_observed_guest_exit() {
        let err = vm_worker_status_result(1 << 8, Some(anyhow!("cleanup failure")), Some(127))
            .expect_err("cleanup failure should surface with both contexts");
        let message = format!("{err:#}");

        assert!(message.contains("cleanup failure"));
        assert!(message.contains("managed guest exited with status 127"));
        assert!(message.contains("cang VM worker exited with status 1"));
    }

    #[test]
    fn audit_finalization_runs_even_when_vm_worker_result_failed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let trace_path = temp.path().join("trace.jsonl");
        std::fs::write(
            raw_strace_path(&trace_path),
            format!(
                "[pid 123] memfd_create(\"{}\", MFD_CLOEXEC) = 5\n\
                 [pid 123] close(5) = 0\n\
                 [pid 123] openat(AT_FDCWD, \"/x\", O_RDONLY) = 3\n",
                seccomp::AUDIT_START_MARKER_NAME
            ),
        )
        .expect("raw trace");
        let seccomp = SeccompMode::Audit(AuditMode::Full {
            trace_path: trace_path.clone(),
        });

        let err = finalize_helper_seccomp_audit(Err(anyhow!("readiness failed")), &seccomp)
            .expect_err("original failure should be preserved");

        assert!(format!("{err:#}").contains("readiness failed"));
        let trace = std::fs::read_to_string(trace_path).expect("finalized trace");
        assert!(trace.contains("\"syscall\":\"openat\""));
    }

    #[test]
    fn gap_audit_finalization_threads_baseline_policy_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let trace_path = temp.path().join("denied.jsonl");
        let policy_path = temp.path().join("policy.json");
        std::fs::write(
            &policy_path,
            r#"{
              "main_thread": {
                "mismatch_action": "trap",
                "match_action": "allow",
                "filter": [
                  { "syscall": "memfd_create" },
                  { "syscall": "openat" }
                ]
              }
            }"#,
        )
        .expect("policy");
        std::fs::write(
            raw_strace_path(&trace_path),
            format!(
                "[pid 123] memfd_create(\"{}\", MFD_CLOEXEC) = 5\n\
                 [pid 123] close(5) = 0\n\
                 [pid 123] openat(AT_FDCWD, \"/already-allowed\", O_RDONLY) = 3\n\
                 [pid 123] ioctl(3, KVM_RUN, 0) = 0\n",
                seccomp::AUDIT_START_MARKER_NAME
            ),
        )
        .expect("raw trace");
        let seccomp = SeccompMode::Audit(AuditMode::Gap {
            baseline_policy_path: policy_path,
            trace_path: trace_path.clone(),
        });

        finalize_helper_seccomp_audit(Ok(()), &seccomp).expect("finalize gap audit");

        let trace = std::fs::read_to_string(trace_path).expect("finalized trace");
        assert!(!trace.contains("\"syscall\":\"openat\""));
        assert!(trace.contains("\"syscall\":\"ioctl\""));
    }

    #[test]
    fn audit_finalization_failure_is_context_on_vm_worker_failure() {
        let temp = tempfile::tempdir().expect("tempdir");
        let seccomp = SeccompMode::Audit(AuditMode::Full {
            trace_path: temp.path().join("missing.jsonl"),
        });

        let err = finalize_helper_seccomp_audit(Err(anyhow!("readiness failed")), &seccomp)
            .expect_err("combined error should fail");
        let message = format!("{err:#}");

        assert!(message.contains("readiness failed"));
        assert!(message.contains("also failed to finalize cang seccomp audit trace"));
    }

    fn managed_config(task_dir: &Path, cleanup_task_rootfs_on_exit: bool) -> LaunchConfig {
        LaunchConfig {
            task_rootfs: task_dir.join("rootfs"),
            hostname: "cang-test".to_owned(),
            mounts: Vec::new(),
            host_nix_overlay: None,
            guest_init_override: None,
            workspace_relay: None,
            disks: Vec::new(),
            ram_mib: 1024,
            vcpus: 1,
            log_level: LogLevel::Info,
            network_mode: NetworkMode::Tsi,
            gpu_mode: crate::runtime::vm::gpu::GpuMode::Off,
            gpu_shm_bytes: None,
            zero_copy_shm: false,
            zero_message_open: None,
            no_flush: None,
            cache_symlinks: None,
            negative_entry_millis: None,
            new_perms: crate::runtime::launch::config::GuestPermissions::default(),
            publish: Vec::new(),
            workdir: "/workspace".to_owned(),
            exec_path: "/bin/sh".to_owned(),
            argv: Vec::new(),
            env: Vec::new(),
            guest_config_env: Vec::new(),
            passt_fd: None,
            pulse_bridge: None,
            waypipe: None,
            exec: None,
            managed_session: Some(ManagedSessionConfig {
                attach_socket: task_dir.join("attach.sock"),
                pty_socket: PathBuf::from("/tmp/cang-1000/pty-0123456789abcdef.sock"),
                protocol_version: 1,
                attach_socket_uid: 1000,
                attach_socket_gid: 1000,
                cleanup_task_rootfs_on_exit,
                guest_kernel_console_log: task_dir.join("guest-kernel-console.log"),
            }),
            seccomp: Default::default(),
            landlock: Default::default(),
            balloon: crate::runtime::session::balloon::BalloonMode::Off,
            console_backpressure: false,
        }
    }
}
