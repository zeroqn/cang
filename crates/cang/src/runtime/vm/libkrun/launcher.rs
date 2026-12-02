//! Direct libkrun launch sequencing from a prepared `LaunchConfig`.

use anyhow::{Context, Result, anyhow};
#[cfg(test)]
use std::cell::RefCell;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::Duration;

use crate::runtime::launch::config::{
    BindMount, LaunchConfig, NetworkMode, ROOT_IMAGE_DISK_ID, WORKSPACE_DISK_ID,
    share_relative_target,
};
use crate::runtime::publish::tsi_port_forwards;
use crate::runtime::seccomp::{self, SeccompMode};
use crate::runtime::session::supervisor::rlimits::host_nofile_hard_limit;
use crate::runtime::vm::gpu::GpuMode;

use cang_libkrun::{
    CANG_FS_ROOT_TAG, CANG_FS_WORKER_THREADS, CANG_LIBKRUN_COMPAT_NET_FEATURES,
    CANG_VIRTIOFS_CACHE_SYMLINKS, CANG_VIRTIOFS_CACHE_SYMLINKS_ENV,
    CANG_VIRTIOFS_NEGATIVE_ENTRY_TIMEOUT_ENV, CANG_VIRTIOFS_NEGATIVE_ENTRY_TIMEOUT_MILLIS,
    CANG_VIRTIOFS_NO_FLUSH, CANG_VIRTIOFS_NO_FLUSH_ENV, CANG_VIRTIOFS_STATS_ENV,
    CANG_VIRTIOFS_ZERO_MESSAGE_OPEN, CANG_VIRTIOFS_ZERO_MESSAGE_OPEN_ENV, Handle, LibkrunApi,
};

pub(in crate::runtime::vm::libkrun) const PROFILE_KERNEL_CMDLINE_APPEND: &str =
    "ignore_loglevel loglevel=7 printk.time=1 initcall_debug";
/// The libkrunfw kernel is built with `CONFIG_TRANSPARENT_HUGEPAGE_MADVISE`, so
/// the guest hands out 4 KiB pages to everything that does not call
/// `madvise(MADV_HUGEPAGE)` first - which glibc malloc, rustc and Chromium
/// never do. Every launch therefore asks the guest kernel for an `always`
/// default, which is what an allocation-heavy guest workload (compiler, browser,
/// agent toolchain) buys its TLB and page-fault savings from. A workload that
/// wants its old behaviour back can still call `madvise(MADV_NOHUGEPAGE)`.
pub(in crate::runtime::vm::libkrun) const GUEST_KERNEL_CMDLINE_APPEND: &str =
    "transparent_hugepage=always";
/// `KRUN_TSI_FLAGS_HIJACK_INET`: the guest's TCP/UDP traffic is hijacked to the
/// host when no virtio-net device is configured.
const CANG_TSI_FLAG_HIJACK_INET: u32 = 1;
const CANG_VSOCK_GUEST_CID: u64 = 3;
const CANG_NET_DEVICE_ID: &str = "net0";
const CANG_PASST_MAC: [u8; 6] = [0x5a, 0x94, 0xef, 0xe4, 0x0c, 0xee];
const VIRGLRENDERER_USE_EGL: u32 = 1 << 0;
const VIRGLRENDERER_THREAD_SYNC: u32 = 1 << 1;
const VIRGLRENDERER_VENUS: u32 = 1 << 6;
const VIRGLRENDERER_RENDER_SERVER: u32 = 1 << 9;
const VIRGLRENDERER_DRM: u32 = 1 << 10;
const VIRGLRENDERER_USE_VIDEO: u32 = 1 << 11;
// Venus Vulkan renderer via an external render server. Proven against the L1
// virtio-gpu DRM capset: the guest sees a hardware-backed RADV venus device.
// The venus renderer runs in the sandboxed render server (RENDER_SERVER is
// respected by venus but ignored by virgl), while vrend runs in-process for
// GL and VA-API video (USE_EGL + USE_VIDEO with a get_drm_fd callback).
// USE_VIDEO reaches virglrenderer through libkrun's set_use_video and the
// rutabaga flag of the same name; with it vrend initializes libva on the
// render node and advertises the host's profiles to the guest, so the guest's
// virtio_gpu VA driver reports the host's H.264/HEVC/VP9/AV1/JPEG set instead
// of VAProfileNone.
// THREAD_SYNC enables a background vrend-sync thread that retires GL fences
// independently of the guest's command submission. This is required for video
// decode (which blocks synchronously on the decode fence) — without it, the
// fence is only checked once at the end of submit and never again.
const VIRGLRENDERER_VENUS_FLAGS: u32 = VIRGLRENDERER_USE_EGL
    | VIRGLRENDERER_THREAD_SYNC
    | VIRGLRENDERER_VENUS
    | VIRGLRENDERER_RENDER_SERVER
    | VIRGLRENDERER_DRM
    | VIRGLRENDERER_USE_VIDEO;
/// The virtio-gpu shared-memory window the guest maps venus blob resources
/// through.
///
/// Every `vkMapMemory` of host-visible device memory in a venus guest is served
/// by mapping the exported dma-buf over a slice of this region
/// (`virtio_gpu::resource_map_blob`), so its size is the *cumulative* budget for
/// simultaneously mapped GPU memory, not a per-allocation cap. 256 MiB was enough
/// for the GL and video paths that predate venus; a llama.cpp-class Vulkan
/// backend maps hundreds of MiB of weight buffers and falls back to the CPU once
/// the budget is gone (measured, below).
pub(in crate::runtime::vm::libkrun) const GPU_SHM_SIZE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Floor, not an exact value, so the window can grow without a second edit here.
///
/// At 256 MiB a llama.cpp-class Vulkan backend capped out at ~192 MiB of live
/// mappings, failed to map its 633 MiB of `qwen3-embedding-0.6b` weight buffers
/// with `VK_ERROR_OUT_OF_DEVICE_MEMORY`, and silently fell back to the CPU
/// (that 15-file / 8.8 k-line corpus: 1 m 30 s on venus at 4 GiB, 44 m 28 s on
/// the CPU).
const _: () = assert!(
    GPU_SHM_SIZE_BYTES >= 1 << 30,
    "the virtio-gpu shm window must hold a Vulkan backend's live mapped buffers (>= 1 GiB)"
);
/// Env var the supervisor sets on the VM worker carrying the parent end of the
/// SOCK_SEQPACKET socketpair connected to the render-server runner.
pub(crate) const RENDER_SERVER_FD_ENV: &str = "CANG_RENDER_SERVER_FD";

/// Whether this launch asks for zero-message opens on the virtio-fs share.
///
/// cang's default is [`CANG_VIRTIOFS_ZERO_MESSAGE_OPEN`]; `CANG_VIRTIOFS_ZERO_MESSAGE_OPEN`
/// in the environment overrides it so an A/B can run one binary twice. An
/// unparseable value is refused rather than silently taking either arm, because
/// an A/B that quietly ran the same arm on both sides is worse than a launch
/// that failed.
fn zero_message_open_enabled(cli_choice: Option<bool>) -> bool {
    resolve_zero_message_open(
        cli_choice,
        std::env::var(CANG_VIRTIOFS_ZERO_MESSAGE_OPEN_ENV)
            .ok()
            .as_deref(),
    )
}

