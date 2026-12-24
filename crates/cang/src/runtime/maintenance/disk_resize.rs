//! Grow-only resize for the workspace's raw persistent disks.
//!
//! `disk resize --containers` and `disk resize --workspace-disk` do the same two
//! things: grow the host sparse image, then boot one narrow maintenance VM that
//! mounts the image and has the guest expand its btrfs filesystem. Only the disk,
//! the guest-side resize target and the report label differ, so they differ here
//! as one enum.
//!
//! The build disk `disk resize --build` used to grow is retired (wayfinder ticket
//! 27): no launch creates one, so the command is a named refusal in
//! `DiskCommand::validate` and there is no third enum arm for it.

use anyhow::{Context, Result, anyhow, bail};
use std::env;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cli::DiskMaintenanceOptions;
use crate::runtime::fork_child;
use crate::runtime::launch::components::persistent_disks::raw_btrfs::RawBtrfsDisk;
use crate::runtime::launch::components::persistent_disks::{
    container_store_attachment, container_store_raw_disk_env_pairs, grow_container_store, workspace,
};
use crate::runtime::launch::config::{DiskAttachment, LaunchConfig, NetworkMode};
use crate::runtime::launch::plan::ImageSelection;
use crate::runtime::session::rootfs::guest_init::resolve_guest_init_with_entrypoint;
use crate::runtime::session::rootfs::image_source::{HostBuildahCommands, OciProcessConfig};
use crate::runtime::session::rootfs::task::{
    HostBtrfsRootfsCommands, TaskRootfsLease, TaskRootfsManager,
};
use crate::runtime::session::task_control::{
    ProcfsInspector, WorkspaceTaskGateReport, ensure_workspace_has_no_running_tasks,
};
use crate::runtime::vm::gpu::GpuMode;
use crate::runtime::vm::libkrun::{DirectLibkrunLauncher, LinkedLibkrunApi};
use crate::runtime::vm::prepared_root;
use crate::state::StateLayout;

use super::MAINTENANCE_VM_ARG;
use super::namespace;

/// The launch config a maintenance VM's own process reads back.
const MAINTENANCE_LAUNCH_CONF: &str = "maintenance-launch.conf";

const CONTAINER_STORE_TASK_PREFIX: &str = "container-store-resize";
pub(crate) const WORKSPACE_DISK_TASK_PREFIX: &str = "workspace-disk-resize";

/// The state-root raw disk a maintenance run grows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskKind {
    ContainerStore,
}

impl DiskKind {
    fn grow(self, state_root: &Path, target_size_bytes: u64) -> Result<RawBtrfsDisk> {
        match self {
            Self::ContainerStore => grow_container_store(state_root, target_size_bytes),
        }
    }

    fn attachment(self, disk: &RawBtrfsDisk) -> DiskAttachment {
        match self {
            Self::ContainerStore => container_store_attachment(disk),
        }
    }

    fn env_pairs(self, disk: &RawBtrfsDisk) -> Vec<(String, String)> {
        match self {
            Self::ContainerStore => container_store_raw_disk_env_pairs(disk).to_vec(),
        }
    }

    /// The `cang-guest-init internal resize` target the maintenance VM runs.
    fn guest_target(self) -> &'static str {
        match self {
            Self::ContainerStore => "containers",
        }
    }

    fn hostname(self) -> &'static str {
        match self {
            Self::ContainerStore => "cang-container-store-maintenance",
        }
    }

    fn task_prefix(self) -> &'static str {
        match self {
            Self::ContainerStore => CONTAINER_STORE_TASK_PREFIX,
        }
    }

    fn report_action(self) -> &'static str {
        match self {
            Self::ContainerStore => "resized-container-store",
        }
    }

    /// How the size parser names the disk in its errors.
    fn size_label(self) -> &'static str {
        match self {
            Self::ContainerStore => "container-store size",
        }
    }

    /// The command a user reruns after the host image grew but the guest resize
    /// failed - rerunnable, because both disks accept the already-reached size.
    fn rerun_command(self, size: &str) -> String {
        match self {
            Self::ContainerStore => format!("cang disk resize --containers {size}"),
        }
    }
}

