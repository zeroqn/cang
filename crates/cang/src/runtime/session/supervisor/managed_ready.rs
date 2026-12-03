//! Managed-session readiness.
//!
//! A managed session serves its terminal over the console port, so the fact this
//! waits for is the guest pump's own status file (`state=ready` or `state=failed`
//! in the task dir). Once the pump is serving, the worker's relay socket is handed
//! to the caller and the exec socket - bound by the worker as the guest's uid - is
//! repaired the same way. Both hand-overs happen inside the worker's namespace:
//! only the identity that created a socket can `chown` it.

use anyhow::{Context, Result, bail};
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::runtime::launch::config::{ExecConfig, ManagedSessionConfig};
use crate::runtime::session::supervisor::identity::{
    FilesystemIdentityScope, RealFilesystemIdentityScope,
};
use crate::runtime::session::supervisor::vm_child::VmWorkerGuard;
use crate::runtime::vm::network::status_exit_code;

pub(crate) const MANAGED_ATTACH_READY_TIMEOUT_ENV: &str = "CANG_MANAGED_ATTACH_READY_TIMEOUT_SECS";
pub(crate) const MANAGED_HELPER_READY_TIMEOUT_ENV: &str = "CANG_MANAGED_HELPER_READY_TIMEOUT_SECS";
const DEFAULT_READY_TIMEOUT_SECS: u64 = 120;
const READY_POLL: Duration = Duration::from_millis(25);
const ATTACH_SOCKET_MODE: u32 = 0o600;

/// Readiness for the console-port arm (map `pty-on-console`, ticket 02's host
/// half): the guest pump announces itself on the status channel, because this
/// arm never binds the guest vsock attach socket. Once it has, the worker's relay
/// socket is handed to the caller so the CLI can connect to it.
fn wait_for_console_port_ready<F>(
    managed: &ManagedSessionConfig,
    exec: Option<&ExecConfig>,
    timeout: Duration,
    ops: &impl SocketOps,
    identity_scope: &impl FilesystemIdentityScope,
    mut poll_worker: F,
) -> Result<()>
where
    F: FnMut() -> Result<Option<i32>>,
{
    let candidates = console_port_status_paths(managed);
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = poll_worker()? {
            bail!(
                "vm-worker-exited-before-ready while waiting for the console-port pump status '{}': {}",
                candidates[0].display(),
                status_description(status)
            );
        }
        match console_port_status(managed) {
            // The guest said why it could not serve the pump: report that instead
            // of waiting out the whole timeout and blaming the transport.
            Some(ConsolePortStatus::Failed(path, body)) => bail!(
                "the console-port pump refused to start: {} says:\n{}",
                path.display(),
                body.trim_end()
            ),
            Some(ConsolePortStatus::Ready(_)) => {
                let socket = cang_console_pty::relay::socket_path(
                    managed
                        .guest_kernel_console_log
                        .parent()
                        .unwrap_or(Path::new(".")),
                );
                identity_scope
                    .with_namespace_root(|| repair_console_port_socket(managed, &socket, ops))
                    .with_context(|| {
                        format!(
                            "failed to hand the console-port relay socket '{}' to the caller",
                            socket.display()
                        )
                    })?;
                // The exec socket is the worker's too, and this arm never runs
                // the vsock readiness path that repairs it there: without this,
                // `cang exec` on a console-port task fails with EACCES on the
                // socket the worker bound as the guest's uid.
                if let Some(exec) = exec {
                    identity_scope
                        .with_namespace_root(|| {
                            repair_exec_socket_with_namespace_root(exec, ops)
                        })
                        .with_context(|| {
                            format!(
                                "failed to repair libkrun exec socket '{}' with namespace-root filesystem identity",
                                exec.socket.display()
                            )
                        })?;
                }
                return Ok(());
            }
            None => {}
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for the console-port pump status (tried '{}' and '{}'; the guest never announced its pump)",
                candidates[0].display(),
                candidates[1].display()
            );
        }
        thread::sleep(READY_POLL);
    }
}