/// Resolve the knob from the CLI flag and the environment override.
///
/// Precedence: `--virtiofs=zero-message-open:on|off` (an instruction for this launch) wins
/// over the environment, which wins over cang's default. The environment stays
/// because it is what makes an A/B run possible with one binary.
fn resolve_zero_message_open(cli_choice: Option<bool>, env_value: Option<&str>) -> bool {
    if let Some(choice) = cli_choice {
        return choice;
    }
    match env_value {
        Some(value) => match parse_env_flag(value) {
            Some(enabled) => enabled,
            None => {
                tracing::warn!(
                    value = %value,
                    "{CANG_VIRTIOFS_ZERO_MESSAGE_OPEN_ENV} is not 0/1, ignoring it"
                );
                CANG_VIRTIOFS_ZERO_MESSAGE_OPEN
            }
        },
        None => CANG_VIRTIOFS_ZERO_MESSAGE_OPEN,
    }
}

/// Whether this launch asks the share to answer `FUSE_FLUSH` with `-ENOSYS`.
fn no_flush_enabled(cli_choice: Option<bool>) -> bool {
    resolve_no_flush(
        cli_choice,
        std::env::var(CANG_VIRTIOFS_NO_FLUSH_ENV).ok().as_deref(),
    )
}

/// Resolve the no-flush knob: `--virtiofs=no-flush:on|off` over the environment, which
/// overrides cang's default. An unparseable environment value keeps the default
/// and says so, rather than running an arm the caller did not ask for.
fn resolve_no_flush(cli_choice: Option<bool>, env_value: Option<&str>) -> bool {
    if let Some(choice) = cli_choice {
        return choice;
    }
    match env_value {
        Some(value) => match parse_env_flag(value) {
            Some(enabled) => enabled,
            None => {
                tracing::warn!(
                    value = %value,
                    "{CANG_VIRTIOFS_NO_FLUSH_ENV} is not 0/1, ignoring it"
                );
                CANG_VIRTIOFS_NO_FLUSH
            }
        },
        None => CANG_VIRTIOFS_NO_FLUSH,
    }
}

/// Whether this launch asks the share to advertise `FUSE_CACHE_SYMLINKS`.
fn cache_symlinks_enabled(cli_choice: Option<bool>) -> bool {
    resolve_cache_symlinks(
        cli_choice,
        std::env::var(CANG_VIRTIOFS_CACHE_SYMLINKS_ENV)
            .ok()
            .as_deref(),
    )
}

/// Resolve the symlink-cache knob: `--virtiofs=cache-symlinks:on|off` over the
/// environment, which overrides cang's default. An unparseable environment value
/// keeps the default and says so, rather than running an arm the caller did not
/// ask for.
fn resolve_cache_symlinks(cli_choice: Option<bool>, env_value: Option<&str>) -> bool {
    if let Some(choice) = cli_choice {
        return choice;
    }
    match env_value {
        Some(value) => match parse_env_flag(value) {
            Some(enabled) => enabled,
            None => {
                tracing::warn!(
                    value = %value,
                    "{CANG_VIRTIOFS_CACHE_SYMLINKS_ENV} is not 0/1, ignoring it"
                );
                CANG_VIRTIOFS_CACHE_SYMLINKS
            }
        },
        None => CANG_VIRTIOFS_CACHE_SYMLINKS,
    }
}

/// How long a lookup of a *missing* name may be cached in the guest, from
/// `--virtiofs=negative-entry:<milliseconds>` and then the environment.
fn negative_entry_timeout(cli_choice: Option<u64>) -> Option<Duration> {
    resolve_negative_entry_millis(
        cli_choice,
        std::env::var(CANG_VIRTIOFS_NEGATIVE_ENTRY_TIMEOUT_ENV)
            .ok()
            .as_deref(),
    )
    .filter(|millis| *millis > 0)
    .map(Duration::from_millis)
}

/// Resolve the negative-entry lifetime in milliseconds; `0` turns the negative
/// entry off (every miss costs a round trip again, and a file the host adds is
/// visible at the very next lookup).
fn resolve_negative_entry_millis(cli_choice: Option<u64>, env_value: Option<&str>) -> Option<u64> {
    if let Some(choice) = cli_choice {
        return Some(choice);
    }
    match env_value {
        Some(value) => match value.trim().parse::<u64>() {
            Ok(millis) => Some(millis),
            Err(_) => {
                tracing::warn!(
                    value = %value,
                    "{CANG_VIRTIOFS_NEGATIVE_ENTRY_TIMEOUT_ENV} is not milliseconds, ignoring it"
                );
                Some(CANG_VIRTIOFS_NEGATIVE_ENTRY_TIMEOUT_MILLIS)
            }
        },
        None => Some(CANG_VIRTIOFS_NEGATIVE_ENTRY_TIMEOUT_MILLIS),
    }
}

/// Whether this launch asks the fork to log the fuse opcode histogram.
/// Prototype switch: open writable disks with `O_DIRECT`, so the host page cache
/// leaves the guest's write path. `CANG_BLOCK_DIRECT_IO=1` turns it on for a run.
///
/// The measurement that motivates it is the bimodality in
/// `docs/wayfinder/guest-root-on-blk/notes/26`: the same 512 MB `fsync` write into
/// the workspace disk runs between 35 and 374 MB/s inside one guest, while a
/// RAM-backed image had none of those slumps - so the host page cache is the suspect.
/// This is an experiment seam, not a shipped flag: it becomes one only if the write
/// cost becomes stable with it.
const BLOCK_DIRECT_IO_ENV: &str = "CANG_BLOCK_DIRECT_IO";

fn block_direct_io_enabled() -> bool {
    std::env::var(BLOCK_DIRECT_IO_ENV)
        .ok()
        .and_then(|value| parse_env_flag(&value))
        .unwrap_or(false)
}

/// Which disks take the prototype direct-I/O path.
///
/// Only the writable ones: the workspace disk is the only disk a task writes to, and
/// it is where the measured variance lives. The root image and the `/nix` lower are
/// read-only and served by pooled parallel reads, which direct I/O would bypass the
/// page cache for - a read regression there would confound the write measurement.
pub(super) fn disk_direct_io(disk_id: &str, read_only: bool, enabled: bool) -> bool {
    enabled && !read_only && disk_id == WORKSPACE_DISK_ID
}

fn opcode_stats_enabled() -> bool {
    std::env::var(CANG_VIRTIOFS_STATS_ENV)
        .ok()
        .and_then(|value| parse_env_flag(&value))
        .unwrap_or(false)
}

fn parse_env_flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
type AuditStartMarkerHook = Box<dyn FnMut() -> Result<()>>;

#[cfg(test)]
thread_local! {
    static AUDIT_START_MARKER_HOOK: RefCell<Option<AuditStartMarkerHook>> =
        RefCell::new(None);
}

#[cfg(test)]
pub(in crate::runtime) fn with_audit_start_marker_hook_for_test<T>(
    hook: impl FnMut() -> Result<()> + 'static,
    action: impl FnOnce() -> T,
) -> T {
    struct MarkerHookGuard;

    impl Drop for MarkerHookGuard {
        fn drop(&mut self) {
            AUDIT_START_MARKER_HOOK.with(|hook| {
                *hook.borrow_mut() = None;
            });
        }
    }

    AUDIT_START_MARKER_HOOK.with(|slot| {
        assert!(
            slot.borrow().is_none(),
            "nested seccomp audit marker hooks are not supported"
        );
        *slot.borrow_mut() = Some(Box::new(hook));
    });
    let _guard = MarkerHookGuard;
    action()
}

#[derive(Debug)]
pub(in crate::runtime) struct DirectLibkrunLauncher<A> {
    api: A,
    /// Test-only override for the PTY transport; `None` follows the selector.
    pty_transport: Option<bool>,
}

impl<A: LibkrunApi> DirectLibkrunLauncher<A> {
    pub(in crate::runtime) fn new(api: A) -> Self {
        Self {
            api,
            pty_transport: None,
        }
    }

