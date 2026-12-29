use anyhow::Result;
use std::path::PathBuf;

mod codec;
mod components;
mod guest_env;
mod model;

pub(crate) use components::mounts::validate_mounts;
pub(crate) use components::resources::resolve_cpu_count;
#[cfg(test)]
pub(crate) use model::WORKSPACE_DISK_ID;
pub(crate) use model::{
    AllocatorMode, BalloonMode, BindMount, BindMountSourceKind, CANG_KRUN_CONFIG_PATH, CARGO_TAG,
    CARGO_TARGET, CORTEXKIT_TAG, CORTEXKIT_TARGET, DEFAULT_PULSE_BRIDGE_PORT, DEFAULT_WAYPIPE_PORT,
    DiskAttachment, ExecConfig, GUEST_REGISTRY_ADDR_ENV, GUEST_REGISTRY_TOKEN_ENV,
    GuestInitOverrideMount, GuestPermissions, HostNixOverlay, LaunchConfig, LaunchSpec,
    MANAGED_GUEST_KERNEL_CONSOLE_LOG, ManagedSessionConfig, NIX_TARGET, NetworkMode, PI_TAG,
    PI_TARGET, PulseBridgeConfig, PulseServer, ROOT_IMAGE_DISK_ID, WORKSPACE_RELAY_PORT_NAME,
    WORKSPACE_RELAY_ROOT, WORKSPACE_TAG, WORKSPACE_TARGET, WaypipeConfig, WorkspaceRelayConfig,
    ZVEC_GREP_TAG, ZVEC_GREP_TARGET, canonical_mount_target, share_relative_target,
};

#[cfg(test)]
use self::codec::{decode_text_for_debug, push_field};
#[cfg(test)]
use self::components::resources::default_ram_mib_from_meminfo;
pub(crate) use self::components::resources::resolve_ram_mib;

