use anyhow::{Context, Result};
use std::env;
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

use crate::cli::{ContainerStoreBackend, RuntimeOptions, VolumeSpec};
use crate::config;
use crate::logging::LogLevel;
use crate::naming::derive_workspace_slug;
use crate::runtime::host_tools;
use crate::runtime::landlock::LandlockMode;
use crate::runtime::launch::components::mounts;
use crate::runtime::launch::components::persistent_disks::workspace;
use crate::runtime::launch::config::{
    AllocatorMode, BalloonMode, BindMount, BindMountSourceKind, GuestPermissions, NIX_TARGET,
    NetworkMode, PulseServer, WORKSPACE_TARGET, canonical_mount_target,
};
use crate::runtime::seccomp::{self, AuditMode, SeccompMode};
use crate::runtime::vm::gpu::GpuMode;
use crate::state::{self, StateLayout};
use crate::task_rootfs::TaskRootfsBackend;
use crate::{DEFAULT_FALLBACK_IMAGE, DEFAULT_IMAGE};

/// Resolved host-side launch intent and session inputs.
///
/// `LaunchPlan` is built from CLI/config/environment before any task rootfs or
/// helper/libkrun execution contract is materialized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaunchPlan {
    pub(crate) workspace_dir: PathBuf,
    pub(crate) workspace_slug: String,
    pub(crate) hostname: String,
    pub(crate) state_layout: StateLayout,
    pub(crate) image_cache_dir: PathBuf,
    pub bind_mounts: Vec<BindMount>,
    pub(crate) image_selection: ImageSelection,
    pub(crate) task_rootfs_backend: TaskRootfsBackend,
    pub(crate) container_store_backend: ContainerStoreBackend,
    pub(crate) guest_init: Option<PathBuf>,
    /// The `/workspace` disk this launch serves, already resolved to an absolute
    /// path, and the size a missing image is created at.
    pub(crate) workspace_disk: Option<PathBuf>,
    /// The creation size for a missing image; `None` means the caller did not
    /// ask, so an existing image of any size is accepted.
    pub(crate) workspace_disk_size_bytes: Option<u64>,
    /// `--workspace-format`: format a block device cang found empty. Only ever set
    /// with a device; the prepare path refuses it for an image.
    pub(crate) workspace_disk_format: bool,
    /// `--swap-disk` policy: automatic `ram / 2` (default), off, or an explicit
    /// preallocated size for this launch's guest swap overflow disk.
    pub(crate) swap_disk: crate::runtime::swap_disk::SwapDiskPolicy,
    /// Whether this launch also mounts the launch directory on the host, served
    /// by the guest's `/workspace` tree (`--workspace-relay`).
    pub(crate) workspace_relay: bool,
    /// Whether this launch *is* a workspace server (`cang workspace serve`): the
    /// mount lives as long as the VM, the image lease is exclusive, and the
    /// teardown order is unmount-then-stop.
    pub(crate) workspace_server: bool,
    pub(crate) mem_gib: Option<u32>,
    pub(crate) network_mode: NetworkMode,
    pub(crate) pulse: Option<PulseServer>,
    pub(crate) gpu_mode: GpuMode,
    pub(crate) gpu_shm_bytes: Option<u64>,
    pub(crate) zero_copy_shm: bool,
    pub(crate) zero_message_open: Option<bool>,
    pub(crate) no_flush: Option<bool>,
    pub(crate) cache_symlinks: Option<bool>,
    pub(crate) negative_entry_millis: Option<u64>,
    pub(crate) wayland: bool,
    /// Whether this launch asks the guest for a sched_ext scheduler (`--scx`).
    /// The guest starts one by default; only `--scx=off` changes its environment.
    pub(crate) scx_enabled: bool,
    /// `--console-backpressure`: bounded virtio-console TX backpressure
    /// (default on; `=off` opts out).
    pub(crate) console_backpressure: bool,
    /// `--balloon`: automatic balloon inflation for this launch (default auto, off opt-out).
    pub(crate) balloon: BalloonMode,
    /// `--registry`: what this launch may do about the service registry.
    pub(crate) registry: crate::runtime::registry::RegistryMode,
    pub(crate) waypipe: bool,
    pub(crate) waypipe_socket: Option<PathBuf>,
    pub(crate) new_perms: GuestPermissions,
    pub(crate) publish: Vec<String>,
    pub(crate) guest_command: Vec<String>,
    pub(crate) debug: bool,
    pub(crate) log_level: LogLevel,
    pub(crate) profile: bool,
    pub(crate) root: bool,
    pub(crate) daemon: bool,
    pub(crate) seccomp: SeccompMode,
    pub(crate) landlock: LandlockMode,
    pub(crate) allocator: AllocatorMode,
    pub(crate) preserve_debug: bool,
    pub(crate) freeze_record: bool,
    /// Whether the guest's `/` is composed over a read-only btrfs image of the
    /// image's farm. On by default; `--no-block-root` or `[root] block = false`
    /// turns it off, and the flag wins over the config.
    pub(crate) block_root: bool,
    pub(crate) config_diagnostics: ConfigDiagnostics,
}

impl LaunchPlan {
    pub(crate) fn from_env(options: RuntimeOptions, workspace_dir: PathBuf) -> Result<Self> {
        let xdg_state_home = env::var_os("XDG_STATE_HOME").map(PathBuf::from);
        let xdg_config_home = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let home_dir = env::var_os("HOME").map(PathBuf::from);

        Self::from_env_values(
            options,
            workspace_dir,
            xdg_state_home.as_deref(),
            xdg_config_home.as_deref(),
            home_dir.as_deref(),
        )
    }