    /// Pin the PTY transport for a test: `true` is the console port, `false` the
    /// vsock path. Production reads `CANG_PTY_TRANSPORT` instead.
    #[cfg(test)]
    pub(in crate::runtime) fn with_pty_transport(mut self, console_port: bool) -> Self {
        self.pty_transport = Some(console_port);
        self
    }

    #[cfg(test)]
    pub(in crate::runtime) fn start_enter(self, config: &LaunchConfig) -> Result<()> {
        self.start_enter_with_pre_enter_hook(config, || Ok(()))
    }

    #[cfg(test)]
    pub(in crate::runtime) fn start_enter_with_pre_enter_hook(
        self,
        config: &LaunchConfig,
        before_start_enter: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.start_enter_profiled_with_pre_enter_hook(config, None, before_start_enter)
    }

    pub(in crate::runtime) fn start_enter_profiled_with_pre_enter_hook(
        self,
        config: &LaunchConfig,
        profile_path: Option<&Path>,
        before_start_enter: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let host_nofile_hard_limit = host_nofile_hard_limit()?;
        self.start_enter_profiled_with_nofile_hard_limit(
            config,
            profile_path,
            before_start_enter,
            host_nofile_hard_limit,
        )
    }

    #[cfg(test)]
    pub(in crate::runtime) fn start_enter_with_host_nofile_hard_limit(
        self,
        config: &LaunchConfig,
        host_nofile_hard_limit: libc::rlim_t,
    ) -> Result<()> {
        self.start_enter_profiled_with_nofile_hard_limit(
            config,
            None,
            || Ok(()),
            host_nofile_hard_limit,
        )
    }

    fn start_enter_profiled_with_nofile_hard_limit(
        mut self,
        config: &LaunchConfig,
        profile_path: Option<&Path>,
        before_start_enter: impl FnOnce() -> Result<()>,
        host_nofile_hard_limit: libc::rlim_t,
    ) -> Result<()> {
        tracing::debug!(
            level = ?config.log_level,
            libkrun_level = config.log_level.libkrun_log_level(),
            "libkrun log init: begin"
        );
        setup(
            "krun_init_log",
            self.api.init_log(config.log_level.libkrun_log_level()),
        )?;
        tracing::debug!("libkrun log init: complete");
        tracing::debug!("krun_vmm_builder_new: begin");
        let builder = setup("krun_vmm_builder_new", self.api.vmm_builder_new())?;
        tracing::debug!(builder, "krun_vmm_builder_new: complete");
        let mut builder = builder;
        let console_log =
            match self.configure(&mut builder, config, profile_path, host_nofile_hard_limit) {
                Ok(console_log) => console_log,
                Err(err) => {
                    let _ = self.api.vmm_builder_destroy(builder);
                    return Err(err);
                }
            };
        // The managed console's output file must stay open until the VMM has
        // duplicated the fd, which happens in `vmm_builder_build`.
        let _console_log = console_log;
        if let Err(err) =
            before_start_enter().and_then(|()| emit_audit_start_marker_for_launch(config))
        {
            let _ = self.api.vmm_builder_destroy(builder);
            return Err(err);
        }
        let vmm = setup(
            "krun_vmm_builder_build",
            self.api.vmm_builder_build(builder),
        )?;
        tracing::debug!(vmm, "krun_vmm_builder_build: complete");
        tracing::debug!(vmm, "krun_vmm_run: begin");
        self.api
            .vmm_run(vmm)
            .with_context(|| "libkrun start failed: krun_vmm_run")
    }

    /// Configure the payload, the init config, the devices and the VMM builder.
    ///
    /// Returns the managed guest's kernel-console file, which the caller must
    /// keep open until the VMM has duplicated its fd.
    fn configure(
        &mut self,
        builder: &mut Handle,
        config: &LaunchConfig,
        profile_path: Option<&Path>,
        host_nofile_hard_limit: libc::rlim_t,
    ) -> Result<Option<File>> {
        tracing::debug!(
            builder = *builder,
            vcpus = config.vcpus,
            ram_mib = config.ram_mib,
            "krun_vmm_builder_vcpus/ram_mib: begin"
        );
        *builder = setup(
            "krun_vmm_builder_vcpus",
            self.api.vmm_builder_vcpus(*builder, config.vcpus),
        )?;
        *builder = setup(
            "krun_vmm_builder_ram_mib",
            self.api.vmm_builder_ram_mib(*builder, config.ram_mib),
        )?;

        let devices = setup(
            "krun_mmio_device_manager_new",
            self.api.mmio_device_manager_new(),
        )?;

        self.configure_gpu(
            devices,
            config.gpu_mode,
            config.gpu_shm_bytes,
            config.zero_copy_shm,
        )?;
        self.configure_nested_virt(builder)?;
        self.configure_transparent_huge_pages(builder)?;
        let console_log = self.configure_console(devices, config)?;
        let transport_port = self
            .pty_transport
            .unwrap_or_else(crate::runtime::session::pty_console_port::arm_active);
        self.configure_proto_pty_console(devices, config, transport_port)?;

        let overlay = setup("krun_fs_overlay_new", self.api.fs_overlay_new())?;
        tracing::debug!(builder = *builder, "krun_payload_load_krunfw: begin");
        let payload = setup("krun_payload_load_krunfw", self.api.payload_load_krunfw())?;
        tracing::debug!(payload, "krun_payload_load_krunfw: complete");
        tracing::debug!(
            payload,
            fragment = GUEST_KERNEL_CMDLINE_APPEND,
            "krun_payload_append_cmdline: begin"
        );
        setup(
            "krun_payload_append_cmdline",
            self.api
                .payload_append_cmdline(payload, GUEST_KERNEL_CMDLINE_APPEND),
        )?;
        tracing::debug!(payload, "krun_payload_append_cmdline: complete");
        self.configure_init_config(overlay, payload, config, host_nofile_hard_limit)?;

        tracing::debug!(
            rootfs = %config.task_rootfs.display(),
            tag = CANG_FS_ROOT_TAG,
            "krun_fs_device_new: begin"
        );
        let rootfs = setup(
            "krun_fs_device_new",
            self.api
                .fs_device_new(CANG_FS_ROOT_TAG, &config.task_rootfs, false),
        )?;
        tracing::debug!(rootfs, "krun_fs_device_new: complete");
        setup(
            "krun_fs_device_set_overlay",
            self.api.fs_device_set_overlay(rootfs, overlay),
        )?;
        tracing::debug!(
            threads = CANG_FS_WORKER_THREADS,
            "krun_fs_device_set_worker_threads: begin"
        );
        setup(
            "krun_fs_device_set_worker_threads",
            self.api
                .fs_device_set_worker_threads(rootfs, CANG_FS_WORKER_THREADS),
        )?;
        let zero_message_open = zero_message_open_enabled(config.zero_message_open);
        tracing::debug!(
            enabled = zero_message_open,
            "krun_fs_device_set_zero_message_open: begin"
        );
        setup(
            "krun_fs_device_set_zero_message_open",
            self.api
                .fs_device_set_zero_message_open(rootfs, zero_message_open),
        )?;
        let no_flush = no_flush_enabled(config.no_flush);
        tracing::debug!(enabled = no_flush, "krun_fs_device_set_no_flush: begin");
        setup(
            "krun_fs_device_set_no_flush",
            self.api.fs_device_set_no_flush(rootfs, no_flush),
        )?;
        let cache_symlinks = cache_symlinks_enabled(config.cache_symlinks);
        tracing::debug!(
            enabled = cache_symlinks,
            "krun_fs_device_set_cache_symlinks: begin"
        );
        setup(
            "krun_fs_device_set_cache_symlinks",
            self.api
                .fs_device_set_cache_symlinks(rootfs, cache_symlinks),
        )?;
        let negative_entry = negative_entry_timeout(config.negative_entry_millis);
        tracing::debug!(
            timeout_ms = negative_entry.map(|t| t.as_millis()),
            "krun_fs_device_set_negative_entry: begin"
        );
        setup(
            "krun_fs_device_set_negative_entry",
            self.api.fs_device_set_negative_entry(
                rootfs,
                negative_entry.is_some(),
                negative_entry.map(|t| t.as_millis() as u64).unwrap_or(0),
            ),
        )?;
        let opcode_stats = opcode_stats_enabled();
        tracing::debug!(
            enabled = opcode_stats,
            "krun_fs_device_set_opcode_stats: begin"
        );
        setup(
            "krun_fs_device_set_opcode_stats",
            self.api.fs_device_set_opcode_stats(rootfs, opcode_stats),
        )?;
        add_device(&mut self.api, devices, rootfs)?;

        for disk in &config.disks {
            tracing::debug!(
                disk_id = %disk.id,
                disk_path = %disk.path.display(),
                read_only = disk.read_only,
                "krun_block_device_new: begin"
            );
            let device = setup(
                "krun_block_device_new",
                self.api
                    .block_device_new(&disk.id, &disk.path, disk.read_only),
            )?;
            let direct_io = disk_direct_io(&disk.id, disk.read_only, block_direct_io_enabled());
            if direct_io {
                tracing::debug!(disk_id = %disk.id, "krun_block_device_set_direct_io: begin");
                setup(
                    "krun_block_device_set_direct_io",
                    self.api.block_device_set_direct_io(device, true),
                )?;
                tracing::debug!(disk_id = %disk.id, "krun_block_device_set_direct_io: complete");
            }
            add_device(&mut self.api, devices, device)?;
            tracing::debug!(disk_id = %disk.id, direct_io, "krun_block_device_new: complete");
        }

        self.configure_vsock(devices, config)?;
        self.configure_network(devices, config)?;
        self.configure_rtc(devices)?;
        self.configure_balloon(devices)?;

        if let Some(profile_path) = profile_path {
            tracing::debug!(profile_path = %profile_path.display(), "krun_vmm_builder_set_profile_path: begin");
            *builder = setup(
                "krun_vmm_builder_set_profile_path",
                self.api.set_profile_path(*builder, profile_path),
            )?;
            tracing::debug!(
                payload,
                fragment = PROFILE_KERNEL_CMDLINE_APPEND,
                "krun_payload_append_cmdline: begin"
            );
            self.api
                .payload_append_cmdline(payload, PROFILE_KERNEL_CMDLINE_APPEND)?;
            tracing::debug!(payload, "krun_payload_append_cmdline: complete");
        }

        *builder = setup(
            "krun_vmm_builder_payload",
            self.api.vmm_builder_payload(*builder, payload),
        )?;
        *builder = setup(
            "krun_vmm_builder_devices",
            self.api.vmm_builder_devices(*builder, devices),
        )?;
        Ok(console_log)
    }