/// Grow `kind`'s host image to `size`, then have a maintenance VM expand its
/// btrfs filesystem to the new device size.
pub(crate) fn resize(
    kind: DiskKind,
    size: &str,
    options: &DiskMaintenanceOptions,
    runner: &impl MaintenanceVmRunner,
) -> Result<String> {
    let layout = current_state_layout()?;
    let task_report = ensure_workspace_has_no_running_tasks(layout.root_dir(), &ProcfsInspector)?;
    let target_size_bytes = parse_size_bytes(size, kind)?;
    let disk = kind.grow(layout.root_dir(), target_size_bytes)?;

    run_guest_resize(kind, &layout, options, &disk, runner).with_context(|| {
        format!(
            "cang grew the host {} disk '{}' to {} bytes but failed to resize the guest btrfs filesystem; fix the reported VM/guest issue and rerun `{}`",
            kind.size_label(),
            disk.path.display(),
            target_size_bytes,
            kind.rerun_command(size)
        )
    })?;

    Ok(render_report(
        kind.report_action(),
        &disk.path,
        disk.size_bytes,
        &task_report,
    ))
}

/// Grow the workspace image `path` names to `size`, then have a maintenance VM
/// expand its btrfs filesystem to the new device size.
///
/// This is the only resize that acts on a user-named path rather than on a
/// state-root disk, so it validates the image (btrfs, a regular file, already
/// there) instead of creating one: creation belongs to the launch, and a `cang
/// disk resize` on a typo must not mkfs over it.
pub(crate) fn resize_workspace_image(
    path: &Path,
    size: &str,
    options: &DiskMaintenanceOptions,
    runner: &impl MaintenanceVmRunner,
) -> Result<String> {
    let layout = current_state_layout()?;
    let task_report = ensure_workspace_has_no_running_tasks(layout.root_dir(), &ProcfsInspector)?;
    let path = resolve_disk_path(path)?;
    // A device is the host's to size: cang cannot truncate one, and re-sizing its
    // filesystem alone would be a silent half-operation.
    if let Some(device_bytes) = workspace::block_device_size_for_cli(&path)? {
        anyhow::bail!(
            "'{}' is a block device ({}), and cang does not resize a host device: it has the \
             size its owner gave it, so change that on the host and the guest's btrfs will \
             expand on its next mount",
            path.display(),
            device_bytes
        );
    }
    let target_size_bytes = parse_size_bytes_for_label(size, WORKSPACE_SIZE_LABEL)?;
    let disk = workspace::grow(&path, target_size_bytes)?;

    run_maintenance_guest(
        WORKSPACE_DISK_TASK_PREFIX,
        WORKSPACE_DISK_HOSTNAME,
        vec![
            "internal".to_owned(),
            "resize".to_owned(),
            "workspace".to_owned(),
        ],
        vec![workspace::attachment(&disk)],
        workspace::env_pairs(&disk).to_vec(),
        &layout,
        options,
        runner,
    )
    .with_context(|| {
        format!(
            "cang grew the host workspace image '{}' to {} bytes but failed to resize the guest btrfs filesystem; fix the reported VM/guest issue and rerun `{}`",
            disk.unit.display(),
            target_size_bytes,
            workspace_rerun_command(&disk.unit, size)
        )
    })?;

    // The report names the directory the caller typed, not the image inside it:
    // the image's path is cang's own and `--workspace-disk` no longer accepts it.
    Ok(render_report(
        "resized-workspace-disk",
        &disk.unit,
        disk.size_bytes,
        &task_report,
    ))
}

const WORKSPACE_DISK_HOSTNAME: &str = "cang-workspace-disk-maintenance";
const WORKSPACE_SIZE_LABEL: &str = "workspace disk size";

/// The command to rerun, naming the directory the user gave - the image inside it is
/// cang's detail, and printing it would hand back a spelling the CLI refuses.
fn workspace_rerun_command(path: &Path, size: &str) -> String {
    format!(
        "cang disk resize --workspace-disk {} {size}",
        path.display()
    )
}

/// Resolve a user-named disk path against the current directory, exactly as the
/// `--workspace-disk` launch flag resolves it.
pub(crate) fn resolve_disk_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    Ok(env::current_dir()
        .context("failed to resolve the current directory for a disk path")?
        .join(path))
}