impl LaunchConfig {
    /// Build the serialized helper/libkrun launch contract from explicit contributors.
    pub(crate) fn build_for_task(spec: LaunchSpec<'_>) -> Result<Self> {
        let ram_mib = components::resources::resolve_ram_mib(spec.mem_gib)?;
        let mounts = components::mounts::mounts_with_host_nix_overlay(
            spec.mounts,
            spec.host_nix_overlay.as_ref(),
        )?;
        // A task launch serves `/workspace` either from a bind mount or from its own
        // disk; a mount-less maintenance VM is neither and is exempt.
        if !mounts.is_empty()
            && !spec
                .disks
                .iter()
                .any(|disk| disk.id == model::WORKSPACE_DISK_ID)
        {
            components::mounts::require_workspace_mount(&mounts)?;
        }
        if let Some(mount) = &spec.guest_init_override {
            components::guest_init::validate_guest_init_override_mount(
                mount,
                spec.guest_init_exec,
            )?;
        }

        let mut guest_config_env = guest_env::bootstrap_env(
            &spec.image_process_config.env,
            components::identity::required_env(spec.host_uid, spec.host_gid),
        )?;
        if spec.root {
            guest_env::insert_env(&mut guest_config_env, model::ENTER_AS_ROOT_ENV, "1");
        }
        if spec.profile {
            guest_env::insert_env(&mut guest_config_env, model::GUEST_PROFILE_ENV, "1");
        }
        if spec.log_level.enables_debug() {
            guest_env::insert_env(&mut guest_config_env, model::GUEST_DEBUG_ENV, "1");
        }
        // The guest's levers are on unless the caller turns them off, so the
        // disabling value is the only one that has to reach the guest.
        if let Some((key, value)) = components::responsive::guest_env_pair(
            std::env::var(components::responsive::ENABLE_ENV)
                .ok()
                .as_deref(),
        ) {
            guest_env::insert_env(&mut guest_config_env, key, value);
        }
        guest_env::insert_env(
            &mut guest_config_env,
            model::NIX_ALLOCATOR_ENV,
            spec.allocator.as_env_value(),
        );
        components::network::contribute_guest_env(&mut guest_config_env, spec.network_mode);
        if let Some(pulse) = spec.pulse
            && let Some(value) = pulse.direct_env_value()
        {
            guest_env::insert_env(&mut guest_config_env, model::GUEST_PULSE_SERVER_ENV, &value);
        }
        if let Some(pulse_bridge) = &spec.pulse_bridge {
            guest_env::insert_env(
                &mut guest_config_env,
                model::GUEST_PULSE_BRIDGE_PORT_ENV,
                &pulse_bridge.guest_port.to_string(),
            );
        }
        if spec.gpu_mode == crate::runtime::vm::gpu::GpuMode::Drm {
            guest_env::insert_env(&mut guest_config_env, model::GUEST_GPU_DRM_ENV, "1");
        }
        if spec.wayland {
            guest_env::insert_env(&mut guest_config_env, model::GUEST_WAYLAND_ENV, "1");
        }
        if !spec.new_perms.is_empty() {
            guest_env::insert_env(
                &mut guest_config_env,
                model::GUEST_PERMISSIONS_ENV,
                &spec.new_perms.to_string(),
            );
        }
        if let Some(waypipe) = &spec.waypipe {
            guest_env::insert_env(
                &mut guest_config_env,
                model::GUEST_WAYPIPE_PORT_ENV,
                &waypipe.guest_port.to_string(),
            );
        }
        if let Some(relay) = &spec.workspace_relay {
            guest_env::insert_env(
                &mut guest_config_env,
                model::GUEST_WORKSPACE_RELAY_PORT_ENV,
                &relay.port_name,
            );
            guest_env::insert_env(
                &mut guest_config_env,
                model::GUEST_WORKSPACE_RELAY_ROOT_ENV,
                WORKSPACE_RELAY_ROOT,
            );
        }
        if let Some(exec) = &spec.exec {
            guest_env::insert_env(
                &mut guest_config_env,
                model::GUEST_EXEC_PORT_ENV,
                &exec.guest_port.to_string(),
            );
            guest_env::insert_env(
                &mut guest_config_env,
                model::GUEST_EXEC_PROTOCOL_VERSION_ENV,
                &exec.protocol_version.to_string(),
            );
        }
        if let Some(managed) = &spec.managed_session {
            guest_env::insert_env(&mut guest_config_env, model::GUEST_SESSION_MANAGED_ENV, "1");
            guest_env::insert_env(
                &mut guest_config_env,
                model::GUEST_ATTACH_PROTOCOL_VERSION_ENV,
                &managed.protocol_version.to_string(),
            );
        }
        // `--swap-disk` turns on the guest's shared workload cgroup. The guest
        // must not infer the threshold from guest memory state: pass the
        // configured guest RAM the launch resolved, and mark only an explicit
        // command after `--` as a workload member.
        if spec
            .disks
            .iter()
            .any(|disk| disk.id == crate::runtime::swap_disk::SWAP_DISK_ID)
        {
            let configured_ram_bytes = u64::from(ram_mib) * 1024 * 1024;
            guest_env::insert_env(
                &mut guest_config_env,
                model::GUEST_WORKLOAD_CGROUP_RAM_BYTES_ENV,
                &configured_ram_bytes.to_string(),
            );
            if !spec.guest_command.is_empty() {
                guest_env::insert_env(
                    &mut guest_config_env,
                    model::GUEST_WORKLOAD_CGROUP_LAUNCH_COMMAND_ENV,
                    "1",
                );
            }
        }
        for (key, value) in spec.extra_env {
            guest_config_env.insert(key, value);
        }

        Ok(Self {
            task_rootfs: spec.task_rootfs.to_path_buf(),
            hostname: spec.hostname.to_owned(),
            mounts,
            host_nix_overlay: spec.host_nix_overlay,
            guest_init_override: spec.guest_init_override,
            disks: spec.disks,
            ram_mib,
            vcpus: spec.vcpus,
            log_level: spec.log_level,
            network_mode: spec.network_mode,
            gpu_mode: spec.gpu_mode,
            gpu_shm_bytes: spec.gpu_shm_bytes,
            zero_copy_shm: spec.zero_copy_shm,
            zero_message_open: spec.zero_message_open,
            no_flush: spec.no_flush,
            cache_symlinks: spec.cache_symlinks,
            negative_entry_millis: spec.negative_entry_millis,
            new_perms: spec.new_perms,
            publish: spec.publish.to_vec(),
            workdir: components::process::workdir_from_image(
                spec.image_process_config.working_dir.as_deref(),
            ),
            exec_path: spec.guest_init_exec.to_owned(),
            argv: components::process::guest_init_argv(
                spec.guest_command,
                &spec.image_process_config.cmd,
            ),
            env: vec![(
                model::KRUN_CONFIG_ENV.to_owned(),
                CANG_KRUN_CONFIG_PATH.to_owned(),
            )],
            guest_config_env: guest_config_env.into_iter().collect(),
            passt_fd: None,
            pulse_bridge: spec.pulse_bridge,
            waypipe: spec.waypipe,
            exec: spec.exec,
            managed_session: spec.managed_session,
            workspace_relay: spec.workspace_relay,
            balloon: spec.balloon,
            console_backpressure: spec.console_backpressure,
            seccomp: Default::default(),
            landlock: Default::default(),
        })
    }

    pub(crate) fn with_root_export(&self, root_export: PathBuf) -> Self {
        let mut config = self.clone();
        config.task_rootfs = root_export;
        config
    }

    pub(crate) fn with_passt_fd(&self, passt_fd: i32) -> Self {
        let mut config = self.clone();
        config.passt_fd = Some(passt_fd);
        config
    }

    pub(crate) fn is_managed_session(&self) -> bool {
        self.managed_session.is_some()
    }

    #[cfg(test)]
    pub(crate) fn guest_config_env_contains(&self, name: &str, value: &str) -> bool {
        self.guest_config_env
            .iter()
            .any(|(key, actual)| key == name && actual == value)
    }
}

#[cfg(test)]
mod tests;