    fn configure_gpu(
        &mut self,
        devices: Handle,
        gpu_mode: GpuMode,
        gpu_shm_bytes: Option<u64>,
        zero_copy_shm: bool,
    ) -> Result<()> {
        match gpu_mode {
            GpuMode::Off => Ok(()),
            GpuMode::Drm => {
                let render_server_fd = std::env::var(RENDER_SERVER_FD_ENV)
                    .context("gpu mode drm requires a sandboxed render server runner")?
                    .parse::<i32>()
                    .context("render server fd env value is not a valid fd number")?;
                let shm_size = gpu_shm_bytes.unwrap_or(GPU_SHM_SIZE_BYTES);
                if shm_size < 1 << 30 {
                    tracing::warn!(
                        shm_size,
                        "gpu shm window is below 1 GiB: a Vulkan backend mapping hundreds of MiB may run out of live mappings and silently fall back to the CPU"
                    );
                }
                tracing::debug!(
                    virgl_flags = VIRGLRENDERER_VENUS_FLAGS,
                    shm_size,
                    render_server_fd,
                    "krun_gpu_device_new: begin"
                );
                let device = setup(
                    "krun_gpu_device_new",
                    self.api.gpu_device_new(
                        VIRGLRENDERER_VENUS_FLAGS,
                        shm_size,
                        render_server_fd,
                        zero_copy_shm,
                    ),
                )?;
                add_device(&mut self.api, devices, device)?;
                tracing::debug!(device, "krun_gpu_device_new: complete");
                Ok(())
            }
        }
    }

