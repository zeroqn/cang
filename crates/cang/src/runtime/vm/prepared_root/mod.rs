use anyhow::{Context, Result, bail};
use std::ffi::CString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::runtime::launch::config::{
    BindMountSourceKind, LaunchConfig, canonical_mount_target, share_relative_target,
};
pub(crate) mod etc;

use etc::RuntimeEtcFiles;

const PREPARED_ROOT_DIR: &str = "prepared-root";

#[derive(Debug)]
pub(crate) struct PreparedRoot {
    root: PathBuf,
    plan: PreparedRootPlan,
    mounted: bool,
}

impl PreparedRoot {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn unmount(mut self) -> Result<()> {
        if !self.mounted {
            return Ok(());
        }
        self.mounted = false;
        HostPreparedRootCommands.cleanup(&self.plan)
    }
}

impl Drop for PreparedRoot {
    fn drop(&mut self) {
        if !self.mounted {
            return;
        }
        if let Err(err) = HostPreparedRootCommands.cleanup(&self.plan) {
            eprintln!(
                "cang: best-effort prepared-root cleanup failed for '{}': {err:#}",
                self.root.display()
            );
        }
    }
}

pub(crate) fn prepare(config: &LaunchConfig, task_state_dir: &Path) -> Result<PreparedRoot> {
    let plan = PreparedRootPlan::new(config, task_state_dir)?;
    HostPreparedRootCommands.apply(&plan)?;
    Ok(PreparedRoot {
        root: plan.root_export.clone(),
        plan,
        mounted: true,
    })
}