/// Hand the worker's relay socket to the caller: chown it to the attach socket's
/// uid/gid and tighten it, exactly as the libkrun attach socket is handed over.
/// The worker binds it as the guest's own uid, which the CLI cannot connect to.
fn repair_console_port_socket(
    managed: &ManagedSessionConfig,
    socket: &Path,
    ops: &impl SocketOps,
) -> Result<()> {
    ops.chown(socket, managed.attach_socket_uid, managed.attach_socket_gid)
        .with_context(|| format!("failed to chown '{}'", socket.display()))?;
    ops.chmod(socket, ATTACH_SOCKET_MODE)
        .with_context(|| format!("failed to chmod '{}'", socket.display()))?;
    Ok(())
}

/// Where a guest-written `/run/cang/pty-port.status` lands on the host.
///
/// The guest binds `/run/cang` onto the rendezvous share's `status` directory
/// (`cang-guest-init` `runtime::cang::ensure_status_channel_mounted`), and the
/// share is the rootfs snapshot on a block root and the prepared root otherwise
/// (`docs/adr/0010`), so the file appears under one of those two names next to
/// the task directory the kernel console log already names. Measured: a
/// block-root launch writes it at `rootfs-btrfs-snapshot/status/pty-port.status`.
fn console_port_status_paths(managed: &ManagedSessionConfig) -> Vec<PathBuf> {
    let task_dir = managed
        .guest_kernel_console_log
        .parent()
        .unwrap_or(Path::new("."));
    ["rootfs-btrfs-snapshot", "prepared-root"]
        .iter()
        .map(|share| task_dir.join(share).join("status").join("pty-port.status"))
        .collect()
}

/// The pump's status file, as far as the host cares: ready, failed (with the
/// guest's own reason), or still starting.
enum ConsolePortStatus {
    /// The path is kept for the log line a caller may print.
    Ready(#[allow(dead_code)] PathBuf),
    Failed(PathBuf, String),
}

fn console_port_status(managed: &ManagedSessionConfig) -> Option<ConsolePortStatus> {
    for path in console_port_status_paths(managed) {
        let Ok(body) = fs::read_to_string(&path) else {
            continue;
        };
        if status_is_ready(&body) {
            return Some(ConsolePortStatus::Ready(path));
        }
        if body.lines().any(|line| line.trim() == "state=failed") {
            return Some(ConsolePortStatus::Failed(path, body));
        }
    }
    None
}

fn status_is_ready(body: &str) -> bool {
    body.lines().any(|line| line.trim() == "state=ready")
}

#[derive(Debug, Clone, Copy)]
struct ReadyOptions {
    timeout: Duration,
}

impl ReadyOptions {
    fn from_env() -> Result<Self> {
        Ok(Self {
            timeout: managed_attach_ready_timeout()?,
        })
    }
}

trait SocketOps {
    fn symlink_metadata(&self, path: &Path) -> std::io::Result<fs::Metadata>;
    fn chown(&self, path: &Path, uid: u32, gid: u32) -> std::io::Result<()>;
    fn chmod(&self, path: &Path, mode: u32) -> std::io::Result<()>;
}

struct RealSocketOps;

impl SocketOps for RealSocketOps {
    fn symlink_metadata(&self, path: &Path) -> std::io::Result<fs::Metadata> {
        fs::symlink_metadata(path)
    }