    fn configure_nested_virt(&mut self, builder: &mut Handle) -> Result<()> {
        tracing::debug!("krun_check_nested_virt: begin");
        match self.api.check_nested_virt() {
            Ok(true) => {
                tracing::debug!("krun_check_nested_virt: host nested virtualization supported");
            }
            Ok(false) => {
                tracing::warn!(
                    "krun_check_nested_virt: host nested virtualization is not reported as supported; requesting nested virtualization anyway"
                );
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "krun_check_nested_virt: support check failed; requesting nested virtualization anyway"
                );
            }
        }
        tracing::debug!("krun_vmm_builder_nested_virt: begin");
        *builder = setup(
            "krun_vmm_builder_nested_virt",
            self.api.vmm_builder_nested_virt(*builder, true),
        )?;
        tracing::debug!("krun_vmm_builder_nested_virt: complete");
        Ok(())
    }

    /// Ask for transparent-huge-page-backed guest RAM.
    ///
    /// `krun_vmm_builder_transparent_huge_pages` advises `MADV_HUGEPAGE` on every
    /// guest memory region before the payload is loaded, so a host with THP set
    /// to `madvise` - the default on most distributions - backs guest RAM with
    /// 2 MiB pages instead of 4 KiB ones, at the same RSS. With THP set to
    /// `never` the advice is ignored; a host kernel built without THP support
    /// fails the build, which is upstream's contract.
    fn configure_transparent_huge_pages(&mut self, builder: &mut Handle) -> Result<()> {
        tracing::debug!("krun_vmm_builder_transparent_huge_pages: begin");
        *builder = setup(
            "krun_vmm_builder_transparent_huge_pages",
            self.api.vmm_builder_transparent_huge_pages(*builder, true),
        )?;
        tracing::debug!("krun_vmm_builder_transparent_huge_pages: complete");
        Ok(())
    }

    /// PROTOTYPE (map `pty-on-console`, ticket 01): a named virtio-console data
    /// port, so the guest's PTY traffic can be measured on a port of its own
    /// instead of the shared vsock attach channel.
    ///
    /// `CANG_PROTO_PTY_CONSOLE` names a host directory; the launcher creates
    /// two regular files there and gives the port one direction each - the
    /// guest reads what `cang-pty-in` holds and everything it writes lands in
    /// `cang-pty-out`. A regular file never applies backpressure, so this arm
    /// proves the transport (a named vport, both directions) and nothing about
    /// stalls: a pressure arm needs a consumer that can stop draining.
    ///
    /// Env-gated the way `CANG_PROTO_EXTRA_DISK` is, and a launch without the
    /// variable is unchanged.
    fn configure_proto_pty_console(
        &mut self,
        devices: Handle,
        config: &LaunchConfig,
        transport_port: bool,
    ) -> Result<()> {
        const PROTO_PTY_CONSOLE_ENV: &str = "CANG_PROTO_PTY_CONSOLE";
        const PROTO_PTY_PORT_NAME: &str = "cang-pty";
        const PROTO_PTY_INPUT_FILE: &str = "cang-pty-in";
        const PROTO_PTY_OUTPUT_FILE: &str = "cang-pty-out";
        const PROTO_PTY_RELAY_ENV: &str = "CANG_PROTO_PTY_RELAY";
        // Two shapes, and the transport decides which:
        //
        // - the default (`CANG_PTY_TRANSPORT` unset or `console`): the port's
        //   peers are two socketpairs, the worker keeps the other ends and pumps
        //   `client <-> port` from `<task>/pty-port.sock` for the CLI;
        // - the transport arms: `CANG_PROTO_PTY_CONSOLE=<dir>` drives the port
        //   from two files so the arm can speak the protocol itself, and
        //   `CANG_PROTO_PTY_RELAY=1` adds the relay on top of that shape.
        let file_arm = std::env::var_os(PROTO_PTY_CONSOLE_ENV).filter(|dir| !dir.is_empty());
        let relay_requested = std::env::var_os(PROTO_PTY_RELAY_ENV).is_some();
        let relay_shape = match (&file_arm, relay_requested) {
            (Some(_), false) => false,
            (Some(_), true) => true,
            (None, _) => transport_port && config.managed_session.is_some(),
        };
        if !relay_shape && file_arm.is_none() {
            return Ok(());
        }
        let input_path;
        let output_path;
        let mut input = None;
        let mut output = None;
        if let Some(dir) = &file_arm {
            let dir = std::path::PathBuf::from(dir);
            std::fs::create_dir_all(&dir).with_context(|| {
                format!(
                    "failed to create the proto PTY console directory '{}'",
                    dir.display()
                )
            })?;
            let input_file = dir.join(PROTO_PTY_INPUT_FILE);
            let output_file = dir.join(PROTO_PTY_OUTPUT_FILE);
            input = Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&input_file)
                    .with_context(|| format!("failed to open '{}'", input_file.display()))?,
            );
            output = Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .create(true)
                    .append(true)
                    .open(&output_file)
                    .with_context(|| format!("failed to open '{}'", output_file.display()))?,
            );
            input_path = input_file;
            output_path = output_file;
        } else {
            input_path = std::path::PathBuf::new();
            output_path = std::path::PathBuf::new();
        }
        tracing::debug!(
            input = %input_path.display(),
            output = %output_path.display(),
            relay = relay_shape,
            "krun_console_builder_add_inout_port: proto PTY begin"
        );
        let builder = setup(
            "krun_console_device_builder",
            self.api.console_device_builder(),
        )?;
        let relay_pair = if relay_shape {
            let (port_in, host_writes) = std::os::unix::net::UnixStream::pair()
                .context("failed to create the console-port input pair")?;
            let (port_out, host_reads) = std::os::unix::net::UnixStream::pair()
                .context("failed to create the console-port output pair")?;
            Some((port_in, host_writes, port_out, host_reads))
        } else {
            None
        };
        match &relay_pair {
            Some((port_in, _, port_out, _)) => setup(
                "krun_console_builder_add_inout_port proto PTY",
                self.api.console_builder_add_inout_port(
                    builder,
                    PROTO_PTY_PORT_NAME,
                    Some(port_in.as_raw_fd()),
                    Some(port_out.as_raw_fd()),
                ),
            )?,
            None => setup(
                "krun_console_builder_add_inout_port proto PTY",
                self.api.console_builder_add_inout_port(
                    builder,
                    PROTO_PTY_PORT_NAME,
                    Some(input.as_ref().expect("file arm input").as_raw_fd()),
                    Some(output.as_ref().expect("file arm output").as_raw_fd()),
                ),
            )?,
        };
        let device = setup(
            "krun_console_builder_build proto PTY",
            self.api.console_builder_build(builder),
        )?;
        add_device(&mut self.api, devices, device)?;
        // The CLI reachability half: the worker owns the port's fds, so it
        // publishes a listener and pumps `client <-> port` for the CLI's attach
        // code. Without a task directory (an unmanaged launch) there is nobody to
        // attach, so the relay is skipped.
        if let Some((_, host_writes, _, host_reads)) = relay_pair
            && let Some(managed) = &config.managed_session
            && let Some(task_dir) = managed.guest_kernel_console_log.parent()
        {
            let socket = crate::runtime::vm::libkrun::proto_pty_relay::socket_path(task_dir);
            crate::runtime::vm::libkrun::proto_pty_relay::spawn(
                File::from(std::os::fd::OwnedFd::from(host_writes)),
                File::from(std::os::fd::OwnedFd::from(host_reads)),
                &socket,
            )
            .with_context(|| {
                format!(
                    "failed to start the console-port relay for '{}'",
                    socket.display()
                )
            })?;
            tracing::debug!(path = %socket.display(), "krun_console_builder_add_inout_port: proto PTY relay ready");
        }
        tracing::debug!("krun_console_builder_add_inout_port: proto PTY complete");
        Ok(())
    }
    /// The console is the guest's window onto its own kernel.
    ///
    /// A managed guest has no user attached, and the kernel reports OOM kills and
    /// panics only on its console, so a managed launch gets the extra leading
    /// console device whose output is a file the supervisor reads when the task
    /// ends (`console=hvc0` therefore lands there). The default console device,
    /// carrying the worker's stdio as `krun-stdin`/`krun-stdout`/`krun-stderr`
    /// ports, follows in both cases.
    fn configure_console(
        &mut self,
        devices: Handle,
        config: &LaunchConfig,
    ) -> Result<Option<File>> {
        let console_log = match &config.managed_session {
            Some(managed) => {
                let console_log =
                    File::create(&managed.guest_kernel_console_log).with_context(|| {
                        format!(
                            "failed to create the managed guest kernel console log '{}'",
                            managed.guest_kernel_console_log.display()
                        )
                    })?;
                tracing::debug!(
                    output = %managed.guest_kernel_console_log.display(),
                    "krun_console_device_builder: managed kernel console begin"
                );
                let builder = setup(
                    "krun_console_device_builder",
                    self.api.console_device_builder(),
                )?;
                setup(
                    "krun_console_builder_add_inout_port",
                    self.api.console_builder_add_inout_port(
                        builder,
                        "",
                        None,
                        Some(console_log.as_raw_fd()),
                    ),
                )?;
                let device = setup(
                    "krun_console_builder_build",
                    self.api.console_builder_build(builder),
                )?;
                add_device(&mut self.api, devices, device)?;
                tracing::debug!("krun_console_device_builder: managed kernel console complete");
                Some(console_log)
            }
            None => None,
        };
        if std::env::var_os("CANG_PROTO_PTY_CONSOLE").is_some() {
            // Arm isolation: two console devices share one process, so the
            // console trace cannot attribute a control payload or a tx head to
            // either of them. A proto arm keeps only the port under test, unless
            // it asks for the default console so the two shapes can be
            // compared from one binary.
            if std::env::var_os("CANG_PROTO_KEEP_DEFAULT_CONSOLE").is_none() {
                tracing::debug!("krun_console_device_builder: default console skipped (proto arm)");
                return Ok(console_log);
            }
        }
        tracing::debug!("krun_console_device_builder: default console begin");
        let builder = setup(
            "krun_console_device_builder",
            self.api.console_device_builder(),
        )?;
        setup(
            "krun_console_builder_add_default_console",
            self.api
                .console_builder_add_default_console(builder, 0, 1, 2),
        )?;
        let device = setup(
            "krun_console_builder_build",
            self.api.console_builder_build(builder),
        )?;
        add_device(&mut self.api, devices, device)?;
        tracing::debug!("krun_console_device_builder: default console complete");
        Ok(console_log)
    }

    /// Build the init config that the guest init blob turns into the guest's
    /// PID 1 and apply it to the overlay and the payload.
    ///
    /// ABI 2 has no `krun_set_exec`/`set_workdir`/`set_rlimits`: the init config
    /// owns the workload's argv, environment, workdir and resource limits, and
    /// DHCP is the init-side replacement for the old net device flag.
    fn configure_init_config(
        &mut self,
        overlay: Handle,
        payload: Handle,
        config: &LaunchConfig,
        host_nofile_hard_limit: libc::rlim_t,
    ) -> Result<()> {
        let mut init = setup("krun_init_config_builder", self.api.init_config_builder())?;
        let mut exec_args = Vec::with_capacity(config.argv.len() + 1);
        exec_args.push(config.exec_path.clone());
        exec_args.extend(config.argv.iter().cloned());
        let mut env = config.env.clone();
        env.extend(config.guest_config_env.iter().cloned());
        // A block-root launch's `/etc` is the image's, so the guest writes the two
        // files that depend on this launch (`/etc/hostname`, `/etc/hosts`) from
        // this value. The fork already reads HOSTNAME to set the kernel hostname.
        let block_root = config
            .disks
            .iter()
            .any(|disk| disk.id == ROOT_IMAGE_DISK_ID);
        if block_root && !config.hostname.is_empty() {
            env.push(("HOSTNAME".to_owned(), config.hostname.clone()));
        }
        tracing::debug!(
            exec_path = %config.exec_path,
            argv_len = config.argv.len(),
            env_len = env.len(),
            workdir = %config.workdir,
            "krun_init_builder_args/env/workdir: begin"
        );
        init = setup(
            "krun_init_builder_args",
            self.api.init_builder_args(init, &exec_args),
        )?;
        init = setup(
            "krun_init_builder_env",
            self.api.init_builder_env(init, &env),
        )?;
        // A block-root launch's `/workspace` arrives as a bind from the rendezvous
        // share after the pivot, not as a directory inside the farm, so the workdir
        // the init config carries is the root. Chdir'ing into a directory that only
        // exists later kills the guest before the payload runs, and creating an
        // empty one would silently look like a workspace with no files in it.
        let root_image = config
            .disks
            .iter()
            .position(|disk| disk.id == ROOT_IMAGE_DISK_ID);
        let workdir = if root_image.is_some() {
            "/"
        } else {
            config.workdir.as_str()
        };
        init = setup(
            "krun_init_builder_workdir",
            self.api.init_builder_workdir(init, workdir),
        )?;
        let guest_nofile_rlimit = guest_nofile_rlimit_entry(host_nofile_hard_limit);
        tracing::debug!(
            host_nofile_hard_limit,
            rlimit = %guest_nofile_rlimit,
            "krun_init_builder_rlimits: begin"
        );
        init = setup(
            "krun_init_builder_rlimits",
            self.api.init_builder_rlimits(init, &[guest_nofile_rlimit]),
        )?;
        if config.network_mode == NetworkMode::Passt {
            // ABI 2's net device ignores the old DHCP flag; the init blob runs the
            // DHCP client when the config asks for it.
            tracing::debug!("krun_init_builder_dhcp: begin");
            init = setup(
                "krun_init_builder_dhcp",
                self.api.init_builder_dhcp(init, true),
            )?;
            tracing::debug!("krun_init_builder_dhcp: complete");
        }
        // A root image attached as a disk becomes the guest's root: the init
        // mounts it read-only as an overlay lower and pivots. The device name is
        // positional (virtio-blk letters follow attachment order), so it is
        // derived from this disk's index rather than probed, and the overlay's
        // tmpfs is a quarter of the guest's RAM, the cap the composition
        // contract fixed.
        if let Some(index) = root_image {
            let device = format!("/dev/vd{}", (b'a' + index as u8) as char);
            let upper_mib = cang_rootfs::plan::upper_mib(config.ram_mib);
            tracing::debug!(
                device = %device,
                upper_mib,
                "krun_init_builder_set_root_disk_remount: begin"
            );
            init = setup(
                "krun_init_builder_set_root_disk_remount",
                self.api
                    .init_builder_root_disk(init, &device, Some("btrfs"), None),
            )?;
            // Every path the guest's own init validates, plus every mount this
            // launch still serves from the host: the overlay carries the launch's
            // contract, and the init binds each one from the rendezvous. The list
            // is the same one cang-guest-init checks
            // (`crates/cang-guest-init/src/guest_init/runtime/cang.rs:24-30`); a
            // target with no directory in the share fails the boot by name rather
            // than leaving an empty mountpoint behind.
            // Only paths this launch actually serves from the host are bound: a
            // `--workspace-disk` launch carries no `/workspace` graft (its tree is
            // the disk, mounted by cang-guest-init), and binding the share's empty
            // `workspace/` over it made the guest see a mounted `/workspace`, so the
            // disk mount was skipped and the task ran on a directory that is deleted
            // with it. The list is therefore a filter over the launch's own mounts,
            // not a fixed set: one entry per graft, and `/workspace` drops out
            // exactly when the launch serves it from a disk.
            let bind_targets = root_bind_targets(&config.mounts);
            init = setup(
                "krun_init_builder_set_root_overlay",
                self.api
                    .init_builder_root_overlay(init, upper_mib, &bind_targets),
            )?;
            tracing::debug!("krun_init_builder_set_root_overlay: complete");
        }
        let init_config = setup("krun_init_builder_build", self.api.init_builder_build(init))?;
        tracing::debug!(init_config, "krun_init_config_apply_in: begin");
        setup(
            "krun_init_config_apply_in",
            self.api.init_config_apply_in(init_config, overlay, payload),
        )?;
        tracing::debug!(init_config, "krun_init_config_apply_in: complete");
        Ok(())
    }

    /// One vsock device carries cang's host channels: TSI port forwards in TSI
    /// mode and every unix-socket port (pulse, waypipe, exec, attach).
    fn configure_vsock(&mut self, devices: Handle, config: &LaunchConfig) -> Result<()> {
        let needs_vsock = config.network_mode == NetworkMode::Tsi
            || config.pulse_bridge.is_some()
            || config.waypipe.is_some()
            || config.exec.is_some()
            || config.managed_session.is_some()
            || config.workspace_relay.is_some();
        if !needs_vsock {
            return Ok(());
        }
        let tsi_features = match config.network_mode {
            NetworkMode::Tsi => CANG_TSI_FLAG_HIJACK_INET,
            NetworkMode::Passt => 0,
        };
        tracing::debug!(
            guest_cid = CANG_VSOCK_GUEST_CID,
            tsi_features,
            "krun_vsock_device_new: begin"
        );
        let vsock = setup(
            "krun_vsock_device_new",
            self.api
                .vsock_device_new(CANG_VSOCK_GUEST_CID, tsi_features),
        )?;
        tracing::debug!(vsock, "krun_vsock_device_new: complete");
        if let Some(pulse_bridge) = &config.pulse_bridge {
            tracing::debug!(
                guest_port = pulse_bridge.guest_port,
                socket = %pulse_bridge.socket.display(),
                "krun_vsock_device_add_unix_port: Pulse bridge begin"
            );
            setup(
                "krun_vsock_device_add_unix_port Pulse bridge",
                self.api.vsock_device_add_unix_port(
                    vsock,
                    pulse_bridge.guest_port,
                    &pulse_bridge.socket,
                    false,
                ),
            )?;
            tracing::debug!("krun_vsock_device_add_unix_port: Pulse bridge registered");
        }
        if let Some(waypipe) = &config.waypipe {
            tracing::debug!(
                guest_port = waypipe.guest_port,
                socket = %waypipe.socket.display(),
                "krun_vsock_device_add_unix_port: Waypipe begin"
            );
            setup(
                "krun_vsock_device_add_unix_port Waypipe",
                self.api.vsock_device_add_unix_port(
                    vsock,
                    waypipe.guest_port,
                    &waypipe.socket,
                    false,
                ),
            )?;
            tracing::debug!("krun_vsock_device_add_unix_port: Waypipe registered");
        }
        if let Some(exec) = &config.exec {
            tracing::debug!(
                guest_port = exec.guest_port,
                socket = %exec.socket.display(),
                "krun_vsock_device_add_unix_port: exec begin"
            );
            setup(
                "krun_vsock_device_add_unix_port exec",
                self.api
                    .vsock_device_add_unix_port(vsock, exec.guest_port, &exec.socket, true),
            )?;
            tracing::debug!("krun_vsock_device_add_unix_port: exec registered");
        }
        if let Some(managed) = &config.managed_session {
            tracing::debug!(
                guest_port = managed.guest_port,
                socket = %managed.attach_socket.display(),
                "krun_vsock_device_add_unix_port: managed attach begin"
            );
            setup(
                "krun_vsock_device_add_unix_port",
                self.api.vsock_device_add_unix_port(
                    vsock,
                    managed.guest_port,
                    &managed.attach_socket,
                    true,
                ),
            )?;
            tracing::debug!("krun_vsock_device_add_unix_port: managed attach registered");
        }
        if let Some(relay) = &config.workspace_relay {
            // The workspace relay listens in the guest and the host connects in,
            // exactly like `cang exec`: `listen = true` is the reverse-share
            // direction (note 61 §2).
            tracing::debug!(
                guest_port = relay.guest_port,
                socket = %relay.socket.display(),
                "krun_vsock_device_add_unix_port: workspace relay begin"
            );
            setup(
                "krun_vsock_device_add_unix_port workspace relay",
                self.api
                    .vsock_device_add_unix_port(vsock, relay.guest_port, &relay.socket, true),
            )?;
            tracing::debug!("krun_vsock_device_add_unix_port: workspace relay registered");
            // The socket has to end up owned by the host user for its pump to
            // connect; the identities the other worker-created sockets already
            // carry are that user, and the worker (which created this one) is
            // the only identity that can `chown` it.
            let host_owner = config
                .managed_session
                .as_ref()
                .map(|managed| (managed.attach_socket_uid, managed.attach_socket_gid))
                .or_else(|| {
                    config
                        .exec
                        .as_ref()
                        .map(|exec| (exec.socket_uid, exec.socket_gid))
                });
            match host_owner {
                Some((uid, gid)) => hand_relay_socket_to_host(relay, uid, gid),
                None => tracing::warn!(
                    socket = %relay.socket.display(),
                    "no managed or exec socket identity to hand the workspace relay socket to"
                ),
            }
        }
        if config.network_mode == NetworkMode::Tsi && !config.publish.is_empty() {
            let forwards =
                tsi_port_forwards(&config.publish).context("libkrun TSI publish setup failed")?;
            tracing::debug!(ports = ?forwards, "krun_vsock_device_add_port_forward: begin");
            for mapping in forwards {
                setup(
                    "krun_vsock_device_add_port_forward",
                    self.api.vsock_device_add_port_forward(vsock, &mapping),
                )?;
            }
            tracing::debug!("krun_vsock_device_add_port_forward: complete");
        }
        // ABI 2's device manager takes ownership of the device, so every port has
        // to be registered on it first.
        add_device(&mut self.api, devices, vsock)?;
        Ok(())
    }

    /// Attach the virtio-rtc, so the guest has a real time clock and not just
    /// kvmclock.
    ///
    /// libkrun's device is its own port of rust-vmm's `vhost-device-rtc`, run
    /// in-process: the guest sees `/dev/rtc0` (UTC, with `wakealarm`) and
    /// `/dev/ptp0` (UTC, TAI and monotonic), and the guest kernel sets its
    /// system clock from it at boot. It is unconditional, so it is also the
    /// launch's hardware contract: the pinned kernel has the driver
    /// (`CONFIG_VIRTIO_RTC`/`_PTP`/`_CLASS`), and the worker's seccomp
    /// allowlist names the `timerfd`/`clock_getres` syscalls the device uses.
    ///
    /// Attached before the balloon, which has to stay the last device (see
    /// `configure_balloon`): appending a device after it would move the balloon's
    /// MMIO slot, and the boot contract depends on the order the devices were
    /// registered in.
    fn configure_rtc(&mut self, devices: Handle) -> Result<()> {
        tracing::debug!("krun_rtc_device_new: begin");
        let device = setup("krun_rtc_device_new", self.api.rtc_device_new())?;
        add_device(&mut self.api, devices, device)?;
        tracing::debug!(device, "krun_rtc_device_new: complete");
        Ok(())
    }

    /// Attach the virtio-balloon so the host can reclaim guest memory the guest
    /// has finished with.
    ///
    /// This does not make `ram_mib` growable: libkrun implements only the
    /// balloon's free-page-reporting queue, and the inflate/deflate queues it
    /// would need are stubs, as is the guest kernel's virtio-mem. What it does
    /// buy is that the VMM `madvise`s the guest RAM mapping where the guest
    /// reported freed pages, instead of holding every page the guest has ever
    /// touched until the VM exits.
    ///
    /// It is attached last on purpose: the MMIO device manager numbers devices
    /// (and their IRQs) in registration order, and the guest's boot contract
    /// already depends on that order - `console=hvc0` and the tagged root
    /// filesystem. Appending the balloon leaves those indices where they are.
    fn configure_balloon(&mut self, devices: Handle) -> Result<()> {
        tracing::debug!("krun_balloon_device_new: begin");
        let device = setup("krun_balloon_device_new", self.api.balloon_device_new())?;
        add_device(&mut self.api, devices, device)?;
        tracing::debug!(device, "krun_balloon_device_new: complete");
        Ok(())
    }

    fn configure_network(&mut self, devices: Handle, config: &LaunchConfig) -> Result<()> {
        if config.network_mode != NetworkMode::Passt {
            return Ok(());
        }
        let passt_fd = config
            .passt_fd
            .ok_or_else(|| anyhow!("libkrun passt setup requires a prepared passt socket fd"))?;
        tracing::debug!(fd = passt_fd, "krun_net_device_new_unixstream_fd: begin");
        let device = setup(
            "krun_net_device_new_unixstream_fd",
            self.api.net_device_new_unixstream_fd(
                CANG_NET_DEVICE_ID,
                passt_fd,
                CANG_PASST_MAC,
                CANG_LIBKRUN_COMPAT_NET_FEATURES,
                0,
            ),
        )?;
        add_device(&mut self.api, devices, device)?;
        tracing::debug!(device, "krun_net_device_new_unixstream_fd: complete");
        Ok(())
    }
}