fn run_guest_resize(
    kind: DiskKind,
    layout: &StateLayout,
    options: &DiskMaintenanceOptions,
    disk: &RawBtrfsDisk,
    runner: &impl MaintenanceVmRunner,
) -> Result<()> {
    run_maintenance_guest(
        kind.task_prefix(),
        kind.hostname(),
        vec![
            "internal".to_owned(),
            "resize".to_owned(),
            kind.guest_target().to_owned(),
        ],
        vec![kind.attachment(disk)],
        kind.env_pairs(disk),
        layout,
        options,
        runner,
    )
}

/// One maintenance VM: materialize a rootfs from the image, boot it with `argv` and
/// the disks it needs, run `run` against that VM, then clean the rootfs up whether
/// the guest succeeded or not.
///
/// `run` is where the caller differs: a resize only needs "did it succeed", while
/// the workspace auto-grow reads a value off the guest console.
#[allow(clippy::too_many_arguments)]
pub(crate) fn with_maintenance_guest<T>(
    task_prefix: &str,
    hostname: &str,
    argv: Vec<String>,
    attachments: Vec<DiskAttachment>,
    env: Vec<(String, String)>,
    layout: &StateLayout,
    options: &DiskMaintenanceOptions,
    run: impl FnOnce(&LaunchConfig, &Path) -> Result<T>,
) -> Result<T> {
    let manager = TaskRootfsManager::new(layout.root_dir().to_path_buf(), layout.image_cache_dir());
    let task_id = maintenance_task_id(task_prefix)?;
    let handle = manager.materialize_btrfs_from_buildah(
        &image_selection(options),
        &task_id,
        false,
        &HostBuildahCommands,
        &HostBtrfsRootfsCommands,
    )?;
    let lease = TaskRootfsLease::new(handle, HostBtrfsRootfsCommands);
    let run_result = {
        let handle = lease.handle();
        let guest_init = resolve_guest_init_with_entrypoint(
            handle.rootfs_path(),
            options.guest_init.as_deref(),
            &handle.process_config().entrypoint,
        )?;
        let config = maintenance_launch_config(
            hostname,
            handle.rootfs_path(),
            &guest_init.guest_exec_path,
            guest_init.override_mount,
            attachments,
            env,
            argv,
            options,
            handle.process_config(),
        )?;
        run(&config, handle.task_dir())
    };
    let cleanup_result = lease.cleanup();
    match (run_result, cleanup_result) {
        (Ok(value), Ok(_)) => Ok(value),
        (Ok(_), Err(cleanup_error)) => Err(cleanup_error),
        (Err(run_error), Ok(_)) => Err(run_error),
        (Err(run_error), Err(cleanup_error)) => Err(cleanup_error.context(format!(
            "failed to clean cang maintenance rootfs after guest error: {run_error:#}"
        ))),
    }
}

/// One maintenance VM whose only job is a guest-side action's exit status.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_maintenance_guest(
    task_prefix: &str,
    hostname: &str,
    argv: Vec<String>,
    attachments: Vec<DiskAttachment>,
    env: Vec<(String, String)>,
    layout: &StateLayout,
    options: &DiskMaintenanceOptions,
    runner: &impl MaintenanceVmRunner,
) -> Result<()> {
    with_maintenance_guest(
        task_prefix,
        hostname,
        argv,
        attachments,
        env,
        layout,
        options,
        |config, task_state_dir| runner.run(config, task_state_dir),
    )
}

#[allow(clippy::too_many_arguments)]
fn maintenance_launch_config(
    hostname: &str,
    task_rootfs: &Path,
    guest_init_exec: &str,
    guest_init_override: Option<crate::runtime::launch::config::GuestInitOverrideMount>,
    attachments: Vec<DiskAttachment>,
    disk_env: Vec<(String, String)>,
    argv: Vec<String>,
    options: &DiskMaintenanceOptions,
    process_config: &OciProcessConfig,
) -> Result<LaunchConfig> {
    let mut env = disk_env;
    if let Some(path) = process_config
        .env
        .iter()
        .find_map(|entry| entry.strip_prefix("PATH=").map(str::to_owned))
    {
        env.push(("PATH".to_owned(), path));
    }
    if options.log_settings.level.enables_debug() {
        env.push(("CANG_GUEST_DEBUG".to_owned(), "1".to_owned()));
    }

    Ok(LaunchConfig {
        task_rootfs: task_rootfs.to_path_buf(),
        hostname: hostname.to_owned(),
        mounts: Vec::new(),
        host_nix_overlay: None,
        guest_init_override,
        disks: attachments,
        ram_mib: maintenance_ram_mib(options.mem_gib)?,
        vcpus: 1,
        log_level: options.log_settings.level,
        network_mode: NetworkMode::Tsi,
        gpu_mode: GpuMode::Off,
        gpu_shm_bytes: None,
        zero_copy_shm: false,
        zero_message_open: None,
        no_flush: None,
        cache_symlinks: None,
        negative_entry_millis: None,
        new_perms: crate::runtime::launch::config::GuestPermissions::default(),
        publish: Vec::new(),
        workdir: "/".to_owned(),
        exec_path: guest_init_exec.to_owned(),
        argv,
        env,
        guest_config_env: Vec::new(),
        passt_fd: None,
        pulse_bridge: None,
        waypipe: None,
        exec: None,
        managed_session: None,
        workspace_relay: None,
        seccomp: Default::default(),
        landlock: crate::runtime::landlock::LandlockMode::Off,
        balloon: crate::runtime::session::balloon::BalloonMode::Off,
        console_backpressure: false,
    })
}

