//! The seam the launcher drives.
//!
//! ABI 2 replaced libkrun's flat `krun_set_*` configuration calls with an object
//! model: the caller builds a payload, a filesystem overlay, an init config and
//! a device manager, then hands them to a VMM builder. `Handle` is an opaque
//! handle allocated by the implementation: [`crate::LinkedLibkrunApi`] in
//! production, the recording fake in the launcher's tests.
//!
//! Methods that consume-and-return an object (libkrun's builder pattern)
//! **return the handle to keep using**: the implementation owns the object and
//! may hand back a different handle, so the caller must never assume the input
//! handle is still live.

use anyhow::Result;
use std::path::Path;

/// Opaque libkrun object handle.
pub type Handle = usize;

/// Balloon device status returned by [`BalloonControl::status`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BalloonControlStatus {
    pub target_pages: u32,
    pub actual_pages: u32,
    pub outstanding_pages: u64,
    pub acked_features: u64,
    pub generation: u64,
    pub config_generation: u32,
    /// True while the fork device is activated and owns its queues.
    pub active: bool,
    pub eligible: bool,
    pub eligible_bytes: u64,
    pub error: Option<String>,
    pub inflate_completed: u64,
    pub deflate_completed: u64,
    pub migration_pages: u64,
    pub discard_failures: u64,
    pub protocol_errors: u64,
}

/// Cloneable, thread-safe balloon control usable while the VMM runs.
pub struct BalloonClearReturn {
    pub epoch: u64,
    pub ambiguous: bool,
    pub pages: Vec<u32>,
}

pub trait BalloonControl: Send + Sync {
    fn set_target_pages(&self, pages: u32) -> Result<()>;
    fn status(&self) -> Result<BalloonControlStatus>;
    fn last_clear_return(&self) -> Result<BalloonClearReturn>;
}

pub type SharedBalloonControl = std::sync::Arc<dyn BalloonControl>;

pub trait LibkrunApi {
    /// `krun_init_log`: host log target (stderr), level, style, options.
    fn init_log(&mut self, level: u32) -> Result<()>;
    /// `krun_check_nested_virt`: diagnostic only, never a gate.
    fn check_nested_virt(&mut self) -> Result<bool>;

    // Payload (the krunfw kernel the guest boots).
    fn payload_load_krunfw(&mut self) -> Result<Handle>;
    fn payload_append_cmdline(&mut self, payload: Handle, fragment: &str) -> Result<()>;

    // Init injection: the guest init blob and its config go into the overlay and
    // `init=` is appended to the payload's kernel command line.
    fn fs_overlay_new(&mut self) -> Result<Handle>;
    fn init_config_builder(&mut self) -> Result<Handle>;
    fn init_builder_args(&mut self, builder: Handle, args: &[String]) -> Result<Handle>;
    fn init_builder_env(&mut self, builder: Handle, env: &[(String, String)]) -> Result<Handle>;
    fn init_builder_workdir(&mut self, builder: Handle, workdir: &str) -> Result<Handle>;
    fn init_builder_rlimits(&mut self, builder: Handle, rlimits: &[String]) -> Result<Handle>;
    fn init_builder_dhcp(&mut self, builder: Handle, enable: bool) -> Result<Handle>;
    /// `krun_init_builder_set_root_disk_remount`: the guest mounts `device` and
    /// pivots its root into it after the init config is read.
    fn init_builder_root_disk(
        &mut self,
        builder: Handle,
        device: &str,
        fstype: Option<&str>,
        options: Option<&str>,
    ) -> Result<Handle>;
    /// Compose the block root as an overlay: the device set by
    /// `krun_init_builder_set_root_disk_remount` becomes a read-only lower and a
    /// tmpfs of `upper_mib` mebibytes carries the writable upper and work
    /// directories. Must follow the root-disk call, which clears the same prefix.
    fn init_builder_root_overlay(
        &mut self,
        builder: Handle,
        upper_mib: u64,
        bind_targets: &[&str],
    ) -> Result<Handle>;
    fn init_builder_build(&mut self, builder: Handle) -> Result<Handle>;
    fn init_config_apply_in(
        &mut self,
        config: Handle,
        overlay: Handle,
        payload: Handle,
    ) -> Result<()>;