/// Hand the relay's acceptor socket to the host user.
///
/// libkrun's muxer creates it from this process, which is the mapped worker
/// identity (`165536` on this host), mode `0755` - and a `connect(2)` on a Unix
/// socket needs *write* permission, so the unprivileged `cang` process and its
/// pump would get `EACCES` forever. `managed_ready` already repairs the attach
/// and exec sockets the same way, from inside the worker's namespace, because
/// only the creating identity can `chown` one.
///
/// The pump retries its connect until it is allowed, so a socket that appears a
/// moment after this call is still served; the deadline only bounds the thread.
fn hand_relay_socket_to_host(
    relay: &crate::runtime::launch::config::WorkspaceRelayConfig,
    uid: u32,
    gid: u32,
) {
    const OWNER_FIX_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);
    const POLL: std::time::Duration = std::time::Duration::from_millis(20);
    let path = relay.socket.clone();
    std::thread::Builder::new()
        .name("cang-workspace-relay-socket-owner".to_owned())
        .spawn(move || {
            let started = std::time::Instant::now();
            while started.elapsed() < OWNER_FIX_DEADLINE {
                if path.exists() {
                    let mut owned = false;
                    for (what, rc) in [
                        ("chown", unsafe {
                            libc::chown(
                                c_path_launcher(&path).as_ptr(),
                                uid as libc::uid_t,
                                gid as libc::gid_t,
                            )
                        }),
                        ("chmod", unsafe {
                            libc::chmod(c_path_launcher(&path).as_ptr(), 0o600)
                        }),
                    ] {
                        if rc != 0 {
                            tracing::warn!(
                                socket = %path.display(),
                                operation = what,
                                error = %std::io::Error::last_os_error(),
                                "workspace relay socket owner repair failed"
                            );
                        } else {
                            owned = true;
                        }
                    }
                    if owned {
                        tracing::debug!(
                            socket = %path.display(),
                            uid,
                            gid,
                            "workspace relay socket handed to the host user"
                        );
                        return;
                    }
                }
                std::thread::sleep(POLL);
            }
            tracing::warn!(
                socket = %path.display(),
                "the workspace relay socket never appeared for owner repair"
            );
        })
        .ok();
}