fn maintenance_ram_mib(mem_gib: Option<u32>) -> Result<u32> {
    let gib = mem_gib.unwrap_or(1);
    if gib == 0 {
        bail!("maintenance VM memory must be greater than 0 GiB");
    }
    gib.checked_mul(1024)
        .ok_or_else(|| anyhow!("maintenance VM memory is too large"))
}

pub(crate) trait MaintenanceVmRunner {
    fn run(&self, config: &LaunchConfig, task_state_dir: &Path) -> Result<()>;

    /// The same run, with the guest console captured instead of inherited.
    ///
    /// The guest's console *is* its stdin/stdout/stderr (libkrun's default console
    /// device), so a guest that prints a value and exits hands it back here.
    fn run_capturing(&self, _config: &LaunchConfig, _task_state_dir: &Path) -> Result<Vec<u8>> {
        bail!("this maintenance VM runner cannot capture the guest console")
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct HostMaintenanceVmRunner;

impl HostMaintenanceVmRunner {
    /// The maintenance VM as its own process, wrapped in the keep-id user
    /// namespace: preparing the root, mounting the disk and starting `libkrun`
    /// need privileges a rootless caller only has inside one, while the rootfs
    /// materialization that already happened must stay outside it.
    fn command(config: &LaunchConfig, task_state_dir: &Path) -> Result<std::process::Command> {
        let config_path = task_state_dir.join(MAINTENANCE_LAUNCH_CONF);
        config.write_to(&config_path)?;
        let exe = std::env::current_exe()
            .context("failed to resolve the cang executable for a maintenance VM")?;
        let mut command = std::process::Command::new(exe);
        command
            .arg("internal")
            .arg(MAINTENANCE_VM_ARG)
            .arg(&config_path);
        namespace::wrap(&mut command)?;
        Ok(command)
    }
}

impl MaintenanceVmRunner for HostMaintenanceVmRunner {
    fn run(&self, config: &LaunchConfig, task_state_dir: &Path) -> Result<()> {
        let mut command = Self::command(config, task_state_dir)?;
        let status = command.status().with_context(|| {
            format!(
                "failed to start the cang maintenance VM for '{}'",
                config.hostname
            )
        })?;
        if status.success() {
            Ok(())
        } else {
            bail!("cang maintenance VM exited with status {status}")
        }
    }

    fn run_capturing(&self, config: &LaunchConfig, task_state_dir: &Path) -> Result<Vec<u8>> {
        let output = Self::command(config, task_state_dir)?
            .output()
            .with_context(|| {
                format!(
                    "failed to start the cang maintenance VM for '{}'",
                    config.hostname
                )
            })?;
        if !output.status.success() {
            bail!(
                "cang maintenance VM exited with status {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stdout).trim()
            );
        }
        // Both streams: the guest's own `println!` and its `eprintln!` are the same
        // console, and a Rust process does not have to pick one.
        let mut console = output.stdout;
        console.extend_from_slice(&output.stderr);
        Ok(console)
    }
}

/// The maintenance VM's own process, inside the namespace: prepare the root, hand
/// libkrun the prepared root as its rootfs, boot in a child, unmount.
pub(crate) fn run_maintenance_vm(config_path: &Path) -> Result<()> {
    let config = LaunchConfig::read_from(config_path)?;
    let task_state_dir = config_path
        .parent()
        .ok_or_else(|| anyhow!("cang maintenance launch config has no directory"))?;
    let prepared_root = prepared_root::prepare(&config, task_state_dir)?;
    // libkrun boots the *prepared* root - that is where the guest init override and
    // the disk's grafts live - not the bare task rootfs.
    let config = config.with_root_export(prepared_root.root().to_path_buf());
    let run_result = (|| -> Result<()> {
        config.write_guest_config_to_rootfs()?;
        run_vmm_in_child(&config)
    })();
    let unmount_result = prepared_root.unmount();
    match (run_result, unmount_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(err)) => Err(err),
        (Err(err), Ok(())) => Err(err),
        (Err(err), Err(unmount_err)) => Err(err.context(format!(
            "and failed to unmount the prepared root: {unmount_err:#}"
        ))),
    }
}

fn run_vmm_in_child(config: &LaunchConfig) -> Result<()> {
    // SAFETY: fork only duplicates this process. The maintenance CLI has not
    // started the VMM yet and runs no other thread, so the child has no inherited
    // lock to block on.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        bail!(
            "failed to fork the cang maintenance VM: {}",
            std::io::Error::last_os_error()
        );
    }
    if pid == 0 {
        let api = LinkedLibkrunApi::new();
        let result = DirectLibkrunLauncher::new(api).start_enter_profiled_with_pre_enter_hook(
            config,
            None,
            || Ok(()),
        );
        if let Err(err) = result {
            fork_child::report_child_error(format!("cang maintenance VM: {err:#}\n").as_bytes());
            fork_child::exit_child(1);
        }
        fork_child::exit_child(0);
    }
    let status = wait_for_guest_exit(pid)?;
    if status == 0 {
        Ok(())
    } else {
        bail!("cang maintenance VM exited with status {status}")
    }
}