    // Devices.
    fn mmio_device_manager_new(&mut self) -> Result<Handle>;
    fn mmio_device_manager_add(&mut self, devices: Handle, device: Handle) -> Result<()>;
    fn fs_device_new(&mut self, tag: &str, host_path: &Path, read_only: bool) -> Result<Handle>;
    fn fs_device_set_overlay(&mut self, device: Handle, overlay: Handle) -> Result<()>;
    fn fs_device_set_worker_threads(&mut self, device: Handle, threads: usize) -> Result<()>;
    fn fs_device_set_zero_message_open(&mut self, device: Handle, enabled: bool) -> Result<()>;
    fn fs_device_set_no_flush(&mut self, device: Handle, enabled: bool) -> Result<()>;
    fn fs_device_set_cache_symlinks(&mut self, device: Handle, enabled: bool) -> Result<()>;
    fn fs_device_set_negative_entry(
        &mut self,
        device: Handle,
        enabled: bool,
        timeout_millis: u64,
    ) -> Result<()>;
    fn fs_device_set_opcode_stats(&mut self, device: Handle, enabled: bool) -> Result<()>;
    fn block_device_new(&mut self, id: &str, path: &Path, read_only: bool) -> Result<Handle>;
    fn block_device_set_direct_io(&mut self, device: Handle, direct_io: bool) -> Result<()>;
    fn net_device_new_unixstream_fd(
        &mut self,
        id: &str,
        fd: i32,
        mac: [u8; 6],
        features: u32,
        flags: u32,
    ) -> Result<Handle>;
    fn vsock_device_new(&mut self, cid: u64, tsi_features: u32) -> Result<Handle>;
    fn vsock_device_add_unix_port(
        &mut self,
        device: Handle,
        port: u32,
        path: &Path,
        listen: bool,
    ) -> Result<()>;
    fn vsock_device_add_port_forward(&mut self, device: Handle, mapping: &str) -> Result<()>;
    fn console_device_builder(&mut self) -> Result<Handle>;
    fn console_builder_add_default_console(
        &mut self,
        builder: Handle,
        input_fd: i32,
        output_fd: i32,
        err_fd: i32,
    ) -> Result<()>;
    fn console_builder_add_inout_port(
        &mut self,
        builder: Handle,
        name: &str,
        input_fd: Option<i32>,
        output_fd: Option<i32>,
    ) -> Result<()>;
    fn console_builder_build(&mut self, builder: Handle) -> Result<Handle>;
    /// `VhostUserDevice::new`: a virtio device whose backend is a separate
    /// process speaking the vhost-user protocol over `socket`.
    ///
    /// `device_type` is the bare virtio ID (3 = console). `num_queues = 0` asks
    /// the backend through the MQ protocol; an empty `queue_sizes` takes
    /// libkrun's default of 256 per queue. cang passes both explicitly so the
    /// two halves agree without negotiating.
    fn vhost_user_device_new(
        &mut self,
        device_type: u32,
        socket: &Path,
        name: &str,
        num_queues: u16,
        queue_sizes: &[u16],
    ) -> Result<Handle>;
    /// `krun_gpu_device_new` plus the zero-copy SHM request.
    ///
    /// `zero_copy_shm` is cang's `--zero-copy-shm`: it asks libkrun for the
    /// udmabuf fast path. libkrun probes `/dev/udmabuf` itself and, when the
    /// probe fails, keeps the copy path (no feature bits, no file-backed guest
    /// RAM) rather than failing the launch.
    fn gpu_device_new(
        &mut self,
        virgl_flags: u32,
        shm_size: u64,
        render_server_fd: i32,
        zero_copy_shm: bool,
    ) -> Result<Handle>;
    /// `krun_balloon_device_new`: virtio-balloon. libkrun implements only the
    /// free-page-reporting queue, so this lets the guest hand freed pages back
    /// to the host; it never changes the VM's configured RAM size.
    fn balloon_device_new(&mut self) -> Result<Handle>;
    /// `BalloonDevice::control`: a cloneable, thread-safe balloon control handle
    /// usable while `vmm_run` blocks. Does not consume the device handle.
    fn balloon_device_control(&mut self, _device: Handle) -> Result<SharedBalloonControl> {
        Err(anyhow::Error::msg(
            "balloon control is not supported by this backend",
        ))
    }

    /// `krun_rtc_device_new`: virtio-rtc, attached on every launch.
    ///
    /// The device offers the guest the host's UTC (`CLOCK_REALTIME`, with an
    /// alarm), TAI and monotonic clocks; the guest's pinned kernel has the
    /// driver (`CONFIG_VIRTIO_RTC`/`_PTP`/`_CLASS`), so the clocks appear as
    /// `/dev/rtc0` (alarm-capable) and `/dev/ptp0`. It replaces a legacy RTC
    /// rather than joining one, which matters only on an aarch64/riscv64 host:
    /// an x86 microVM has no CMOS RTC to begin with, so the guest's wall clock
    /// otherwise comes from kvmclock alone, anchored at boot.
    ///
    /// This is libkrun's own port of rust-vmm's `vhost-device-rtc`, running
    /// in-process: no backend daemon, no vhost-user feature, and therefore no
    /// file-backed guest RAM. It creates a `timerfd` and asks `clock_getres`
    /// for each clock, so the VM worker's seccomp allowlist has to name
    /// `timerfd_create`, `timerfd_settime` and `clock_getres`.
    fn rtc_device_new(&mut self) -> Result<Handle>;

    // VMM builder and run.
    fn vmm_builder_new(&mut self) -> Result<Handle>;
    fn vmm_builder_vcpus(&mut self, builder: Handle, vcpus: u8) -> Result<Handle>;
    fn vmm_builder_ram_mib(&mut self, builder: Handle, ram_mib: u32) -> Result<Handle>;
    fn vmm_builder_nested_virt(&mut self, builder: Handle, enabled: bool) -> Result<Handle>;
    /// `krun_vmm_builder_transparent_huge_pages`: advise `MADV_HUGEPAGE` on every
    /// guest memory region, so a host with THP set to `madvise` backs guest RAM
    /// with 2 MiB pages. Upstream fails the build when the host kernel has no THP
    /// support at all; with THP set to `never` the advice is ignored.
    fn vmm_builder_transparent_huge_pages(
        &mut self,
        builder: Handle,
        enabled: bool,
    ) -> Result<Handle>;
    fn vmm_builder_payload(&mut self, builder: Handle, payload: Handle) -> Result<Handle>;
    fn vmm_builder_devices(&mut self, builder: Handle, devices: Handle) -> Result<Handle>;
    /// Release a builder that was never consumed by `vmm_builder_build`.
    fn vmm_builder_destroy(&mut self, builder: Handle) -> Result<()>;
    fn vmm_builder_build(&mut self, builder: Handle) -> Result<Handle>;
    /// `krun_vmm_run`: never returns while the guest is alive; a return means the
    /// VMM event loop stopped, so it is always an error for the launcher.
    fn vmm_run(&mut self, vmm: Handle) -> Result<()>;
    /// Opt-in launch profiler: TSV rows of `<label>\t<duration_nanos>`.
    fn set_profile_path(&mut self, builder: Handle, profile_path: &Path) -> Result<Handle>;
}