/// A NUL-terminated copy of `path` for the libc calls above.
fn c_path_launcher(path: &std::path::Path) -> std::ffi::CString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap_or_default()
}

/// The paths libkrun's init binds from the rendezvous share when it composes the
/// root overlay: this launch's own grafts, filtered to the ones cang's guest init
/// validates, and nothing it does not serve.
///
/// `/workspace` is the entry that matters. A `--workspace-disk` launch carries no
/// `/workspace` graft - the tree is the disk, mounted by cang-guest-init - and
/// binding the share's empty `workspace/` over it made the guest see a mounted
/// `/workspace`, so `ensure_ready` skipped the disk mount and the task ran in a
/// directory that is deleted with it. The list is therefore a filter over the
/// launch's mounts rather than a fixed set - the rule itself is
/// [`cang_rootfs::plan::root_bind_targets`], which the guest's own init and this
/// adapter both have to agree with, so it is stated once, over mount targets,
/// and this turns the launch's mounts into targets.
///
/// A mount whose target is *inside the rendezvous share* is dropped here first: it
/// is a directory the guest reads through the share (the writable `/nix` upper, for
/// the launches that reach it this way), not a path to bind into the composed root.
/// Binding it would create a second mountpoint for a directory the guest already
/// has, on the root overlay's tmpfs.
pub(super) fn root_bind_targets(mounts: &[BindMount]) -> Vec<&str> {
    let targets: Vec<&str> = mounts
        .iter()
        .map(|mount| mount.target.as_str())
        .filter(|target| share_relative_target(target).is_none())
        .collect();
    cang_rootfs::plan::root_bind_targets(&targets)
}
fn setup<T>(name: &str, result: Result<T>) -> Result<T> {
    result.with_context(|| format!("libkrun setup failed: {name}"))
}