fn wait_for_guest_exit(pid: libc::pid_t) -> Result<i32> {
    let mut status: libc::c_int = 0;
    loop {
        // SAFETY: waiting on the child forked immediately above.
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        if rc >= 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err).context("failed to wait for the cang maintenance VM");
    }
    if libc::WIFEXITED(status) {
        return Ok(libc::WEXITSTATUS(status));
    }
    if libc::WIFSIGNALED(status) {
        bail!(
            "cang maintenance VM was killed by signal {}",
            libc::WTERMSIG(status)
        );
    }
    bail!("cang maintenance VM ended with an unrecognised wait status {status}")
}

pub(super) fn current_state_layout() -> Result<StateLayout> {
    let cwd = env::current_dir()?
        .canonicalize()
        .context("failed to canonicalize current directory for cang disk maintenance")?;
    let xdg_state_home = env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    let xdg_config_home = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home_dir = env::var_os("HOME").map(PathBuf::from);
    let config =
        crate::config::state::read_config(xdg_config_home.as_deref(), home_dir.as_deref())?;
    crate::state::resolve_state_layout_from_parts(
        &cwd,
        xdg_state_home.as_deref(),
        home_dir.as_deref(),
        config.state_location_override(),
    )
}

fn image_selection(options: &DiskMaintenanceOptions) -> ImageSelection {
    match &options.image {
        Some(reference) => ImageSelection::Explicit {
            reference: reference.clone(),
        },
        None if options.pull_latest => ImageSelection::CanonicalWithRefresh,
        None => ImageSelection::PreferLocalhostThenCanonical,
    }
}

fn maintenance_task_id(prefix: &str) -> Result<String> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before unix epoch")?
        .as_secs();
    Ok(format!("{prefix}-{ts}"))
}

pub(super) fn render_report(
    action: &str,
    path: &Path,
    size_bytes: u64,
    task_report: &WorkspaceTaskGateReport,
) -> String {
    let mut output = String::new();
    if !task_report.stale_task_ids.is_empty() {
        output.push_str(&format!(
            "stale-tasks-ignored\t{}\n",
            task_report.stale_task_ids.join(",")
        ));
    }
    output.push_str(&format!("{action}\t{}\t{}\n", path.display(), size_bytes));
    output
}

fn parse_size_bytes(value: &str, kind: DiskKind) -> Result<u64> {
    parse_size_bytes_for_label(value, kind.size_label())
}