    fn from_env_values(
        options: RuntimeOptions,
        workspace_dir: PathBuf,
        xdg_state_home: Option<&Path>,
        xdg_config_home: Option<&Path>,
        home_dir: Option<&Path>,
    ) -> Result<Self> {
        let waypipe = options.waypipe.is_some();
        let waypipe_socket = resolve_waypipe(&options)?;
        let config = config::state::read_config(xdg_config_home, home_dir)?;
        let state_layout = state::resolve_state_layout_from_parts(
            &workspace_dir,
            xdg_state_home,
            home_dir,
            config.state_location_override(),
        )?;
        let workspace_slug = derive_workspace_slug(&workspace_dir);
        let hostname = derive_runtime_hostname(&workspace_slug);
        let image_cache_dir = state_layout.image_cache_dir();
        let home_dir = home_dir.ok_or_else(|| {
            anyhow::anyhow!("HOME is not set; cang cannot prepare built-in home/tool bind mounts")
        })?;
        let container_store_backend = options
            .container_store_backend
            .unwrap_or(ContainerStoreBackend::DEFAULT);
        let workspace_disk = resolve_workspace_disk(
            options.workspace_disk.as_deref(),
            options.workspace_size.as_deref(),
            &workspace_dir,
            options.workspace_format,
        )?;
        if let Some((path, _)) = &workspace_disk {
            workspace::validate_launch_unit(path)?;
        }
        let swap_disk = options
            .swap_disk
            .as_deref()
            .map(crate::runtime::swap_disk::parse_cli_policy)
            .transpose()?
            .unwrap_or(crate::runtime::swap_disk::SwapDiskPolicy::Auto);
        let workspace_server = options.workspace_serve;
        let workspace_relay = resolve_workspace_relay(
            options.workspace_relay,
            options.daemon,
            options.guest_command.is_empty(),
            workspace_disk.as_ref().map(|(path, _)| path.as_path()),
            &workspace_dir,
            workspace_server,
        )?;
        let mut bind_mounts = mounts::prepare_dev_mounts(
            &workspace_dir,
            home_dir,
            &state_layout,
            workspace_disk.is_none(),
        )?;
        bind_mounts.extend(prepare_user_volume_mounts(
            &options.volumes,
            &workspace_dir,
            bind_mounts.len(),
            workspace_disk.is_some(),
        )?);
        crate::runtime::launch::config::validate_mounts(&bind_mounts)?;
        let task_rootfs_backend = options
            .rootfs_backend
            .or_else(|| config.task_rootfs_backend())
            .unwrap_or(TaskRootfsBackend::DEFAULT);
        let seccomp = resolve_normal_launch_seccomp(options.seccomp)?;
        let landlock = resolve_normal_launch_landlock(options.landlock);
        if options.zero_copy_shm && options.gpu_mode != crate::runtime::vm::gpu::GpuMode::Drm {
            anyhow::bail!(
                "--zero-copy-shm requires --gpu=drm: the udmabuf fast path is a virtio-gpu property"
            );
        }

        Ok(Self {
            workspace_dir,
            workspace_slug,
            hostname,
            state_layout,
            image_cache_dir,
            bind_mounts,
            image_selection: ImageSelection::from_runtime_options(
                options.image,
                options.pull_latest,
            ),
            task_rootfs_backend,
            container_store_backend,
            guest_init: options.guest_init,
            workspace_disk: workspace_disk.as_ref().map(|(path, _)| path.clone()),
            workspace_disk_size_bytes: workspace_disk.as_ref().and_then(|(_, size)| *size),
            workspace_disk_format: options.workspace_format,
            swap_disk,
            workspace_relay,
            workspace_server,
            mem_gib: options.mem_gib,
            network_mode: options.network_mode,
            pulse: options.pulse,
            gpu_mode: options.gpu_mode,
            gpu_shm_bytes: options.gpu_shm_bytes,
            zero_copy_shm: options.zero_copy_shm,
            zero_message_open: options.zero_message_open,
            no_flush: options.no_flush,
            cache_symlinks: options.cache_symlinks,
            negative_entry_millis: options.negative_entry_millis,
            wayland: options.wayland,
            scx_enabled: options.scx_enabled,
            console_backpressure: options.console_backpressure,
            balloon: options.balloon,
            registry: crate::runtime::registry::RegistryMode::parse(options.registry.as_deref())?,
            waypipe,
            waypipe_socket,
            new_perms: options.new_perms,
            publish: options.publish,
            guest_command: options.guest_command,
            debug: options.log_settings.level.enables_debug(),
            log_level: options.log_settings.level,
            profile: options.profile,
            root: options.root,
            daemon: options.daemon,
            seccomp,
            landlock,
            allocator: options.allocator,
            preserve_debug: options.preserve_debug,
            freeze_record: options.freeze_record,
            // The guest root's block image is the default composition. The only
            // flag is the opt-out, so it wins over the config key, which can only
            // say the same thing more permanently.
            block_root: !options.no_block_root && config.root_block().unwrap_or(true),
            config_diagnostics: ConfigDiagnostics {
                config_path: config.path().to_path_buf(),
                config_loaded: config.loaded(),
            },
        })
    }
}
/// Resolve `--workspace-disk` against the launch directory and pick the size a
/// missing image is created at.
///
/// A relative path is taken relative to the workspace: `cang work.raw` from
/// `/foo/bar` means `/foo/bar/work.raw`, so the disk sits beside the tree it
/// replaces in the reduce-and-run sense the flag documents.
fn resolve_workspace_disk(
    path: Option<&Path>,
    size: Option<&str>,
    workspace_dir: &Path,
    format: bool,
) -> Result<Option<(PathBuf, Option<u64>)>> {
    if size.is_some() && path.is_none() {
        anyhow::bail!(
            "--workspace-size needs --workspace-disk: it sizes the image that flag names"
        );
    }
    if format && path.is_none() {
        anyhow::bail!(
            "--workspace-format needs --workspace-disk: it formats the block device that flag names"
        );
    }
    let Some(path) = path else {
        return Ok(None);
    };
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_dir.join(path)
    };
    let size_bytes = match size {
        Some(value) => Some(
            crate::runtime::maintenance::disk_resize::parse_size_bytes_for_label(
                value,
                "cang workspace disk size",
            )?,
        ),
        None => None,
    };
    Ok(Some((path, size_bytes)))
}

/// Decide whether this launch mounts the launch directory on the host through
/// the guest's relay.
///
/// `requested` is the flag's own surface: `Some(true)` is `--workspace-relay`,
/// `Some(false)` is `--no-workspace-relay`, and `None` is cang's default for a
/// `--workspace-disk` launch - mount whenever the launch can carry the mount, and
/// say why it does not otherwise.
///
/// An explicitly requested mount is refused by name, because the launch cannot
/// fix any of these itself:
///
/// * `--workspace-relay` without `--workspace-disk`: the tree the relay serves
///   is the disk's, and a launch that serves `/workspace` from the host
///   directory already gives the host that tree;
/// * with `--daemon`: a daemon launch returns while the task keeps running, and
///   the mount lives exactly as long as this cang process;
/// * with a workspace image *inside* the launch directory of a launch that
///   runs a command: the mount lands on that directory and shadows it, so the
///   image file the VM attaches disappears from its own pathname for as long as
///   the mount lives. An interactive launch may mount over it regardless, because
///   the VM has the image open before the mount can exist: `relay-pump` proves
///   the guest's relay is listening before it calls `mount(2)`, and the guest
///   starts that relay only after `mount-workspace-disk` and after booting - so
///   after the worker's `block_device_new` opened the image. A command launch
///   cannot lean on that: its command lives exactly as long as the mount and may
///   reopen the image by path itself, and `cang workspace init` seeds *from* the
///   directory the mount shadows. "Inside" is decided on the image's resolved
///   path ([`workspace::canonical_disk_path`]), so `../work.raw` beside the
///   directory is outside it. A workspace *server* is exempt in both cases: it
///   opens the image while the host directory is still visible, it holds the
///   lease file descriptor open across the mount, and `cang workspace serve
///   work.raw` from inside the served directory is the natural spelling.
///
/// The default skips the `--daemon` case with a printed reason instead, and also
/// skips a launch that runs a trailing command without saying anything: its
/// process ends with that command, so a mount appearing mid-run is not the host's
/// view of a tree it can use - `--workspace-relay` is how that launch asks for
/// it anyway. `cang workspace init` is such a launch, and seeding must not carry
/// a line about a mount it never wanted. An in-tree image on an interactive
/// launch is mounted like any other: the mount hides the image file, and the file
/// is visible at its path again once the mount is gone.
fn resolve_workspace_relay(
    requested: Option<bool>,
    daemon: bool,
    interactive: bool,
    workspace_disk: Option<&Path>,
    workspace_dir: &Path,
    serve: bool,
) -> Result<bool> {
    let forced = requested == Some(true);
    if requested == Some(false) {
        return Ok(false);
    }
    let Some(disk) = workspace_disk else {
        if forced {
            anyhow::bail!(
                "--workspace-relay requires --workspace-disk: the relay serves the guest's /workspace btrfs tree, and a launch without that disk already shares the host directory over virtio-fs"
            );
        }
        return Ok(false);
    };
    // Only an interactive launch has a default at all: a launch that runs a
    // trailing command ends with it (`cang workspace init` among them), so it is
    // neither mounted nor told why.
    if !forced && !interactive {
        return Ok(false);
    }
    if daemon {
        if forced {
            anyhow::bail!(
                "--workspace-relay cannot be used with --daemon: the host mount lives as long as the cang process, and a daemon launch returns while the task keeps running"
            );
        }
        eprintln!(
            "cang: not mounting the guest workspace on the host: a --daemon launch returns while the task keeps running, and this mount lives exactly as long as this cang process"
        );
        return Ok(false);
    }
    // The image's own path, not the spelling it arrived as: `cang ../work.raw`
    // from the served directory is a file *beside* that directory, while
    // `Path::starts_with` compares components and reads the `..` as the directory
    // itself. The mount would hide nothing, so the check cannot use the raw spelling.
    let disk_path = workspace::canonical_disk_path(disk);
    // The one spelling the mount cannot carry is an in-tree image on a launch
    // that runs a command: the command lives exactly as long as the mount and may
    // reopen the image by path itself (`cang workspace init` reads its seed
    // source from the directory the mount shadows). An interactive launch mounts
    // over it safely, on an ordering cang already relies on: the pump proves the
    // guest's relay is listening before it calls `mount(2)`, and the guest starts
    // that relay after `mount-workspace-disk` and after booting, so the worker's
    // `block_device_new` has opened the image before the mount exists - and cang
    // never reopens it by path afterwards.
    if !serve && !interactive && disk_path.starts_with(workspace_dir) {
        // Only a forced mount reaches this line: the default returned above
        // without a message, because a command launch never wanted a mount.
        anyhow::bail!(
            "--workspace-relay cannot carry a launch that runs a command when the workspace disk image '{}' is inside the launch directory '{}': the mount lands on that directory, so the image file would vanish from its own pathname for as long as the command runs; move the image outside the tree, or launch interactively",
            disk_path.display(),
            workspace_dir.display()
        );
    }
    Ok(true)
}