pub(crate) fn cleanup_existing(config: &LaunchConfig, task_state_dir: &Path) -> Result<()> {
    let plan = PreparedRootPlan::new_for_cleanup(config, task_state_dir)?;
    HostPreparedRootCommands.cleanup(&plan)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreparedRootPlan {
    root_export: PathBuf,
    bind_grafts: Vec<PreparedRootBind>,
    runtime_etc: RuntimeEtcFiles,
}

impl PreparedRootPlan {
    fn new(config: &LaunchConfig, task_state_dir: &Path) -> Result<Self> {
        Self::new_with_runtime_etc(config, task_state_dir, etc::build(&config.hostname)?)
    }

    fn new_for_cleanup(config: &LaunchConfig, task_state_dir: &Path) -> Result<Self> {
        Self::new_with_runtime_etc(
            config,
            task_state_dir,
            RuntimeEtcFiles {
                hostname: String::new(),
                hosts: String::new(),
                resolv_conf: String::new(),
            },
        )
    }

    fn unmount_targets(&self) -> Vec<PathBuf> {
        let mut targets = self
            .bind_grafts
            .iter()
            .map(|bind| bind.target.clone())
            .collect::<Vec<_>>();
        targets.sort_by(|left, right| {
            path_depth(right)
                .cmp(&path_depth(left))
                .then_with(|| right.cmp(left))
        });
        targets.dedup();
        targets
    }

    fn new_with_runtime_etc(
        config: &LaunchConfig,
        task_state_dir: &Path,
        runtime_etc: RuntimeEtcFiles,
    ) -> Result<Self> {
        let root_export = task_state_dir.join(PREPARED_ROOT_DIR);
        let mut bind_grafts = Vec::with_capacity(
            config.mounts.len() + 1 + usize::from(config.guest_init_override.is_some()),
        );
        bind_grafts.push(PreparedRootBind {
            source: config.task_rootfs.clone(),
            target: root_export.clone(),
            source_kind: BindMountSourceKind::Directory,
            read_only: false,
        });
        for mount in &config.mounts {
            bind_grafts.push(PreparedRootBind {
                source: mount.source.clone(),
                target: prepared_target(&root_export, &mount.target)?,
                source_kind: mount.source_kind,
                read_only: mount.read_only,
            });
        }
        if let Some(mount) = &config.guest_init_override {
            bind_grafts.push(PreparedRootBind {
                source: mount.source.clone(),
                target: prepared_target(&root_export, &mount.target)?,
                source_kind: BindMountSourceKind::File,
                read_only: true,
            });
        }
        Ok(Self {
            root_export,
            bind_grafts,
            runtime_etc,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreparedRootBind {
    source: PathBuf,
    target: PathBuf,
    source_kind: BindMountSourceKind,
    read_only: bool,
}

trait PreparedRootCommands {
    fn create_dir_all(&self, path: &Path) -> Result<()>;
    fn create_file_target(&self, path: &Path) -> Result<()>;
    fn bind_mount(&self, source: &Path, target: &Path) -> Result<()>;
    fn remount_read_only(&self, target: &Path) -> Result<()>;
    fn unmount(&self, target: &Path) -> Result<()>;
    fn materialize_runtime_etc(&self, root_export: &Path, files: &RuntimeEtcFiles) -> Result<()>;

    fn apply(&self, plan: &PreparedRootPlan) -> Result<()> {
        for bind in &plan.bind_grafts {
            match bind.source_kind {
                BindMountSourceKind::Directory => {
                    validate_source_dir(&bind.source)?;
                    self.create_dir_all(&bind.target)?;
                }
                BindMountSourceKind::File => {
                    validate_source_file(&bind.source)?;
                    self.create_file_target(&bind.target)?;
                }
            }
            self.bind_mount(&bind.source, &bind.target)?;
            if bind.read_only {
                self.remount_read_only(&bind.target)?;
            }
        }
        self.materialize_runtime_etc(&plan.root_export, &plan.runtime_etc)?;
        Ok(())
    }

    fn cleanup(&self, plan: &PreparedRootPlan) -> Result<()> {
        for target in plan.unmount_targets() {
            self.unmount(&target).with_context(|| {
                format!(
                    "failed to unmount cang prepared-root bind target '{}'",
                    target.display()
                )
            })?;
        }
        Ok(())
    }
}

struct HostPreparedRootCommands;

impl PreparedRootCommands for HostPreparedRootCommands {
    fn create_dir_all(&self, path: &Path) -> Result<()> {
        fs::create_dir_all(path)
            .with_context(|| format!("failed to create prepared root path '{}'", path.display()))
    }

    fn create_file_target(&self, path: &Path) -> Result<()> {
        // A graft target that already exists is a valid mount point as it
        // stands, and it is the normal case for `--guest-init`: the override is
        // grafted at the store path the image itself ships, which is present
        // inside the prepared root and read-only (0555).
        //
        // It must not be opened for writing when it already exists. In a
        // host-overlay launch the prepared root's `/nix` is a bind of the host
        // overlay, so `O_CREAT|O_WRONLY` on a file in the overlay's lower layer
        // asks overlayfs to copy it up into an upper on another filesystem, which
        // fails with `EXDEV`; in a both-block launch the same file belongs to the
        // image store the guest is about to cover with its own overlay, so a
        // rewrite there would never be the override that runs.
        if path.is_file() {
            return Ok(());
        }
        if path.symlink_metadata().is_ok() {
            bail!(
                "prepared-root bind target '{}' exists and is not a regular file",
                path.display()
            );
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create prepared root file parent '{}'",
                    parent.display()
                )
            })?;
        }
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("failed to create prepared root file '{}'", path.display()))?;
        Ok(())
    }

    fn bind_mount(&self, source: &Path, target: &Path) -> Result<()> {
        let status = Command::new("mount")
            .args(["--bind"])
            .arg(source)
            .arg(target)
            .status()
            .with_context(|| {
                format!(
                    "failed to run rootless prepared-root bind mount '{}'=>'{}'",
                    source.display(),
                    target.display()
                )
            })?;
        if !status.success() {
            bail!(
                "rootless prepared-root bind mount '{}'=>'{}' failed with {status}",
                source.display(),
                target.display()
            );
        }
        Ok(())
    }

    fn remount_read_only(&self, target: &Path) -> Result<()> {
        let status = Command::new("mount")
            .args(["-o", "remount,bind,ro"])
            .arg(target)
            .status()
            .with_context(|| {
                format!(
                    "failed to run rootless prepared-root read-only remount '{}'",
                    target.display()
                )
            })?;
        if !status.success() {
            bail!(
                "rootless prepared-root read-only remount '{}' failed with {status}",
                target.display()
            );
        }
        Ok(())
    }

    fn unmount(&self, target: &Path) -> Result<()> {
        umount_path(target).with_context(|| {
            format!(
                "failed to unmount cang prepared-root bind target '{}'",
                target.display()
            )
        })
    }

    fn materialize_runtime_etc(&self, root_export: &Path, files: &RuntimeEtcFiles) -> Result<()> {
        etc::materialize(root_export, files)
    }
}

fn path_depth(path: &Path) -> usize {
    path.components().count()
}

fn validate_source_file(source: &Path) -> Result<()> {
    if !source.is_absolute() {
        bail!(
            "cang prepared-root bind source '{}' must be absolute",
            source.display()
        );
    }
    let metadata = fs::metadata(source).with_context(|| {
        format!(
            "failed to inspect prepared-root source '{}'",
            source.display()
        )
    })?;
    if !metadata.is_file() {
        bail!(
            "cang prepared-root bind source '{}' must be a file",
            source.display()
        );
    }
    Ok(())
}

fn validate_source_dir(source: &Path) -> Result<()> {
    if !source.is_absolute() {
        bail!(
            "cang prepared-root bind source '{}' must be absolute",
            source.display()
        );
    }
    let metadata = fs::metadata(source).with_context(|| {
        format!(
            "failed to inspect prepared-root source '{}'",
            source.display()
        )
    })?;
    if !metadata.is_dir() {
        bail!(
            "cang prepared-root bind source '{}' must be a directory",
            source.display()
        );
    }
    Ok(())
}

/// Where a mount target's graft lives, under the root export.
///
/// Normally that is the target itself, relative to the export. A target inside the
/// rendezvous share is grafted at the share's own root instead: the guest mounts the
/// export at the share path, so `<share>/nix-upper` has to be `<export>/nix-upper`
/// for the guest to read it at `/cang-share/nix-upper`. Nothing is grafted at that
/// path in the composed root, and the guest's init binds nothing for it
/// (`crate::runtime::vm::libkrun::launcher::root_bind_targets`).
fn prepared_target(root_export: &Path, mount_target: &str) -> Result<PathBuf> {
    let canonical = canonical_mount_target(mount_target)?;
    if canonical != mount_target {
        bail!(
            "cang prepared-root bind target '{}' must be canonical absolute path '{}'",
            mount_target,
            canonical
        );
    }
    let Some(share_relative) = share_relative_target(&canonical) else {
        return relative_under(root_export, &canonical);
    };
    if share_relative.is_empty() {
        bail!(
            "cang prepared-root bind target '{}' is the rendezvous share's own root, which is where the launch's root export already is",
            mount_target
        );
    }
    relative_under(root_export, &format!("/{share_relative}"))
}

fn relative_under(root_export: &Path, path: &str) -> Result<PathBuf> {
    let mut relative = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            Component::RootDir => {}
            Component::Normal(value) => relative.push(value),
            Component::CurDir => {}
            Component::ParentDir => unreachable!("canonical target rejects parent dirs"),
            Component::Prefix(_) => unreachable!("canonical target rejects prefixes"),
        }
    }
    Ok(root_export.join(relative))
}