fn add_device(api: &mut impl LibkrunApi, devices: Handle, device: Handle) -> Result<()> {
    setup(
        "krun_mmio_device_manager_add",
        api.mmio_device_manager_add(devices, device),
    )
}

fn emit_audit_start_marker_for_launch(config: &LaunchConfig) -> Result<()> {
    if !matches!(config.seccomp, SeccompMode::Audit(_)) {
        return Ok(());
    }

    #[cfg(test)]
    {
        let hook_result = AUDIT_START_MARKER_HOOK.with(|slot| {
            let mut hook = slot.borrow_mut();
            hook.as_mut().map(|hook| hook())
        });
        if let Some(result) = hook_result {
            return result;
        }
    }

    seccomp::emit_audit_start_marker()
}

pub(in crate::runtime::vm::libkrun) fn guest_nofile_rlimit_entry(
    host_nofile_hard_limit: libc::rlim_t,
) -> String {
    // libkrun expects Linux resource numeric IDs in RESOURCE=RLIM_CUR:RLIM_MAX form.
    format!(
        "{}={}:{}",
        libc::RLIMIT_NOFILE,
        host_nofile_hard_limit,
        host_nofile_hard_limit
    )
}

#[test]
fn no_flush_precedence_is_flag_then_env_then_default() {
    assert_eq!(resolve_no_flush(None, None), CANG_VIRTIOFS_NO_FLUSH);
    assert!(!resolve_no_flush(None, Some("0")));
    assert!(resolve_no_flush(None, Some("1")));
    // An unparseable environment value keeps the default rather than guessing.
    assert_eq!(
        resolve_no_flush(None, Some("yes-please")),
        CANG_VIRTIOFS_NO_FLUSH
    );
    // The flag wins over the environment in both directions.
    assert!(!resolve_no_flush(Some(false), Some("1")));
    assert!(resolve_no_flush(Some(true), Some("0")));
}

#[test]
fn cache_symlinks_precedence_is_flag_then_env_then_default() {
    assert_eq!(
        resolve_cache_symlinks(None, None),
        CANG_VIRTIOFS_CACHE_SYMLINKS
    );
    assert!(!resolve_cache_symlinks(None, Some("0")));
    assert!(resolve_cache_symlinks(None, Some("1")));
    // An unparseable environment value keeps the default rather than guessing.
    assert_eq!(
        resolve_cache_symlinks(None, Some("yes-please")),
        CANG_VIRTIOFS_CACHE_SYMLINKS
    );
    // The flag wins over the environment in both directions.
    assert!(!resolve_cache_symlinks(Some(false), Some("1")));
    assert!(resolve_cache_symlinks(Some(true), Some("0")));
}

#[test]
fn negative_entry_lifetime_is_flag_then_env_then_default() {
    assert_eq!(
        resolve_negative_entry_millis(None, None),
        Some(CANG_VIRTIOFS_NEGATIVE_ENTRY_TIMEOUT_MILLIS)
    );
    assert_eq!(
        resolve_negative_entry_millis(None, Some("1000")),
        Some(1000)
    );
    assert_eq!(resolve_negative_entry_millis(None, Some("0")), Some(0));
    assert_eq!(
        resolve_negative_entry_millis(None, Some("soon")),
        Some(CANG_VIRTIOFS_NEGATIVE_ENTRY_TIMEOUT_MILLIS)
    );
    assert_eq!(
        resolve_negative_entry_millis(Some(500), Some("1000")),
        Some(500)
    );
    // `0` is the switch that turns the cacheable reply off, so the timeout is
    // absent rather than zero-length.
    assert_eq!(
        resolve_negative_entry_millis(Some(0), None).map(|millis| millis > 0),
        Some(false)
    );
}

#[test]
fn zero_message_open_precedence_is_flag_then_env_then_default() {
    // No flag, no override: cang's default (on).
    assert_eq!(
        resolve_zero_message_open(None, None),
        CANG_VIRTIOFS_ZERO_MESSAGE_OPEN
    );
    // The environment is what makes a one-binary A/B possible.
    assert!(!resolve_zero_message_open(None, Some("0")));
    assert!(resolve_zero_message_open(None, Some("1")));
    // An unparseable value does not silently pick an arm.
    assert_eq!(
        resolve_zero_message_open(None, Some("yes-please")),
        CANG_VIRTIOFS_ZERO_MESSAGE_OPEN
    );
    // The CLI option is an instruction for this launch and wins both ways.
    assert!(!resolve_zero_message_open(Some(false), None));
    assert!(!resolve_zero_message_open(Some(false), Some("1")));
    // An explicit on beats an environment that says off.
    assert!(resolve_zero_message_open(Some(true), Some("0")));
}