fn resolve_waypipe(options: &RuntimeOptions) -> Result<Option<PathBuf>> {
    let Some(Some(socket)) = &options.waypipe else {
        return Ok(None);
    };
    if !socket.is_absolute() {
        anyhow::bail!(
            "waypipe socket must be an absolute path: {}",
            socket.display()
        );
    }

    let socket_metadata = fs::metadata(socket)
        .with_context(|| format!("waypipe socket does not exist: {}", socket.display()))?;
    if !socket_metadata.file_type().is_socket() {
        anyhow::bail!(
            "waypipe transport is not a Unix socket: {}",
            socket.display()
        );
    }

    Ok(Some(socket.clone()))
}

fn resolve_normal_launch_seccomp(seccomp: Option<SeccompMode>) -> Result<SeccompMode> {
    resolve_normal_launch_seccomp_with(seccomp, host_tools::default_seccomp_policy_path)
}

fn resolve_normal_launch_seccomp_with(
    seccomp: Option<SeccompMode>,
    default_policy_path: impl FnOnce() -> Option<PathBuf>,
) -> Result<SeccompMode> {
    match seccomp {
        Some(SeccompMode::Audit(AuditMode::DefaultGap { trace_path })) => {
            let baseline_policy_path = seccomp::resolve_default_seccomp_policy_path(
                default_policy_path,
                "default seccomp gap audit",
                "pass --seccomp=audit:POLICY_JSON:TRACE_JSONL explicitly",
            )?;
            Ok(SeccompMode::Audit(AuditMode::Gap {
                baseline_policy_path,
                trace_path,
            }))
        }
        Some(seccomp) => Ok(seccomp),
        None => {
            let policy_path = seccomp::resolve_default_seccomp_policy_path(
                default_policy_path,
                "normal launch seccomp enforcement",
                "pass --seccomp=off to disable host-side seccomp for this run",
            )?;
            Ok(SeccompMode::Enforce { policy_path })
        }
    }
}

fn resolve_normal_launch_landlock(landlock: Option<LandlockMode>) -> LandlockMode {
    landlock.unwrap_or(LandlockMode::Relax)
}

fn prepare_user_volume_mounts(
    volumes: &[VolumeSpec],
    workspace_dir: &Path,
    tag_start: usize,
    workspace_disk: bool,
) -> Result<Vec<BindMount>> {
    volumes
        .iter()
        .enumerate()
        .map(|(index, volume)| {
            prepare_user_volume_mount(volume, workspace_dir, tag_start + index, workspace_disk)
        })
        .collect()
}

fn prepare_user_volume_mount(
    volume: &VolumeSpec,
    workspace_dir: &Path,
    tag_index: usize,
    workspace_disk: bool,
) -> Result<BindMount> {
    let target = validate_user_volume_target(&volume.target, workspace_disk)?;
    let source = absolute_source_path(&volume.source, workspace_dir);
    let source = fs::canonicalize(&source)
        .with_context(|| format!("failed to inspect volume source '{}'", source.display()))?;
    let metadata = fs::metadata(&source)
        .with_context(|| format!("failed to inspect volume source '{}'", source.display()))?;
    let source_kind = if metadata.is_dir() {
        BindMountSourceKind::Directory
    } else if metadata.is_file() {
        BindMountSourceKind::File
    } else {
        anyhow::bail!(
            "cang volume source '{}' must be a file or directory",
            source.display()
        );
    };
    let tag = format!("cang-user-volume-{tag_index}");
    match source_kind {
        BindMountSourceKind::Directory => Ok(BindMount {
            source,
            tag,
            target,
            source_kind,
            read_only: volume.read_only,
        }),
        BindMountSourceKind::File => Ok(BindMount::file(source, tag, target, volume.read_only)),
    }
}

fn absolute_source_path(source: &Path, workspace_dir: &Path) -> PathBuf {
    if source.is_absolute() {
        source.to_path_buf()
    } else {
        workspace_dir.join(source)
    }
}

fn validate_user_volume_target(target: &str, workspace_disk: bool) -> Result<String> {
    let target = canonical_mount_target(target)?;
    if target == NIX_TARGET {
        anyhow::bail!("cang volume target {NIX_TARGET} is reserved");
    }
    if target.contains(".config/codex") {
        anyhow::bail!("cang volume target must not include .config/codex");
    }
    // A `--workspace-disk` launch grafts the user volumes into the prepared root
    // on the host and only then mounts the disk's btrfs tree at
    // `WORKSPACE_TARGET` inside the guest, so a target there is covered by that
    // mount and the volume never appears where it was asked for. The host
    // directory launch is different: its `/workspace` graft is one more entry in
    // the same list, and a duplicate target is already rejected.
    let workspace_prefix = format!("{WORKSPACE_TARGET}/");
    if workspace_disk && (target == WORKSPACE_TARGET || target.starts_with(&workspace_prefix)) {
        anyhow::bail!(
            "cang volume target '{target}' is inside {WORKSPACE_TARGET}, which this launch mounts from its workspace disk; the disk mount would cover the volume, so use a target outside {WORKSPACE_TARGET}"
        );
    }
    Ok(target)
}