    fn chown(&self, path: &Path, uid: u32, gid: u32) -> std::io::Result<()> {
        let path = c_path(path)?;
        // SAFETY: path is NUL-terminated; fchownat is called with no-follow so
        // a replaced symlink is not followed during ownership repair.
        let rc = unsafe {
            libc::fchownat(
                libc::AT_FDCWD,
                path.as_ptr(),
                uid,
                gid,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn chmod(&self, path: &Path, mode: u32) -> std::io::Result<()> {
        let path = c_path(path)?;
        // SAFETY: path is NUL-terminated; fchmodat is called with no-follow so
        // a replaced symlink is not followed during mode repair.
        let rc = unsafe {
            libc::fchmodat(
                libc::AT_FDCWD,
                path.as_ptr(),
                mode as libc::mode_t,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

pub(crate) fn wait_for_managed_attach_socket(
    managed: &ManagedSessionConfig,
    exec: Option<&ExecConfig>,
    worker: &mut VmWorkerGuard,
) -> Result<()> {
    wait_for_managed_attach_socket_with(
        managed,
        exec,
        ReadyOptions::from_env()?,
        &RealSocketOps,
        &RealFilesystemIdentityScope,
        || worker.try_wait(),
    )
}

pub(crate) fn managed_helper_ready_timeout() -> Result<Duration> {
    let attach_timeout = managed_attach_ready_timeout()?;
    match std::env::var(MANAGED_HELPER_READY_TIMEOUT_ENV) {
        Ok(value) => parse_positive_duration_secs(MANAGED_HELPER_READY_TIMEOUT_ENV, &value),
        Err(std::env::VarError::NotPresent) => Ok(attach_timeout + Duration::from_secs(10)),
        Err(err) => Err(anyhow::Error::new(err)
            .context(format!("failed to read {MANAGED_HELPER_READY_TIMEOUT_ENV}"))),
    }
}

fn managed_attach_ready_timeout() -> Result<Duration> {
    duration_from_env_secs(MANAGED_ATTACH_READY_TIMEOUT_ENV, DEFAULT_READY_TIMEOUT_SECS)
}

fn duration_from_env_secs(name: &str, default_secs: u64) -> Result<Duration> {
    match std::env::var(name) {
        Ok(value) => parse_positive_duration_secs(name, &value),
        Err(std::env::VarError::NotPresent) => Ok(Duration::from_secs(default_secs)),
        Err(err) => Err(anyhow::Error::new(err).context(format!("failed to read {name}"))),
    }
}

fn parse_positive_duration_secs(name: &str, value: &str) -> Result<Duration> {
    let secs = value.parse::<u64>().with_context(|| {
        format!("{name} must be a positive integer number of seconds, got '{value}'")
    })?;
    if secs == 0 {
        bail!("{name} must be greater than zero seconds");
    }
    Ok(Duration::from_secs(secs))
}

/// Wait for the managed session to be ready.
fn wait_for_managed_attach_socket_with<F>(
    managed: &ManagedSessionConfig,
    exec: Option<&ExecConfig>,
    options: ReadyOptions,
    ops: &impl SocketOps,
    identity_scope: &impl FilesystemIdentityScope,
    mut poll_worker: F,
) -> Result<()>
where
    F: FnMut() -> Result<Option<i32>>,
{
    // The session serves its terminal over the console port, so its readiness fact
    // is the guest pump's own status file: there is no guest vsock attach socket to
    // probe and no handshake to wait for. The relay socket the worker publishes is
    // handed to the caller once the pump says it is ready.
    wait_for_console_port_ready(
        managed,
        exec,
        options.timeout,
        ops,
        identity_scope,
        &mut poll_worker,
    )
}

fn repair_exec_socket_with_namespace_root(exec: &ExecConfig, ops: &impl SocketOps) -> Result<()> {
    let path = &exec.socket;
    ops.chown(path, exec.socket_uid, exec.socket_gid)
        .with_context(|| {
            format!(
                "failed to chown libkrun exec socket '{}' to {}:{}",
                path.display(),
                exec.socket_uid,
                exec.socket_gid
            )
        })?;
    ops.chmod(path, ATTACH_SOCKET_MODE).with_context(|| {
        format!(
            "failed to chmod libkrun exec socket '{}' to {:o}",
            path.display(),
            ATTACH_SOCKET_MODE
        )
    })?;
    verify_exec_socket(exec, ops)
}

fn verify_exec_socket(exec: &ExecConfig, ops: &impl SocketOps) -> Result<()> {
    let metadata = ops.symlink_metadata(&exec.socket).with_context(|| {
        format!(
            "failed to re-stat repaired libkrun exec socket '{}'",
            exec.socket.display()
        )
    })?;
    if !metadata.file_type().is_socket() {
        bail!(
            "repaired libkrun exec path '{}' is no longer a Unix socket",
            exec.socket.display()
        );
    }
    if metadata.uid() != exec.socket_uid || metadata.gid() != exec.socket_gid {
        bail!(
            "repaired libkrun exec socket '{}' has owner {}:{}, expected {}:{}",
            exec.socket.display(),
            metadata.uid(),
            metadata.gid(),
            exec.socket_uid,
            exec.socket_gid
        );
    }
    let actual_mode = metadata.permissions().mode() & 0o777;
    if actual_mode != ATTACH_SOCKET_MODE {
        bail!(
            "repaired libkrun exec socket '{}' has mode {:o}, expected {:o}",
            exec.socket.display(),
            actual_mode,
            ATTACH_SOCKET_MODE
        );
    }
    Ok(())
}

fn c_path(path: &Path) -> std::io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
}

fn status_description(status: i32) -> String {
    match status_exit_code(status) {
        Some(code) => format!("exited with status {code}"),
        None => "exited due to signal".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cang_attach_protocol::PROTOCOL_VERSION;
    use std::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    use std::os::unix::net::UnixListener;
    use tempfile::tempdir;

    struct NoopIdentityScope;

    /// Socket repairs are no-ops here: the real ones chown a socket to the
    /// attach uid, which a test process cannot do.
    struct NoopSocketOps;

    impl SocketOps for NoopSocketOps {
        fn symlink_metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
            std::fs::symlink_metadata(path)
        }

        fn chown(&self, _path: &Path, _uid: u32, _gid: u32) -> std::io::Result<()> {
            Ok(())
        }

        fn chmod(&self, _path: &Path, _mode: u32) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Socket repairs are no-ops here: the real ones chown a socket to the
    /// attach uid, which a test process cannot do.
    impl FilesystemIdentityScope for NoopIdentityScope {
        fn with_namespace_root<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
            operation()
        }
    }

    /// A managed config whose `guest_kernel_console_log` parent is `task_dir`,
    /// which is how the console-port arm finds its status file.
    fn console_port_managed_config(task_dir: &Path) -> ManagedSessionConfig {
        ManagedSessionConfig {
            attach_socket: task_dir.join("attach.sock"),
            guest_port: 50_426,
            protocol_version: PROTOCOL_VERSION,
            attach_socket_uid: 1000,
            attach_socket_gid: 1000,
            cleanup_task_rootfs_on_exit: false,
            guest_kernel_console_log: task_dir.join("guest-kernel-console.log"),
        }
    }

    struct EnvGuard {
        _lock: MutexGuard<'static, ()>,
        entries: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn unset(names: impl IntoIterator<Item = &'static str>) -> Self {
            let _lock = ENV_LOCK.lock().unwrap();
            let mut entries = Vec::new();
            for name in names {
                entries.push((name, std::env::var(name).ok()));
                unsafe { std::env::remove_var(name) };
            }
            Self { _lock, entries }
        }

        fn set(values: impl IntoIterator<Item = (&'static str, &'static str)>) -> Self {
            let _lock = ENV_LOCK.lock().unwrap();
            let mut entries = Vec::new();
            for (name, value) in values {
                entries.push((name, std::env::var(name).ok()));
                unsafe { std::env::set_var(name, value) };
            }
            Self { _lock, entries }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in self.entries.drain(..).rev() {
                match value {
                    Some(value) => unsafe { std::env::set_var(name, value) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
        }
    }

    #[test]
    fn parse_positive_duration_secs_accepts_positive_seconds() {
        assert_eq!(
            parse_positive_duration_secs("TEST_TIMEOUT", "120").unwrap(),
            Duration::from_secs(120)
        );
    }

    #[test]
    fn parse_positive_duration_secs_rejects_zero() {
        let err = parse_positive_duration_secs("TEST_TIMEOUT", "0").unwrap_err();
        assert!(format!("{err:#}").contains("must be greater than zero"));
    }

    #[test]
    fn parse_positive_duration_secs_rejects_non_integer() {
        let err = parse_positive_duration_secs("TEST_TIMEOUT", "slow").unwrap_err();
        assert!(format!("{err:#}").contains("must be a positive integer number of seconds"));
    }

    #[test]
    fn managed_helper_ready_timeout_defaults_to_attach_timeout_plus_margin() {
        let _guard = EnvGuard::unset([
            MANAGED_ATTACH_READY_TIMEOUT_ENV,
            MANAGED_HELPER_READY_TIMEOUT_ENV,
        ]);

        assert_eq!(
            managed_helper_ready_timeout().unwrap(),
            Duration::from_secs(DEFAULT_READY_TIMEOUT_SECS + 10)
        );
    }

    #[test]
    fn managed_helper_ready_timeout_uses_explicit_override() {
        let _guard = EnvGuard::set([
            (MANAGED_ATTACH_READY_TIMEOUT_ENV, "180"),
            (MANAGED_HELPER_READY_TIMEOUT_ENV, "190"),
        ]);

        assert_eq!(
            managed_helper_ready_timeout().unwrap(),
            Duration::from_secs(190)
        );
    }

    #[test]
    fn repairs_exec_socket_owner_and_mode() {
        let temp = tempdir().unwrap();
        let socket_path = temp.path().join("exec.sock");
        let _listener = UnixListener::bind(&socket_path).unwrap();
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o755)).unwrap();
        let exec = crate::runtime::launch::config::ExecConfig {
            socket: socket_path.clone(),
            guest_port: 7778,
            protocol_version: 1,
            socket_uid: unsafe { libc::getuid() },
            socket_gid: unsafe { libc::getgid() },
        };

        repair_exec_socket_with_namespace_root(&exec, &RealSocketOps).unwrap();

        let metadata = fs::symlink_metadata(&socket_path).unwrap();
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.uid(), exec.socket_uid);
        assert_eq!(metadata.gid(), exec.socket_gid);
        assert_eq!(metadata.permissions().mode() & 0o777, ATTACH_SOCKET_MODE);
    }

    #[test]
    fn console_port_arm_readiness_hands_the_exec_socket_over_too() {
        // This arm never runs the vsock readiness path that repairs the exec
        // socket, so without this `cang exec` on a console-port task fails with
        // EACCES on a socket the worker bound as the guest's uid - measured live
        // while probing a stalled session.
        let temp = tempfile::tempdir().expect("tempdir");
        let managed = console_port_managed_config(temp.path());
        let status_path = console_port_status_paths(&managed)[0].clone();
        std::fs::create_dir_all(status_path.parent().unwrap()).expect("status dir");
        std::fs::write(&status_path, "state=ready\nport=cang-pty\n").expect("status file");
        let exec = crate::runtime::launch::config::ExecConfig {
            socket: temp.path().join("exec.sock"),
            guest_port: 50_427,
            protocol_version: PROTOCOL_VERSION,
            // The socket this test binds carries the real identity, and the
            // repair verifies it after chowning.
            socket_uid: unsafe { libc::geteuid() },
            socket_gid: unsafe { libc::getegid() },
        };

        let chowned = std::cell::RefCell::new(Vec::new());
        struct RecordingSocketOps<'a>(&'a std::cell::RefCell<Vec<std::path::PathBuf>>);
        impl SocketOps for RecordingSocketOps<'_> {
            fn symlink_metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
                std::fs::symlink_metadata(path)
            }
            fn chown(&self, path: &Path, _uid: u32, _gid: u32) -> std::io::Result<()> {
                self.0.borrow_mut().push(path.to_path_buf());
                Ok(())
            }
            fn chmod(&self, path: &Path, mode: u32) -> std::io::Result<()> {
                // The repair tightens the socket and then verifies it, so the
                // recording ops must apply the mode for real.
                let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
                std::fs::set_permissions(path, mode)
            }
        }
        // Both paths must be real Unix sockets for the repair's own verification.
        let relay = cang_console_pty::relay::socket_path(temp.path());
        let _exec_listener =
            std::os::unix::net::UnixListener::bind(&exec.socket).expect("exec socket");
        let _relay_listener = std::os::unix::net::UnixListener::bind(&relay).expect("relay socket");

        wait_for_console_port_ready(
            &managed,
            Some(&exec),
            Duration::from_secs(1),
            &RecordingSocketOps(&chowned),
            &NoopIdentityScope,
            || Ok(None),
        )
        .expect("a ready pump hands both sockets over");
        let seen = chowned.borrow().clone();
        assert!(
            seen.contains(&exec.socket),
            "the exec socket must be handed to the caller, saw {seen:?}"
        );
    }

    #[test]
    fn console_port_arm_readiness_is_the_guest_pump_status_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let managed = console_port_managed_config(temp.path());
        let status_path = console_port_status_paths(&managed)[0].clone();
        std::fs::create_dir_all(status_path.parent().unwrap()).expect("status dir");
        std::fs::write(&status_path, "state=ready\nport=cang-pty\n").expect("status file");
        let mut polls = 0;
        wait_for_console_port_ready(
            &managed,
            None,
            Duration::from_secs(1),
            &NoopSocketOps,
            &NoopIdentityScope,
            || {
                polls += 1;
                Ok(None)
            },
        )
        .expect("a ready status file satisfies readiness");
        assert!(polls <= 1, "the first poll already saw the file");
    }

    #[test]
    fn console_port_arm_readiness_waits_for_the_file_and_reports_a_dead_worker() {
        let temp = tempfile::tempdir().expect("tempdir");
        let managed = console_port_managed_config(temp.path());
        let status_path = console_port_status_paths(&managed)[0].clone();
        std::fs::create_dir_all(status_path.parent().unwrap()).expect("status dir");

        let mut polls = 0;
        let err = wait_for_console_port_ready(
            &managed,
            None,
            Duration::from_millis(50),
            &NoopSocketOps,
            &NoopIdentityScope,
            || {
                polls += 1;
                Ok(None)
            },
        )
        .expect_err("an absent status file is not readiness");
        let message = format!("{err:#}");
        assert!(
            message.contains("timed out waiting for the console-port pump status"),
            "unexpected message: {message}"
        );
        assert!(polls > 1, "the gate polls until its deadline");

        let err = wait_for_console_port_ready(
            &managed,
            None,
            Duration::from_millis(50),
            &NoopSocketOps,
            &NoopIdentityScope,
            || Ok(Some(0)),
        )
        .expect_err("a dead worker is reported");
        let message = format!("{err:#}");
        assert!(
            message.contains(
                "vm-worker-exited-before-ready while waiting for the console-port pump status"
            ),
            "unexpected message: {message}"
        );
    }

    #[test]
    fn a_partial_status_file_is_not_readiness() {
        assert!(!status_is_ready("state=starting\n"));
        assert!(!status_is_ready(""));
        assert!(status_is_ready("state=ready\n"));
        assert!(status_is_ready("port=cang-pty\nstate=ready\n"));
    }

    #[test]
    fn a_failed_pump_is_reported_instead_of_waiting_out_the_timeout() {
        // The guest says why it could not serve the pump; the gate must relay that
        // rather than sit for the whole timeout and blame the transport.
        let temp = tempfile::tempdir().expect("tempdir");
        let managed = console_port_managed_config(temp.path());
        let status_path = console_port_status_paths(&managed)[0].clone();
        std::fs::create_dir_all(status_path.parent().unwrap()).expect("status dir");
        std::fs::write(
            &status_path,
            "state=failed\nreason=cannot-open-port\nport=cang-pty\nerror=no such port\n",
        )
        .expect("status file");
        let started = Instant::now();
        let err = wait_for_console_port_ready(
            &managed,
            None,
            Duration::from_secs(30),
            &NoopSocketOps,
            &NoopIdentityScope,
            || Ok(None),
        )
        .expect_err("a failed pump is a refusal, not a wait");
        let message = format!("{err:#}");
        assert!(
            message.contains("refused to start") && message.contains("cannot-open-port"),
            "unexpected message: {message}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the gate must report immediately, not wait out the timeout"
        );
    }
}