/// The same `<digits>[K|M|G|T|KiB|MiB|GiB|TiB]` grammar, labelled by the caller,
/// so `--workspace-size` refuses what `cang disk resize` refuses.
pub(crate) fn parse_size_bytes_for_label(value: &str, label: &str) -> Result<u64> {
    let value = value.trim();
    if value.is_empty() {
        bail!("{label} must not be empty");
    }
    if value.starts_with('-') || value.starts_with('+') {
        bail!("{label} must be an unsigned whole number");
    }
    let digit_len = value
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .map(char::len_utf8)
        .sum::<usize>();
    if digit_len == 0 {
        bail!("{label} must start with digits");
    }
    let (number, suffix) = value.split_at(digit_len);
    if number.len() != value.len() && value[digit_len..].starts_with('.') {
        bail!("{label} must be a whole number, not a fraction");
    }
    let amount = number
        .parse::<u64>()
        .with_context(|| format!("{label} number is too large"))?;
    if amount == 0 {
        bail!("{label} must be greater than zero");
    }
    let multiplier = size_multiplier(suffix, label)?;
    amount
        .checked_mul(multiplier)
        .ok_or_else(|| anyhow!("{label} overflows u64 bytes"))
}

fn size_multiplier(suffix: &str, label: &str) -> Result<u64> {
    match suffix.to_ascii_lowercase().as_str() {
        "" => Ok(1),
        "k" | "kib" => Ok(1024),
        "m" | "mib" => Ok(1024_u64.pow(2)),
        "g" | "gib" => Ok(1024_u64.pow(3)),
        "t" | "tib" => Ok(1024_u64.pow(4)),
        _ => bail!(
            "unsupported {label} suffix '{suffix}'; use bytes, K, M, G, T, KiB, MiB, GiB, or TiB"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::LogLevel;
    use crate::runtime::launch::components::persistent_disks::raw_btrfs::RawBtrfsDisk;
    use cang_workspace_disk::raw_btrfs::RawBtrfsDiskStatus;

    #[test]
    fn size_parser_accepts_frozen_whole_number_binary_suffix_grammar() {
        let kind = DiskKind::ContainerStore;
        assert_eq!(parse_size_bytes("1", kind).unwrap(), 1);
        assert_eq!(parse_size_bytes("1K", kind).unwrap(), 1024);
        assert_eq!(parse_size_bytes("2m", kind).unwrap(), 2 * 1024_u64.pow(2));
        assert_eq!(parse_size_bytes("3GiB", kind).unwrap(), 3 * 1024_u64.pow(3));
        assert_eq!(parse_size_bytes("4tib", kind).unwrap(), 4 * 1024_u64.pow(4));
        assert_eq!(
            parse_size_bytes(" 128G ", kind).unwrap(),
            128 * 1024_u64.pow(3)
        );
    }

    #[test]
    fn size_parser_rejects_invalid_values() {
        for value in [
            "",
            "   ",
            "0",
            "-1",
            "+1",
            "1.5G",
            "1GB",
            "G",
            "18446744073709551616",
            "18446744073709551615T",
        ] {
            parse_size_bytes(value, DiskKind::ContainerStore)
                .expect_err("invalid size should fail");
        }
    }

    /// The same grammar under the label the caller names, so a workspace-image
    /// error names the workspace image rather than the container store.
    #[test]
    fn size_parser_names_the_disk_it_parsed() {
        let err = parse_size_bytes_for_label("1.5G", WORKSPACE_SIZE_LABEL)
            .expect_err("fraction should fail");
        assert!(
            format!("{err:#}").contains("workspace disk size"),
            "{err:#}"
        );
        assert!(!format!("{err:#}").contains("container-store"), "{err:#}");
    }

    #[test]
    fn maintenance_launch_config_is_slim_and_targets_internal_container_resize() {
        let disk = test_disk(
            Path::new("/state/cang-containers.raw"),
            "cang-containers",
            "CANG_CONTAINERS",
        );
        let kind = DiskKind::ContainerStore;
        let config = maintenance_launch_config(
            kind.hostname(),
            Path::new("/rootfs"),
            "/nix/store/hash/bin/cang-guest-init",
            None,
            vec![kind.attachment(&disk)],
            kind.env_pairs(&disk),
            vec![
                "internal".to_owned(),
                "resize".to_owned(),
                kind.guest_target().to_owned(),
            ],
            &test_options(),
            &OciProcessConfig::default(),
        )
        .expect("config should build");

        assert!(config.mounts.is_empty());
        assert!(config.host_nix_overlay.is_none());
        assert_eq!(config.disks.len(), 1);
        assert_eq!(config.disks[0].id, "cang-containers");
        assert_eq!(config.hostname, "cang-container-store-maintenance");
        assert_eq!(config.exec_path, "/nix/store/hash/bin/cang-guest-init");
        assert_eq!(config.argv, ["internal", "resize", "containers"]);
        assert!(
            config
                .env
                .iter()
                .any(|(key, value)| key == "CANG_CONTAINERS_STORE" && value == "raw-disk")
        );
        assert!(config.guest_config_env.is_empty());
    }

    /// The workspace image's maintenance VM attaches only that image and asks the
    /// guest to resize it; the guest finds it by the id and label the launch contract
    /// already uses.
    #[test]
    fn workspace_disk_maintenance_config_targets_internal_workspace_resize() {
        let disk = workspace::WorkspaceDisk {
            backing: workspace::Backing::Image,
            unit: PathBuf::from("/data/work"),
            path: PathBuf::from("/data/work/workspace.raw"),
            size_bytes: 64 * 1024 * 1024 * 1024,
            status: workspace::WorkspaceDiskStatus::Reused,
        };
        let config = maintenance_launch_config(
            WORKSPACE_DISK_HOSTNAME,
            Path::new("/rootfs"),
            "/nix/store/hash/bin/cang-guest-init",
            None,
            vec![workspace::attachment(&disk)],
            workspace::env_pairs(&disk).to_vec(),
            vec![
                "internal".to_owned(),
                "resize".to_owned(),
                "workspace".to_owned(),
            ],
            &test_options(),
            &OciProcessConfig::default(),
        )
        .expect("config should build");

        assert_eq!(config.disks.len(), 1);
        assert_eq!(config.disks[0].id, workspace::ID);
        assert_eq!(config.disks[0].path, Path::new("/data/work/workspace.raw"));
        assert_eq!(config.hostname, "cang-workspace-disk-maintenance");
        assert_eq!(config.argv, ["internal", "resize", "workspace"]);
        assert!(
            config
                .env
                .iter()
                .any(|(key, value)| key == cang_workspace_disk::workspace::ID_ENV
                    && value == workspace::ID)
        );
        assert!(config.env.iter().any(|(key, value)| key
            == cang_workspace_disk::workspace::LABEL_ENV
            && value == workspace::LABEL));
    }

    #[test]
    fn render_report_includes_stale_task_info_without_blocking() {
        let output = render_report(
            "reset-container-store",
            Path::new("/state/cang-containers.raw"),
            64,
            &WorkspaceTaskGateReport {
                stale_task_ids: vec!["task-a".to_owned(), "task-b".to_owned()],
            },
        );

        assert!(output.contains("stale-tasks-ignored\ttask-a,task-b"));
        assert!(output.contains("reset-container-store\t/state/cang-containers.raw\t64"));
    }

    #[test]
    fn host_grow_failure_message_is_not_labeled_as_guest_failure() {
        let err =
            parse_size_bytes("1.5G", DiskKind::ContainerStore).expect_err("fraction should fail");
        assert!(!format!("{err:#}").contains("guest btrfs"));
    }

    #[test]
    fn rerun_command_matches_each_disk_subcommand() {
        assert_eq!(
            DiskKind::ContainerStore.rerun_command("128G"),
            "cang disk resize --containers 128G"
        );
        assert_eq!(
            workspace_rerun_command(Path::new("/data/work"), "96G"),
            "cang disk resize --workspace-disk /data/work 96G"
        );
    }

    fn test_options() -> DiskMaintenanceOptions {
        DiskMaintenanceOptions {
            image: None,
            pull_latest: false,
            guest_init: None,
            mem_gib: None,
            log_settings: crate::logging::LogSettings::resolve(Some(LogLevel::Info), false, None),
        }
    }

    fn test_disk(path: &Path, id: &str, label: &str) -> RawBtrfsDisk {
        RawBtrfsDisk {
            path: path.to_path_buf(),
            id: id.to_owned(),
            label: label.to_owned(),
            size_bytes: 128 * 1024 * 1024 * 1024,
            status: RawBtrfsDiskStatus::Reused,
        }
    }
}