fn derive_runtime_hostname(workspace_slug: &str) -> String {
    format!("cang-{workspace_slug}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigDiagnostics {
    pub(crate) config_path: PathBuf,
    pub(crate) config_loaded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImageSelection {
    PreferLocalhostThenCanonical,
    CanonicalWithRefresh,
    Explicit {
        reference: String,
    },
    /// Refresh a tag from its registry before falling back to a cached copy.
    ExplicitRefresh {
        reference: String,
    },
}

impl ImageSelection {
    fn from_runtime_options(explicit_image: Option<String>, pull_latest: bool) -> Self {
        match explicit_image {
            Some(reference) => Self::Explicit { reference },
            None if pull_latest => Self::CanonicalWithRefresh,
            None => Self::PreferLocalhostThenCanonical,
        }
    }

    pub(crate) fn selected_reference(&self) -> &str {
        match self {
            Self::PreferLocalhostThenCanonical => DEFAULT_IMAGE,
            Self::CanonicalWithRefresh => DEFAULT_FALLBACK_IMAGE,
            Self::Explicit { reference } | Self::ExplicitRefresh { reference } => reference,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};

    use crate::cli::{ContainerStoreBackend, RuntimeOptions, VolumeSpec};
    use crate::logging::{LogLevel, LogSettings};
    use crate::runtime::landlock::LandlockMode;
    use crate::runtime::launch::config::{
        AllocatorMode, BalloonMode, BindMountSourceKind, NetworkMode,
    };
    use crate::runtime::launch::plan::{
        ImageSelection, LaunchPlan, resolve_normal_launch_landlock,
        resolve_normal_launch_seccomp_with, resolve_workspace_relay,
    };
    use crate::runtime::seccomp::{AuditMode, SeccompMode};
    use crate::task_rootfs::TaskRootfsBackend;
    use crate::{DEFAULT_FALLBACK_IMAGE, DEFAULT_IMAGE};

    fn runtime_options() -> RuntimeOptions {
        RuntimeOptions {
            image: None,
            pull_latest: false,
            debug: false,
            log_settings: LogSettings::resolve(None, false, None),
            profile: false,
            root: false,
            daemon: false,
            pty: crate::cli::PtyOptions::DEFAULT,
            seccomp: Some(SeccompMode::Off),
            landlock: None,
            new_perms: crate::runtime::launch::config::GuestPermissions::default(),
            allocator: AllocatorMode::Mimalloc,
            rootfs_backend: None,
            container_store_backend: None,
            guest_init: None,
            preserve_debug: false,
            freeze_record: false,
            workspace_disk: None,
            workspace_size: None,
            workspace_format: false,
            swap_disk: None,
            workspace_relay: None,
            workspace_serve: false,
            no_block_root: false,
            mem_gib: None,
            network_mode: NetworkMode::Tsi,
            pulse: None,
            gpu_mode: crate::runtime::vm::gpu::GpuMode::Off,
            gpu_shm_bytes: None,
            zero_copy_shm: false,
            zero_message_open: None,
            no_flush: None,
            cache_symlinks: None,
            negative_entry_millis: None,
            wayland: false,
            scx_enabled: true,
            console_backpressure: false,
            balloon: BalloonMode::Off,
            registry: None,
            workspace: None,
            waypipe: None,
            publish: Vec::new(),
            volumes: Vec::new(),
            guest_command: Vec::new(),
        }
    }

    fn plan_with(options: RuntimeOptions) -> LaunchPlan {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        LaunchPlan::from_env_values(
            options,
            PathBuf::from("/tmp/example-project"),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build")
    }

    #[test]
    fn the_relay_default_mounts_an_interactive_disk_launch_and_names_what_it_cannot() {
        let dir = Path::new("/tmp/example-project");
        let outside = Path::new("/tmp/work.raw");
        let inside = Path::new("/tmp/example-project/work.raw");

        assert!(
            resolve_workspace_relay(None, false, true, Some(outside), dir, false)
                .expect("a plain disk launch resolves"),
            "an interactive launch mounts the tree on the host by default"
        );
        assert!(
            !resolve_workspace_relay(None, false, false, Some(outside), dir, false)
                .expect("a command launch resolves"),
            "a launch that runs a trailing command ends with it, so the default skips the mount"
        );
        assert!(
            !resolve_workspace_relay(None, false, false, Some(inside), dir, false)
                .expect("a seed launch resolves"),
            "a command launch with an in-tree image is skipped without a reason line"
        );
        assert!(
            resolve_workspace_relay(Some(true), false, false, Some(outside), dir, false)
                .expect("a forced mount resolves"),
            "a command launch that asks for the mount gets it"
        );
        assert!(
            !resolve_workspace_relay(None, true, true, Some(outside), dir, false)
                .expect("a daemon launch resolves"),
            "a daemon launch returns before the mount's lifetime ends"
        );
        assert!(
            resolve_workspace_relay(None, false, true, Some(inside), dir, false)
                .expect("an in-tree image resolves"),
            "an interactive launch mounts over the image it has already opened"
        );

        // A `..` spelling whose parent chain does not exist yet, resolved without
        // the filesystem: still beside the launch directory, and still the refusal
        // when the spelling resolves back into it.
        let missing_beside = Path::new("/tmp/example-project-not-yet/../work.raw");
        let missing_dir = Path::new("/tmp/example-project-not-yet");
        assert!(
            resolve_workspace_relay(None, false, true, Some(missing_beside), missing_dir, false)
                .expect("a not-yet-created tree resolves"),
            "`..` decides where the image is even when nothing below it exists yet"
        );
        assert!(
            resolve_workspace_relay(
                None,
                false,
                true,
                Some(Path::new(
                    "/tmp/example-project-not-yet/../example-project-not-yet/work.raw"
                )),
                missing_dir,
                false
            )
            .expect("an in-tree image resolves"),
            "a spelling that resolves back into the tree is inside it, and an interactive launch mounts it"
        );
        assert!(
            resolve_workspace_relay(
                Some(true),
                false,
                false,
                Some(Path::new(
                    "/tmp/example-project-not-yet/../example-project-not-yet/work.raw"
                )),
                missing_dir,
                false
            )
            .is_err(),
            "a forced mount refuses the same image when the launch runs a command"
        );
        assert!(
            !resolve_workspace_relay(None, false, true, None, dir, false)
                .expect("a host-directory launch resolves"),
            "there is no disk tree to serve"
        );
        assert!(
            resolve_workspace_relay(None, false, true, Some(inside), dir, true)
                .expect("a workspace server resolves"),
            "a server opens the image while the host directory is still visible"
        );

        assert!(
            resolve_workspace_relay(Some(true), true, true, Some(outside), dir, false).is_err(),
            "a forced mount refuses a daemon launch"
        );
        assert!(
            resolve_workspace_relay(Some(true), false, false, Some(inside), dir, false).is_err(),
            "a forced mount refuses an in-tree image on a launch that runs a command"
        );
        assert!(
            resolve_workspace_relay(Some(true), false, true, None, dir, false).is_err(),
            "a forced mount refuses a launch without a disk"
        );
        assert!(
            resolve_workspace_relay(Some(true), false, true, Some(inside), dir, false)
                .expect("a forced in-tree mount resolves"),
            "--workspace-relay may mount over an image the VM has already opened"
        );
        assert!(
            !resolve_workspace_relay(Some(false), false, true, Some(outside), dir, false)
                .expect("an opt-out resolves"),
            "--no-workspace-relay wins over the default"
        );
    }

    /// `cang ../work.raw` from the directory the mount lands on (the spelling
    /// `docs/usage.md` documents): the image sits *beside* the tree, and the
    /// component-wise `starts_with` the check used to apply read the `..` as the
    /// directory itself, so the default skipped the mount and a forced one refused.
    #[test]
    fn a_disk_spelled_through_the_parent_directory_is_outside_the_launch_directory() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let workspace = dir.path().join("serve-here");
        fs::create_dir_all(&workspace).expect("workspace should exist");
        let beside = workspace.join("..").join("work.raw");

        assert!(
            resolve_workspace_relay(None, false, true, Some(&beside), &workspace, false)
                .expect("a disk beside the launch directory resolves"),
            "an image spelled `../work.raw` is outside the tree the mount lands on"
        );
        assert!(
            resolve_workspace_relay(Some(true), false, true, Some(&beside), &workspace, false)
                .expect("a forced mount resolves"),
            "--workspace-relay must not refuse a disk that only looks in-tree"
        );

        // The same spelling, resolving back into the tree, is still refused: the
        // check follows the path, it does not just drop `..`.
        let in_tree = workspace.join("..").join("serve-here").join("work.raw");
        assert!(
            resolve_workspace_relay(None, false, true, Some(&in_tree), &workspace, false)
                .expect("an in-tree image resolves"),
            "a spelling that resolves back into the tree is inside it, and an interactive launch mounts it"
        );
        assert!(
            resolve_workspace_relay(Some(true), false, false, Some(&in_tree), &workspace, false)
                .is_err(),
            "a forced mount refuses the same image when the launch runs a command"
        );
    }

    #[test]
    fn a_relative_workspace_disk_resolves_against_the_launch_directory() {
        let mut options = runtime_options();
        options.workspace_disk = Some(PathBuf::from("work.raw"));
        options.workspace_size = Some("8G".to_owned());

        let plan = plan_with(options);

        assert_eq!(
            plan.workspace_disk,
            Some(PathBuf::from("/tmp/example-project/work.raw"))
        );
        assert_eq!(plan.workspace_disk_size_bytes, Some(8 * 1024 * 1024 * 1024));
    }

    #[test]
    fn swap_disk_defaults_to_auto_and_its_policy_is_checked_in_the_plan() {
        use crate::runtime::swap_disk::SwapDiskPolicy;

        let default_plan = plan_with(runtime_options());
        assert_eq!(
            default_plan.swap_disk,
            SwapDiskPolicy::Auto,
            "no --swap-disk selects the automatic swap disk policy"
        );

        for (value, expected) in [
            ("16G", SwapDiskPolicy::Explicit(16 * 1024 * 1024 * 1024)),
            ("1G", SwapDiskPolicy::Explicit(1024 * 1024 * 1024)),
            ("off", SwapDiskPolicy::Off),
            ("auto", SwapDiskPolicy::Auto),
        ] {
            let mut options = runtime_options();
            options.swap_disk = Some(value.to_owned());
            assert_eq!(plan_with(options).swap_disk, expected, "value {value}");
        }

        let dir = tempfile::tempdir().expect("tempdir should exist");
        for bad in ["0", "4097", "1.5G", "16GB"] {
            let mut options = runtime_options();
            options.swap_disk = Some(bad.to_owned());
            let err = LaunchPlan::from_env_values(
                options,
                PathBuf::from("/tmp/example-project"),
                Some(dir.path().join("state").as_path()),
                Some(dir.path().join("config").as_path()),
                Some(dir.path().join("home").as_path()),
            )
            .expect_err("invalid swap disk size must be refused");
            let text = format!("{err:#}");
            assert!(
                text.contains("swap disk size"),
                "error should name the swap disk size for {bad:?}: {text}"
            );
        }
    }

    #[test]
    fn a_workspace_disk_defaults_to_the_64gib_creation_size() {
        let mut options = runtime_options();
        options.workspace_disk = Some(PathBuf::from("/tmp/work.raw"));

        let plan = plan_with(options);

        assert_eq!(plan.workspace_disk_size_bytes, None);
    }

    #[test]
    fn default_plan_prefers_local_image_and_btrfs_backend() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let workspace = PathBuf::from("/tmp/example-project");
        let plan = LaunchPlan::from_env_values(
            runtime_options(),
            workspace.clone(),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build");

        assert_eq!(plan.workspace_dir, workspace);
        assert_eq!(plan.workspace_slug, "example-project");
        assert_eq!(plan.hostname, "cang-example-project");
        assert_eq!(
            plan.image_selection,
            ImageSelection::PreferLocalhostThenCanonical
        );
        assert_eq!(plan.image_selection.selected_reference(), DEFAULT_IMAGE);
        assert_eq!(plan.task_rootfs_backend, TaskRootfsBackend::BtrfsSnapshot);
        assert_eq!(plan.container_store_backend, ContainerStoreBackend::RawDisk);
        assert_eq!(plan.log_level, LogLevel::Off);
        assert_eq!(plan.landlock, LandlockMode::Relax);
        assert!(!plan.debug);
        assert!(!plan.daemon);
        assert!(!plan.config_diagnostics.config_loaded);
    }

    #[test]
    fn normal_launch_landlock_defaults_to_relax_and_carries_explicit_modes() {
        assert_eq!(resolve_normal_launch_landlock(None), LandlockMode::Relax);
        assert_eq!(
            resolve_normal_launch_landlock(Some(LandlockMode::All)),
            LandlockMode::All
        );
        assert_eq!(
            resolve_normal_launch_landlock(Some(LandlockMode::Relax)),
            LandlockMode::Relax
        );
        assert_eq!(
            resolve_normal_launch_landlock(Some(LandlockMode::BestEffort)),
            LandlockMode::BestEffort
        );
        assert_eq!(
            resolve_normal_launch_landlock(Some(LandlockMode::Off)),
            LandlockMode::Off
        );
    }

    #[test]
    fn omitted_normal_launch_seccomp_resolves_to_valid_packaged_default_policy() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let policy = dir.path().join("default.json");
        fs::write(
            &policy,
            include_bytes!("../../../assets/seccomp/default.json"),
        )
        .expect("default policy fixture should be written");
        let seccomp = resolve_normal_launch_seccomp_with(None, || Some(policy.clone()))
            .expect("default seccomp should resolve");

        assert_eq!(
            seccomp,
            SeccompMode::Enforce {
                policy_path: policy
            }
        );
    }

    #[test]
    fn default_gap_audit_resolves_to_valid_packaged_default_policy() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let policy = dir.path().join("default.json");
        fs::write(
            &policy,
            include_bytes!("../../../assets/seccomp/default.json"),
        )
        .expect("default policy fixture should be written");
        let trace_path = dir.path().join("missing.jsonl");

        let seccomp = resolve_normal_launch_seccomp_with(
            Some(SeccompMode::Audit(AuditMode::DefaultGap {
                trace_path: trace_path.clone(),
            })),
            || Some(policy.clone()),
        )
        .expect("default gap audit should resolve");

        assert_eq!(
            seccomp,
            SeccompMode::Audit(AuditMode::Gap {
                baseline_policy_path: policy,
                trace_path,
            })
        );
    }

    #[test]
    fn default_gap_audit_fails_closed_without_default_policy() {
        let err = resolve_normal_launch_seccomp_with(
            Some(SeccompMode::Audit(AuditMode::DefaultGap {
                trace_path: PathBuf::from("missing.jsonl"),
            })),
            || None,
        )
        .expect_err("missing default policy should fail closed");

        let message = format!("{err:#}");
        assert!(message.contains("default seccomp gap audit"));
        assert!(message.contains("audit:POLICY_JSON:TRACE_JSONL"));
        assert!(!message.contains("--seccomp=off"));
    }

    #[test]
    fn default_gap_audit_fails_closed_with_invalid_default_policy() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let policy = dir.path().join("invalid.json");
        fs::write(&policy, b"not json").expect("invalid policy fixture should be written");

        let err = resolve_normal_launch_seccomp_with(
            Some(SeccompMode::Audit(AuditMode::DefaultGap {
                trace_path: PathBuf::from("missing.jsonl"),
            })),
            || Some(policy),
        )
        .expect_err("invalid default policy should fail closed");

        let message = format!("{err:#}");
        assert!(message.contains("failed to load default cang seccomp policy"));
        assert!(message.contains("default seccomp gap audit"));
        assert!(message.contains("audit:POLICY_JSON:TRACE_JSONL"));
    }

    #[test]
    fn explicit_audit_modes_bypass_default_policy_lookup() {
        let full = resolve_normal_launch_seccomp_with(
            Some(SeccompMode::Audit(AuditMode::Full {
                trace_path: PathBuf::from("trace.jsonl"),
            })),
            || panic!("full audit must not resolve the packaged default policy"),
        )
        .expect("full audit should resolve");
        assert_eq!(
            full,
            SeccompMode::Audit(AuditMode::Full {
                trace_path: PathBuf::from("trace.jsonl"),
            })
        );

        let gap = resolve_normal_launch_seccomp_with(
            Some(SeccompMode::Audit(AuditMode::Gap {
                baseline_policy_path: PathBuf::from("baseline.json"),
                trace_path: PathBuf::from("missing.jsonl"),
            })),
            || panic!("explicit gap audit must not resolve the packaged default policy"),
        )
        .expect("explicit gap audit should resolve");
        assert_eq!(
            gap,
            SeccompMode::Audit(AuditMode::Gap {
                baseline_policy_path: PathBuf::from("baseline.json"),
                trace_path: PathBuf::from("missing.jsonl"),
            })
        );
    }

    #[test]
    fn explicit_normal_launch_seccomp_off_bypasses_default_policy_lookup() {
        let seccomp = resolve_normal_launch_seccomp_with(Some(SeccompMode::Off), || {
            panic!("explicit seccomp mode should not resolve the packaged default policy")
        })
        .expect("explicit off should resolve");

        assert_eq!(seccomp, SeccompMode::Off);
    }

    #[test]
    fn omitted_normal_launch_seccomp_fails_closed_without_default_policy() {
        let err = resolve_normal_launch_seccomp_with(None, || None)
            .expect_err("missing default policy should fail closed");

        let message = format!("{err:#}");
        assert!(message.contains("default seccomp policy"));
        assert!(message.contains("--seccomp=off"));
    }

    #[test]
    fn plan_prepares_host_dotfile_bind_mounts_without_codex_config() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let workspace = dir.path().join("project");
        let home = dir.path().join("home");
        fs::create_dir_all(&workspace).expect("workspace should exist");

        let plan = LaunchPlan::from_env_values(
            runtime_options(),
            workspace.clone(),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(home.as_path()),
        )
        .expect("plan should build");

        let mount = |target: &str| {
            plan.bind_mounts
                .iter()
                .find(|mount| mount.target == target)
                .expect("mount should exist")
        };
        assert_eq!(plan.bind_mounts.len(), 5);
        assert_eq!(mount("/workspace").source, workspace);
        assert_eq!(mount("/home/dev/.pi").source, home.join(".pi"));
        assert_eq!(
            mount("/home/dev/.zvec-grep").source,
            home.join(".zvec-grep")
        );
        assert_eq!(
            mount("/home/dev/.local/share/cortexkit").source,
            home.join(".local/share/cortexkit")
        );
        assert_eq!(
            mount("/home/dev/.cargo").source,
            plan.state_layout.root_dir().join("cargo")
        );
        assert!(home.join(".pi").is_dir());
        assert!(home.join(".zvec-grep").is_dir());
        assert!(home.join(".local/share/cortexkit").is_dir());
        assert!(!home.join(".config/dirge").exists());
        assert!(!home.join(".local/share/dirge").exists());
        assert!(!home.join(".dirge").exists());
        assert!(plan.state_layout.root_dir().join("cargo").is_dir());
        assert!(!plan.state_layout.root_dir().join("containers").exists());
        assert!(
            !plan
                .bind_mounts
                .iter()
                .any(|mount| mount.target.contains(".config/codex")
                    || mount.source.to_string_lossy().contains(".config/codex"))
        );
    }

    #[test]
    fn plan_requires_home_for_builtin_home_tool_mounts() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let err = LaunchPlan::from_env_values(
            runtime_options(),
            PathBuf::from("/tmp/project"),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            None,
        )
        .expect_err("HOME should be required");

        assert!(format!("{err:#}").contains("HOME is not set"));
    }

    #[test]
    fn debug_compatibility_sets_effective_log_level_in_plan() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let mut options = runtime_options();
        options.debug = true;
        options.log_settings = LogSettings::resolve(None, true, None);

        let plan = LaunchPlan::from_env_values(
            options,
            PathBuf::from("/tmp/project"),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build");

        assert_eq!(plan.log_level, LogLevel::Debug);
        assert!(plan.debug);
    }

    #[test]
    fn pull_latest_uses_canonical_refresh_image_selection() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let mut options = runtime_options();
        options.pull_latest = true;

        let plan = LaunchPlan::from_env_values(
            options,
            PathBuf::from("/tmp/project"),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build");

        assert_eq!(plan.image_selection, ImageSelection::CanonicalWithRefresh);
        assert_eq!(
            plan.image_selection.selected_reference(),
            DEFAULT_FALLBACK_IMAGE
        );
    }

    #[test]
    fn explicit_image_is_preserved_as_image_selection() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let mut options = runtime_options();
        options.image = Some("example/cang:dev".to_owned());

        let plan = LaunchPlan::from_env_values(
            options,
            PathBuf::from("/tmp/project"),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build");

        assert_eq!(
            plan.image_selection,
            ImageSelection::Explicit {
                reference: "example/cang:dev".to_owned()
            }
        );
        assert_eq!(
            plan.image_selection.selected_reference(),
            "example/cang:dev"
        );
    }

    #[test]
    fn config_backend_and_state_location_are_loaded_into_plan() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let config_home = dir.path().join("config");
        let state_home = dir.path().join("ignored-state");
        let home = dir.path().join("home");
        let configured_state_root = dir.path().join("configured-state");
        fs::create_dir_all(config_home.join("cang")).expect("config dir should exist");
        fs::write(
            config_home.join("cang").join("cang.toml"),
            format!(
                "[state]\nlocation = \"{}\"\n\n[task-rootfs]\nbackend = \"fuse-overlay\"\n",
                configured_state_root.display()
            ),
        )
        .expect("config should be written");

        let plan = LaunchPlan::from_env_values(
            runtime_options(),
            PathBuf::from("/tmp/project"),
            Some(&state_home),
            Some(&config_home),
            Some(&home),
        )
        .expect("plan should build");

        assert_eq!(plan.task_rootfs_backend, TaskRootfsBackend::FuseOverlay);
        assert_eq!(
            plan.state_layout.root_dir(),
            configured_state_root.join("cang").join("project")
        );
        assert_eq!(
            plan.config_diagnostics.config_path,
            config_home.join("cang").join("cang.toml")
        );
        assert!(plan.config_diagnostics.config_loaded);
    }

    #[test]
    fn the_guest_root_is_a_block_image_unless_the_launch_opts_out() {
        assert!(
            plan_with(runtime_options()).block_root,
            "a launch that says nothing gets the block root"
        );

        let mut options = runtime_options();
        options.no_block_root = true;
        assert!(!plan_with(options).block_root);

        // The config key spells the same decision for every launch from this
        // config directory, and the flag still wins over it.
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let config_home = dir.path().join("config");
        fs::create_dir_all(config_home.join("cang")).expect("config dir should exist");
        fs::write(
            config_home.join("cang").join("cang.toml"),
            "[root]\nblock = false\n",
        )
        .expect("config should be written");
        let plan = LaunchPlan::from_env_values(
            runtime_options(),
            PathBuf::from("/tmp/project"),
            Some(dir.path().join("state").as_path()),
            Some(config_home.as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build");
        assert!(!plan.block_root, "[root] block = false is the opt-out too");

        let mut options = runtime_options();
        options.no_block_root = true;
        let plan = LaunchPlan::from_env_values(
            options,
            PathBuf::from("/tmp/project"),
            Some(dir.path().join("state").as_path()),
            Some(config_home.as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build");
        assert!(!plan.block_root);
    }

    #[test]
    fn cli_backend_overrides_config_backend() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let config_home = dir.path().join("config");
        fs::create_dir_all(config_home.join("cang")).expect("config dir should exist");
        fs::write(
            config_home.join("cang").join("cang.toml"),
            "[task-rootfs]\nbackend = \"fuse-overlay\"\n",
        )
        .expect("config should be written");
        let mut options = runtime_options();
        options.rootfs_backend = Some(TaskRootfsBackend::BtrfsSnapshot);

        let plan = LaunchPlan::from_env_values(
            options,
            PathBuf::from("/tmp/project"),
            Some(dir.path().join("state").as_path()),
            Some(config_home.as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build");

        assert_eq!(plan.task_rootfs_backend, TaskRootfsBackend::BtrfsSnapshot);
    }

    #[test]
    fn default_raw_disk_container_store_does_not_add_container_bind_mount() {
        let dir = tempfile::tempdir().expect("tempdir should exist");

        let plan = LaunchPlan::from_env_values(
            runtime_options(),
            PathBuf::from("/tmp/project"),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build");

        assert_eq!(plan.container_store_backend, ContainerStoreBackend::RawDisk);
        assert!(
            !plan
                .bind_mounts
                .iter()
                .any(|mount| mount.target == "/home/dev/.local/share/containers")
        );
    }

    #[test]
    fn launch_plan_carries_shell_and_debug_options() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let mut options = runtime_options();
        options.guest_init = Some(Path::new("./cang-guest-init").to_path_buf());
        options.mem_gib = Some(8);
        options.pulse = Some(
            "tcp:[2001:db8::10]:4713"
                .parse()
                .expect("Pulse endpoint should parse"),
        );
        options.guest_command = vec!["bash".to_owned(), "-lc".to_owned(), "echo ok".to_owned()];
        options.debug = true;
        options.log_settings = LogSettings::resolve(None, true, None);
        options.profile = true;
        options.root = true;
        options.daemon = true;
        options.preserve_debug = true;

        let plan = LaunchPlan::from_env_values(
            options,
            PathBuf::from("/tmp/project"),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build");

        assert_eq!(
            plan.guest_init,
            Some(Path::new("./cang-guest-init").to_path_buf())
        );
        assert_eq!(plan.mem_gib, Some(8));
        assert_eq!(plan.network_mode, NetworkMode::Tsi);
        assert_eq!(
            plan.pulse
                .expect("Pulse endpoint should be preserved")
                .direct_env_value()
                .as_deref(),
            Some("tcp:[2001:db8::10]:4713")
        );
        assert_eq!(plan.guest_command, ["bash", "-lc", "echo ok"]);
        assert!(plan.debug);
        assert!(plan.profile);
        assert!(plan.root);
        assert!(plan.daemon);
        assert!(plan.preserve_debug);
    }

    #[test]
    fn launch_plan_carries_passt_network_mode() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let mut options = runtime_options();
        options.network_mode = NetworkMode::Passt;

        let plan = LaunchPlan::from_env_values(
            options,
            PathBuf::from("/tmp/project"),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build");

        assert_eq!(plan.network_mode, NetworkMode::Passt);
    }

    #[test]
    fn launch_plan_carries_publish_specs() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let mut options = runtime_options();
        options.publish = vec!["8080:80".to_owned(), "8443:443".to_owned()];

        let plan = LaunchPlan::from_env_values(
            options,
            PathBuf::from("/tmp/project"),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("plan should build");

        assert_eq!(plan.publish, ["8080:80", "8443:443"]);
    }

    #[test]
    fn launch_plan_appends_user_directory_and_file_volumes() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let workspace = dir.path().join("project");
        let home = dir.path().join("home");
        let source_dir = dir.path().join("host-dir");
        let source_file = workspace.join("host-file");
        fs::create_dir_all(&workspace).expect("workspace should exist");
        fs::create_dir_all(&source_dir).expect("source dir");
        fs::write(&source_file, "data").expect("source file");
        let mut options = runtime_options();
        options.volumes = vec![
            VolumeSpec {
                source: source_dir.clone(),
                target: "/guest/dir".to_owned(),
                read_only: false,
            },
            VolumeSpec {
                source: PathBuf::from("host-file"),
                target: "/guest/file".to_owned(),
                read_only: true,
            },
        ];

        let plan = LaunchPlan::from_env_values(
            options,
            workspace.clone(),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(home.as_path()),
        )
        .expect("plan should build");

        let dir_mount = plan
            .bind_mounts
            .iter()
            .find(|mount| mount.target == "/guest/dir")
            .expect("dir volume mount");
        assert_eq!(dir_mount.source, source_dir);
        assert_eq!(dir_mount.tag, "cang-user-volume-5");
        assert_eq!(dir_mount.source_kind, BindMountSourceKind::Directory);
        assert!(!dir_mount.read_only);

        let file_mount = plan
            .bind_mounts
            .iter()
            .find(|mount| mount.target == "/guest/file")
            .expect("file volume mount");
        assert_eq!(file_mount.source, source_file);
        assert_eq!(file_mount.tag, "cang-user-volume-6");
        assert_eq!(file_mount.source_kind, BindMountSourceKind::File);
        assert!(file_mount.read_only);
    }

    #[test]
    fn launch_plan_rejects_user_volume_reserved_or_duplicate_targets() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let workspace = dir.path().join("project");
        let home = dir.path().join("home");
        let source = dir.path().join("host-dir");
        fs::create_dir_all(&workspace).expect("workspace should exist");
        fs::create_dir_all(&source).expect("source dir");

        for target in [
            "/",
            "/.",
            "/nix",
            "/nix//",
            "/workspace",
            "/workspace/",
            "/workspace/.",
            "/home/dev/.local/share/cortexkit",
            "/home/dev/.local/share/cortexkit/./",
        ] {
            let mut options = runtime_options();
            options.volumes = vec![VolumeSpec {
                source: source.clone(),
                target: target.to_owned(),
                read_only: false,
            }];
            let err = LaunchPlan::from_env_values(
                options,
                workspace.clone(),
                Some(dir.path().join("state").as_path()),
                Some(dir.path().join("config").as_path()),
                Some(home.as_path()),
            )
            .expect_err("reserved or duplicate target should fail");

            let error = format!("{err:#}");
            assert!(
                error.contains("reserved")
                    || error.contains("duplicated")
                    || error.contains("must not be /"),
                "unexpected error for {target}: {error}"
            );
        }
    }

    #[test]
    fn launch_plan_rejects_user_volume_targets_the_workspace_disk_would_cover() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let workspace = dir.path().join("project");
        let home = dir.path().join("home");
        let source = dir.path().join("host-dir");
        let disk = dir.path().join("work");
        fs::create_dir_all(&workspace).expect("workspace should exist");
        fs::create_dir_all(&source).expect("source dir");

        for target in ["/workspace", "/workspace/config.json"] {
            let mut options = runtime_options();
            options.workspace_disk = Some(disk.clone());
            options.volumes = vec![VolumeSpec {
                source: source.clone(),
                target: target.to_owned(),
                read_only: false,
            }];
            let err = LaunchPlan::from_env_values(
                options,
                workspace.clone(),
                Some(dir.path().join("state").as_path()),
                Some(dir.path().join("config").as_path()),
                Some(home.as_path()),
            )
            .expect_err("a target the workspace disk covers should fail");

            let error = format!("{err:#}");
            assert!(
                error.contains("this launch mounts from its workspace disk"),
                "unexpected error for {target}: {error}"
            );
        }

        // The same target is a plain graft on a launch whose `/workspace` is the
        // host directory, so it must still be accepted there.
        let mut options = runtime_options();
        options.volumes = vec![VolumeSpec {
            source,
            target: "/workspace/config.json".to_owned(),
            read_only: false,
        }];
        let plan = LaunchPlan::from_env_values(
            options,
            workspace,
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(home.as_path()),
        )
        .expect("host-directory launch should accept the target");
        assert!(
            plan.bind_mounts
                .iter()
                .any(|mount| mount.target == "/workspace/config.json")
        );
    }

    #[test]
    fn launch_plan_rejects_missing_user_volume_source() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let workspace = dir.path().join("project");
        fs::create_dir_all(&workspace).expect("workspace should exist");
        let mut options = runtime_options();
        options.volumes = vec![VolumeSpec {
            source: PathBuf::from("missing"),
            target: "/guest/missing".to_owned(),
            read_only: false,
        }];

        let err = LaunchPlan::from_env_values(
            options,
            workspace,
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect_err("missing source should fail");

        assert!(format!("{err:#}").contains("failed to inspect volume source"));
    }

    #[test]
    fn waypipe_plan_uses_selected_workspace_and_socket() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let workspace = dir.path().join("workspace");
        let socket = dir.path().join("waypipe.sock");
        fs::create_dir_all(&workspace).expect("workspace should exist");
        let _listener = UnixListener::bind(&socket).expect("waypipe socket should exist");
        let mut options = runtime_options();
        options.workspace = Some(workspace.clone());
        options.waypipe = Some(Some(socket.clone()));
        options.guest_command = vec!["gui-application".to_owned()];

        let plan = LaunchPlan::from_env_values(
            options,
            workspace.clone(),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("waypipe plan should build");

        assert_eq!(plan.workspace_dir, workspace);
        assert!(plan.waypipe);
        assert_eq!(plan.waypipe_socket, Some(socket));
    }

    #[test]
    fn waypipe_plan_supports_capability_without_initial_target() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).expect("workspace should exist");
        let mut options = runtime_options();
        options.waypipe = Some(None);

        let plan = LaunchPlan::from_env_values(
            options,
            workspace,
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("Waypipe capability plan should build without a target");

        assert!(plan.waypipe);
        assert_eq!(plan.waypipe_socket, None);
    }
    #[test]
    fn ordinary_plan_uses_selected_workspace_without_waypipe() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).expect("workspace should exist");
        let mut options = runtime_options();
        options.workspace = Some(workspace.clone());

        let plan = LaunchPlan::from_env_values(
            options,
            workspace.clone(),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("ordinary plan should build");

        assert_eq!(plan.workspace_dir, workspace);
        assert_eq!(plan.waypipe_socket, None);
    }

    #[test]
    fn waypipe_plan_rejects_relative_socket() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let mut options = runtime_options();
        options.waypipe = Some(Some(PathBuf::from("relative.sock")));
        options.guest_command = vec!["gui-application".to_owned()];

        let err = LaunchPlan::from_env_values(
            options,
            dir.path().to_path_buf(),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect_err("relative waypipe socket should fail");

        assert!(format!("{err:#}").contains("waypipe socket must be an absolute path"));
    }

    #[test]
    fn commandless_waypipe_plan_is_accepted() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let socket = dir.path().join("waypipe.sock");
        let _listener = UnixListener::bind(&socket).expect("waypipe socket should exist");
        let mut options = runtime_options();
        options.waypipe = Some(Some(socket.clone()));

        let plan = LaunchPlan::from_env_values(
            options,
            dir.path().to_path_buf(),
            Some(dir.path().join("state").as_path()),
            Some(dir.path().join("config").as_path()),
            Some(dir.path().join("home").as_path()),
        )
        .expect("commandless waypipe plan should build");

        assert!(plan.guest_command.is_empty());
        assert_eq!(plan.waypipe_socket, Some(socket));
    }
    #[test]
    fn balloon_mode_reaches_the_launch_plan() {
        let mut options = runtime_options();
        options.balloon = BalloonMode::Auto;
        let plan = plan_with(options);
        assert_eq!(plan.balloon, BalloonMode::Auto);
        let default_plan = plan_with(runtime_options());
        assert_eq!(default_plan.balloon, BalloonMode::Off);
    }
}