fn umount_path(target: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let raw = CString::new(target.as_os_str().as_bytes()).with_context(|| {
        format!(
            "prepared-root unmount target '{}' contains an interior NUL byte",
            target.display()
        )
    })?;
    // SAFETY: `raw` is a NUL-terminated copy of the target path and remains
    // valid for the duration of the syscall.
    let rc = unsafe { libc::umount(raw.as_ptr()) };
    if rc == 0 {
        Ok(())
    } else {
        let err = std::io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(code) if code == libc::EINVAL || code == libc::ENOENT
        ) {
            return Ok(());
        }
        Err(err).with_context(|| {
            format!(
                "rootless prepared-root unmount '{}' failed",
                target.display()
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::LogLevel;
    use crate::runtime::launch::config::{
        BindMount, CARGO_TAG, CARGO_TARGET, CORTEXKIT_TAG, CORTEXKIT_TARGET, DIRGE_CONFIG_TAG,
        DIRGE_CONFIG_TARGET, DIRGE_DATA_TAG, DIRGE_DATA_TARGET, DIRGE_HOME_TAG, DIRGE_HOME_TARGET,
        GuestInitOverrideMount, LaunchSpec, NetworkMode, PI_TAG, PI_TARGET, WORKSPACE_TAG,
        WORKSPACE_TARGET,
    };
    use std::cell::RefCell;
    use std::path::Path;

    #[derive(Default)]
    struct RecordingCommands {
        calls: RefCell<Vec<Call>>,
        fail_unmount: RefCell<Option<String>>,
    }

    impl RecordingCommands {
        fn fail_unmount(&self, path: &Path) {
            *self.fail_unmount.borrow_mut() = Some(path.display().to_string());
        }

        fn unmount_calls(&self) -> Vec<String> {
            self.calls
                .borrow()
                .iter()
                .filter_map(|call| match call {
                    Call::Unmount(target) => Some(target.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        CreateDir(String),
        CreateFile(String),
        Bind(String, String),
        RuntimeEtc(String),
        ReadOnly(String),
        Unmount(String),
    }

    impl PreparedRootCommands for RecordingCommands {
        fn create_dir_all(&self, path: &Path) -> Result<()> {
            self.calls
                .borrow_mut()
                .push(Call::CreateDir(path.display().to_string()));
            Ok(())
        }

        fn create_file_target(&self, path: &Path) -> Result<()> {
            self.calls
                .borrow_mut()
                .push(Call::CreateFile(path.display().to_string()));
            Ok(())
        }

        fn bind_mount(&self, source: &Path, target: &Path) -> Result<()> {
            self.calls.borrow_mut().push(Call::Bind(
                source.display().to_string(),
                target.display().to_string(),
            ));
            Ok(())
        }

        fn remount_read_only(&self, target: &Path) -> Result<()> {
            self.calls
                .borrow_mut()
                .push(Call::ReadOnly(target.display().to_string()));
            Ok(())
        }

        fn unmount(&self, target: &Path) -> Result<()> {
            let target = target.display().to_string();
            self.calls.borrow_mut().push(Call::Unmount(target.clone()));
            if self.fail_unmount.borrow().as_deref() == Some(target.as_str()) {
                bail!("synthetic unmount failure for {target}");
            }
            Ok(())
        }

        fn materialize_runtime_etc(
            &self,
            root_export: &Path,
            _files: &RuntimeEtcFiles,
        ) -> Result<()> {
            self.calls
                .borrow_mut()
                .push(Call::RuntimeEtc(root_export.display().to_string()));
            Ok(())
        }
    }

    fn test_mounts(root: &Path) -> Vec<BindMount> {
        vec![
            BindMount::directory(root.join("workspace-src"), WORKSPACE_TAG, WORKSPACE_TARGET),
            BindMount::directory(root.join("home/.pi"), PI_TAG, PI_TARGET),
            BindMount::directory(
                root.join("home/.local/share/cortexkit"),
                CORTEXKIT_TAG,
                CORTEXKIT_TARGET,
            ),
            BindMount::directory(
                root.join("home/.config/dirge"),
                DIRGE_CONFIG_TAG,
                DIRGE_CONFIG_TARGET,
            ),
            BindMount::directory(
                root.join("home/.local/share/dirge"),
                DIRGE_DATA_TAG,
                DIRGE_DATA_TARGET,
            ),
            BindMount::directory(root.join("home/.dirge"), DIRGE_HOME_TAG, DIRGE_HOME_TARGET),
            BindMount::directory(root.join("state/cargo"), CARGO_TAG, CARGO_TARGET),
        ]
    }

    fn config(root: &Path) -> LaunchConfig {
        LaunchConfig::build_for_task(LaunchSpec {
            task_rootfs: &root.join("task/rootfs"),
            hostname: "cang-workspace",
            mounts: &test_mounts(root),
            guest_init_override: None,
            guest_init_exec: "/nix/store/hash-cang/bin/cang-guest-init",
            guest_command: &[],
            image_process_config:
                &crate::runtime::session::rootfs::image_source::OciProcessConfig::default(),
            mem_gib: Some(4),
            log_level: LogLevel::Off,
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
            new_perms: crate::runtime::launch::config::GuestPermissions::default(),
            publish: &[],
            profile: false,
            root: false,
            allocator: crate::runtime::launch::config::AllocatorMode::Mimalloc,
            host_uid: 1000,
            host_gid: 1001,
            vcpus: 2,
            disks: Vec::new(),
            extra_env: Vec::new(),
            host_nix_overlay: None,
            pulse_bridge: None,
            waypipe: None,
            exec: None,
            managed_session: None,
            workspace_relay: None,
        })
        .expect("config should build")
    }

    fn runtime_etc() -> RuntimeEtcFiles {
        RuntimeEtcFiles {
            hostname: "cang-workspace\n".to_owned(),
            hosts:
                "127.0.0.1\tlocalhost cang-workspace\n::1\tlocalhost ip6-localhost ip6-loopback\n"
                    .to_owned(),
            resolv_conf: "nameserver 192.0.2.53\n".to_owned(),
        }
    }

    #[test]
    fn prepared_root_plan_binds_task_root_before_developer_grafts() {
        let dir = tempfile::tempdir().expect("tempdir");
        for path in [
            "task/rootfs",
            "workspace-src",
            "home/.pi",
            "home/.local/share/cortexkit",
            "home/.config/dirge",
            "home/.local/share/dirge",
            "home/.dirge",
            "state/cargo",
        ] {
            fs::create_dir_all(dir.path().join(path)).expect("source dir");
        }
        let state = dir.path().join("task");
        let config = config(dir.path());
        let plan =
            PreparedRootPlan::new_with_runtime_etc(&config, &state, runtime_etc()).expect("plan");
        let commands = RecordingCommands::default();

        commands.apply(&plan).expect("apply should plan commands");

        let root = state.join(PREPARED_ROOT_DIR);
        let calls = commands.calls.borrow();
        assert_eq!(calls[0], Call::CreateDir(root.display().to_string()));
        assert_eq!(
            calls[1],
            Call::Bind(
                dir.path().join("task/rootfs").display().to_string(),
                root.display().to_string()
            )
        );
        assert_eq!(
            calls[3],
            Call::Bind(
                dir.path().join("workspace-src").display().to_string(),
                root.join("workspace").display().to_string()
            )
        );
        assert_eq!(
            calls[5],
            Call::Bind(
                dir.path().join("home/.pi").display().to_string(),
                root.join("home/dev/.pi").display().to_string()
            )
        );
        assert_eq!(calls[16], Call::RuntimeEtc(root.display().to_string()));
    }

    #[test]
    fn prepared_root_plan_applies_guest_init_override_as_read_only_file_bind() {
        let dir = tempfile::tempdir().expect("tempdir");
        for path in [
            "task/rootfs/nix/store/hash-cang/bin",
            "workspace-src",
            "home/.pi",
            "home/.local/share/cortexkit",
            "home/.config/dirge",
            "home/.local/share/dirge",
            "home/.dirge",
            "state/cargo",
        ] {
            fs::create_dir_all(dir.path().join(path)).expect("source dir");
        }
        let image_target = dir
            .path()
            .join("task/rootfs/nix/store/hash-cang/bin/cang-guest-init");
        fs::write(&image_target, "#!/bin/sh\n").expect("image guest init");
        let override_path = dir.path().join("override-cang-guest-init");
        fs::write(&override_path, "#!/bin/sh\necho override\n").expect("override guest init");

        let state = dir.path().join("task");
        let mut config = config(dir.path());
        config.guest_init_override = Some(GuestInitOverrideMount {
            source: override_path.clone(),
            target: "/nix/store/hash-cang/bin/cang-guest-init".to_owned(),
            read_only: true,
        });
        let plan =
            PreparedRootPlan::new_with_runtime_etc(&config, &state, runtime_etc()).expect("plan");
        let commands = RecordingCommands::default();

        commands.apply(&plan).expect("apply should plan commands");

        let calls = commands.calls.borrow();
        let root = state.join(PREPARED_ROOT_DIR);
        assert_eq!(
            calls[16],
            Call::CreateFile(
                root.join("nix/store/hash-cang/bin/cang-guest-init")
                    .display()
                    .to_string()
            )
        );
        assert_eq!(
            calls[17],
            Call::Bind(
                override_path.display().to_string(),
                root.join("nix/store/hash-cang/bin/cang-guest-init")
                    .display()
                    .to_string()
            )
        );
        assert_eq!(
            calls[18],
            Call::ReadOnly(
                root.join("nix/store/hash-cang/bin/cang-guest-init")
                    .display()
                    .to_string()
            )
        );
        assert_eq!(calls[19], Call::RuntimeEtc(root.display().to_string()));
    }

    /// A mount whose target is inside the rendezvous share is grafted at the share's
    /// own root: the guest mounts the export at `/cang-share`, so the directory has
    /// to be `<export>/nix-upper` for the guest to read it at `/cang-share/nix-upper`.
    /// Grafting it at `<export>/cang-share/nix-upper` would put it at
    /// `/cang-share/cang-share/nix-upper` instead.
    #[test]
    fn prepared_root_plan_grafts_a_share_rooted_target_inside_the_share() {
        let dir = tempfile::tempdir().expect("tempdir");
        for path in [
            "task/rootfs",
            "workspace-src",
            "home/.pi",
            "home/.local/share/cortexkit",
            "home/.config/dirge",
            "home/.local/share/dirge",
            "home/.dirge",
            "state/cargo",
            "state/nix-overlay",
        ] {
            fs::create_dir_all(dir.path().join(path)).expect("source dir");
        }
        let state = dir.path().join("task");
        let mut config = config(dir.path());
        let share_upper_tag = format!("cang-user-volume-{}", config.mounts.len());
        config.mounts.push(BindMount::directory(
            dir.path().join("state/nix-overlay"),
            share_upper_tag,
            crate::runtime::launch::components::persistent_disks::nix_lower::SHARE_UPPER_TARGET,
        ));
        let plan =
            PreparedRootPlan::new_with_runtime_etc(&config, &state, runtime_etc()).expect("plan");
        let commands = RecordingCommands::default();

        commands.apply(&plan).expect("apply should plan commands");

        let root = state.join(PREPARED_ROOT_DIR);
        let calls = commands.calls.borrow();
        assert!(
            calls.contains(&Call::Bind(
                dir.path().join("state/nix-overlay").display().to_string(),
                root.join("nix-upper").display().to_string()
            )),
            "the share upper is grafted at the share's root, not one level down"
        );
        assert!(
            !calls.iter().any(|call| matches!(
                call,
                Call::Bind(_, target) if target.contains("cang-share")
            )),
            "no graft repeats the share's own path: {calls:?}"
        );
        // The cleanup unmounts exactly what it grafted.
        assert!(plan.unmount_targets().contains(&root.join("nix-upper")));
    }

    /// The share's own root cannot be a graft target: it is where the launch's root
    /// export already is.
    #[test]
    fn prepared_root_rejects_the_share_root_as_a_bind_target() {
        let root = PathBuf::from("/state/task/prepared-root");
        let err = prepared_target(&root, cang_rootfs::guest::SHARE_PATH)
            .expect_err("the share root is not a graft target");
        assert!(
            format!("{err:#}").contains("rendezvous share's own root"),
            "{err:#}"
        );
        assert_eq!(
            prepared_target(&root, "/cang-share/nix-upper").expect("share path"),
            root.join("nix-upper")
        );
        assert_eq!(
            prepared_target(&root, "/workspace").expect("ordinary path"),
            root.join("workspace")
        );
    }

    #[test]
    fn prepared_root_plan_applies_user_file_and_read_only_directory_binds() {
        let dir = tempfile::tempdir().expect("tempdir");
        for path in [
            "task/rootfs",
            "workspace-src",
            "home/.pi",
            "home/.local/share/cortexkit",
            "home/.config/dirge",
            "home/.local/share/dirge",
            "home/.dirge",
            "state/cargo",
            "host-read-only-dir",
        ] {
            fs::create_dir_all(dir.path().join(path)).expect("source dir");
        }
        let host_file = dir.path().join("host-config.json");
        fs::write(&host_file, "{}").expect("host file");

        let state = dir.path().join("task");
        let mut config = config(dir.path());
        let file_volume_tag = format!("cang-user-volume-{}", config.mounts.len());
        config.mounts.push(BindMount::file(
            host_file.clone(),
            file_volume_tag,
            "/workspace/config.json",
            true,
        ));
        let dir_volume_tag = format!("cang-user-volume-{}", config.mounts.len());
        config.mounts.push(BindMount {
            source: dir.path().join("host-read-only-dir"),
            tag: dir_volume_tag,
            target: "/workspace/readonly".to_owned(),
            source_kind: BindMountSourceKind::Directory,
            read_only: true,
        });
        let plan =
            PreparedRootPlan::new_with_runtime_etc(&config, &state, runtime_etc()).expect("plan");
        let commands = RecordingCommands::default();

        commands.apply(&plan).expect("apply should plan commands");

        let root = state.join(PREPARED_ROOT_DIR);
        let calls = commands.calls.borrow();
        assert!(calls.contains(&Call::CreateFile(
            root.join("workspace/config.json").display().to_string()
        )));
        assert!(calls.contains(&Call::Bind(
            host_file.display().to_string(),
            root.join("workspace/config.json").display().to_string()
        )));
        assert!(calls.contains(&Call::ReadOnly(
            root.join("workspace/config.json").display().to_string()
        )));
        assert!(calls.contains(&Call::CreateDir(
            root.join("workspace/readonly").display().to_string()
        )));
        assert!(calls.contains(&Call::ReadOnly(
            root.join("workspace/readonly").display().to_string()
        )));
    }

    #[test]
    fn prepared_root_cleanup_unmounts_deepest_grafts_before_root_export() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("task");
        let root = state.join(PREPARED_ROOT_DIR);
        let mut config = config(dir.path());
        let host_file = dir.path().join("host-config.json");
        let file_volume_tag = format!("cang-user-volume-{}", config.mounts.len());
        config.mounts.push(BindMount::file(
            host_file,
            file_volume_tag,
            "/workspace/config.json",
            true,
        ));
        config.guest_init_override = Some(GuestInitOverrideMount {
            source: dir.path().join("override-cang-guest-init"),
            target: "/nix/store/hash-cang/bin/cang-guest-init".to_owned(),
            read_only: true,
        });
        let plan =
            PreparedRootPlan::new_with_runtime_etc(&config, &state, runtime_etc()).expect("plan");
        let commands = RecordingCommands::default();

        commands.cleanup(&plan).expect("cleanup should unmount");

        let unmounts = commands.unmount_calls();
        assert_eq!(unmounts.last(), Some(&root.display().to_string()));
        let root_position = unmounts
            .iter()
            .position(|target| target == &root.display().to_string())
            .expect("root export unmounted");
        for target in [
            root.join("workspace/config.json"),
            root.join("nix/store/hash-cang/bin/cang-guest-init"),
        ] {
            let position = unmounts
                .iter()
                .position(|actual| actual == &target.display().to_string())
                .unwrap_or_else(|| panic!("missing unmount for {}", target.display()));
            assert!(
                position < root_position,
                "{} should unmount before root export",
                target.display()
            );
        }
    }

    #[test]
    fn prepared_root_cleanup_attempts_known_targets_without_mountinfo_probe() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("task");
        let config = config(dir.path());
        let plan =
            PreparedRootPlan::new_with_runtime_etc(&config, &state, runtime_etc()).expect("plan");
        let expected = plan
            .unmount_targets()
            .into_iter()
            .map(|target| target.display().to_string())
            .collect::<Vec<_>>();
        let commands = RecordingCommands::default();

        commands
            .cleanup(&plan)
            .expect("cleanup should be idempotent");

        assert_eq!(commands.unmount_calls(), expected);
    }

    #[test]
    fn prepared_root_cleanup_reports_unmount_failures() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("task");
        let config = config(dir.path());
        let plan =
            PreparedRootPlan::new_with_runtime_etc(&config, &state, runtime_etc()).expect("plan");
        let root = state.join(PREPARED_ROOT_DIR);
        let commands = RecordingCommands::default();
        commands.fail_unmount(&root);

        let err = commands
            .cleanup(&plan)
            .expect_err("unmount failure should surface");

        assert!(format!("{err:#}").contains("failed to unmount cang prepared-root bind target"));
    }

    #[test]
    fn prepared_root_rejects_relative_or_root_targets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("prepared-root");
        let mut mount = BindMount::directory(dir.path().join("src"), "bad", "workspace");
        assert!(prepared_target(&root, &mount.target).is_err());

        mount.target = "/".to_owned();
        assert!(prepared_target(&root, &mount.target).is_err());

        mount.target = "/workspace/../escape".to_owned();
        assert!(prepared_target(&root, &mount.target).is_err());

        mount.target = "/workspace/.".to_owned();
        assert!(prepared_target(&root, &mount.target).is_err());

        mount.target = "/workspace/".to_owned();
        assert!(prepared_target(&root, &mount.target).is_err());
    }
    /// The override is grafted at a store path the image already carries, so the
    /// mount point exists and is read-only. Creating it must not open it for
    /// writing: through the prepared root's overlay that asks for a copy-up and
    /// fails with `EXDEV`, which used to make every `--guest-init` launch fail.
    #[test]
    fn existing_file_target_is_left_untouched() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("nix/store/abc-cang/bin/cang-guest-init");
        fs::create_dir_all(target.parent().expect("parent")).expect("parent dir");
        fs::write(&target, "image guest-init").expect("existing target");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o555)).expect("read-only target");

        HostPreparedRootCommands
            .create_file_target(&target)
            .expect("an existing file target is a valid mount point");

        assert_eq!(
            fs::read_to_string(&target).expect("content"),
            "image guest-init",
            "the existing mount point must not be rewritten"
        );
        assert_eq!(
            fs::metadata(&target).expect("mode").permissions().mode() & 0o777,
            0o555
        );
    }

    #[test]
    fn missing_file_target_is_created_and_a_directory_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("nix/store/abc-cang/bin/cang-guest-init");
        HostPreparedRootCommands
            .create_file_target(&target)
            .expect("create");
        assert!(target.is_file());

        let directory = temp.path().join("nix/store/abc-cang/lib/not-a-file");
        fs::create_dir_all(&directory).expect("dir");
        let err = HostPreparedRootCommands
            .create_file_target(&directory)
            .expect_err("a directory cannot be a file mount point");
        assert!(
            format!("{err:#}").contains("is not a regular file"),
            "unexpected error: {err:#}"
        );
    }
}
