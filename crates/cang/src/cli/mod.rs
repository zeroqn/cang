use clap::{ArgAction, Parser, Subcommand, ValueEnum};
use std::ffi::OsString;
use std::path::PathBuf;

use crate::logging::{LogLevel, LogSettings};
use crate::runtime::landlock::LandlockMode;
use crate::runtime::launch::config::{
    AllocatorMode, BalloonMode, GuestPermissions, NetworkMode, PulseServer,
};
use crate::runtime::seccomp::{AuditMode, SeccompCommand, SeccompMode};
use crate::runtime::vm::gpu::GpuMode;
use crate::task_rootfs::TaskRootfsBackend;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VolumeSpec {
    pub(crate) source: PathBuf,
    pub(crate) target: String,
    pub(crate) read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContainerStoreBackend {
    RawDisk,
}

impl ContainerStoreBackend {
    pub(crate) const DEFAULT: Self = Self::RawDisk;

    pub(crate) fn parse_config_value(value: &str) -> Result<Self, String> {
        match value {
            "raw-disk" => Ok(Self::RawDisk),
            _ => Err("allowed value is raw-disk".to_owned()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum CliAllocatorMode {
    Mimalloc,
    Hardened,
    Glibc,
}

impl From<CliAllocatorMode> for AllocatorMode {
    fn from(value: CliAllocatorMode) -> Self {
        match value {
            CliAllocatorMode::Mimalloc => Self::Mimalloc,
            CliAllocatorMode::Hardened => Self::Hardened,
            CliAllocatorMode::Glibc => Self::Glibc,
        }
    }
}

/// The command a workspace server runs in its guest: it must outlive every host
/// tooling call, and it is the only thing controlling the VM's lifetime.
pub(crate) const WORKSPACE_SERVER_COMMAND: [&str; 2] = ["sleep", "infinity"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CliGpu {
    pub(crate) mode: GpuMode,
    pub(crate) shm_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PtyMode {
    Normalized,
    RawPassthrough,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PtyOptions {
    pub(crate) mode: PtyMode,
    pub(crate) trace: bool,
    pub(crate) suppress_focus_input: bool,
    pub(crate) focus_report_guard: bool,
}

impl PtyOptions {
    pub(crate) const DEFAULT: Self = Self {
        mode: PtyMode::Normalized,
        trace: false,
        suppress_focus_input: false,
        focus_report_guard: true,
    };
}

#[derive(Debug, Clone, Parser, PartialEq, Eq)]
#[command(
    name = "cang",
    version,
    about = "Launch a direct-libkrun microvm shell with the current directory mounted at /workspace",
    after_help = "Examples:\n  cang\n  cang --mem 8\n  cang --alloc glibc\n  cang --rootfs-backend btrfs-snapshot\n  cang --rootfs-backend fuse-overlay\n  cang --container-store raw-disk\n  cang --guest-init ./cang-guest-init\n  cang --profile\n  cang --root\n  cang --image ghcr.io/example/cang:dev\n  CANG_IMAGE=ghcr.io/example/cang:dev cang\n  cang /tmp/work.raw\n  cang ../work.raw -- bash -lc 'echo ok'\n  cang -- bash -lc 'echo ok'\n  cang decode-launch-conf .cang/.../launch.conf
  cang --daemon
  cang --landlock=all -- bash -lc 'echo ok'
  cang --landlock=best-effort -- bash -lc 'echo ok'
  cang --seccomp=off -- bash -lc 'echo ok'
  cang images list
  cang images import ./image.tar.gz --name localhost/cang:dev
  cang images list
  cang images sync ghcr.io/example/cang:dev
  cang images sync sha256:ba5a514
  cang images remove --dry-run sha256:feedfacecafe
  cang images remove sha256:feedfacecafe
  cang images remove ghcr.io/example/cang:dev
  cang unshare -- rm -rf ./work
  cang unshare -- chown -R 0:0 ./work
  cang unshare -- cang disk resize --workspace-disk ./work 100G
  cang disk resize --workspace-disk work.raw 96G
  cang disk resize --containers 128G
  cang disk reset --containers --force
  cang disk trim --workspace-disk work.raw --dry-run
  cang ps
  cang attach <task-id-or-handle-selector>
  cang attach --force <task-id-or-handle-selector>
  cang a <task-id-or-handle-selector>
  cang kill <task-id-or-handle-selector>
  cang seccomp synthesize --input trace.jsonl --output policy.json"
)]
pub(crate) struct Cli {
    #[arg(
        long,
        env = "CANG_IMAGE",
        conflicts_with = "pull_latest",
        help = "Container image to run",
        long_help = "Container image to run. If omitted, cang prefers localhost/cang:latest and can fall back to ghcr.io/zeroqn/cang:latest in a future image-ingestion slice. Can also be set with CANG_IMAGE."
    )]
    image: Option<String>,

    #[arg(
        long,
        conflicts_with = "image",
        help = "Refresh and use ghcr.io/zeroqn/cang:latest for this run",
        long_help = "Refresh and use ghcr.io/zeroqn/cang:latest for this run when --image is not set. The refresh pulls through cang's own image source into its shared image store."
    )]
    pull_latest: bool,

    #[arg(
        long,
        help = "Enable cang debug logging",
        long_help = "Compatibility flag for cang debug logging. Equivalent to --log-level debug when --log-level/CANG_LOG_LEVEL is not set."
    )]
    debug: bool,

    #[arg(
        long = "log-level",
        env = "CANG_LOG_LEVEL",
        value_enum,
        value_name = "LEVEL",
        help = "Set cang/libkrun diagnostic log level",
        long_help = "Set cang and helper diagnostic log level. Allowed values are off, error, warn, info, debug, and trace. CLI --log-level overrides CANG_LOG_LEVEL; --debug remains a compatibility alias for debug when neither is set."
    )]
    log_level: Option<LogLevel>,

    #[arg(
        long,
        help = "Enable cang component timing collection",
        long_help = "Enable cang component timing collection. Timing reports are emitted to stderr when profiling is requested, so normal command stdout remains reserved for command output."
    )]
    profile: bool,

    #[arg(
        long,
        help = "Enter the task shell as root",
        long_help = "Enter the task shell as root instead of dropping to the host/dev identity. By default, cang drops privileges for the interactive shell."
    )]
    root: bool,

    #[arg(
        long,
        help = "Start the managed task through this TTY, then detach after initial output becomes idle",
        long_help = "Start the managed task through the launching terminal, wait for the guest PTY target to emit initial output and become briefly idle, then detach while leaving the task running for cang attach. This requires a TTY because terminal initialization queries must be answered by the real terminal."
    )]
    daemon: bool,

    #[arg(
        long = "pty",
        value_name = "[MODE,][trace][,no-focus-input][,focus-report-guard]",
        value_parser = parse_pty_arg,
        help = "Configure managed PTY diagnostics for this launched task",
        long_help = "Configure managed PTY diagnostics for this launched task. Allowed mode values are normalize and raw; omit the mode to use normalize with modifier-only forms such as trace, no-focus-input, or focus-report-guard. Add trace to enable cang-terminal.trace; add no-focus-input to suppress all host terminal focus reports (ESC[I and ESC[O). The bounded focus-report guard is enabled by default and suppresses exact focus reports only for a short window after the guest enables or reasserts focus reporting (ESC[?1004h); add focus-report-guard only for explicitness. The default is normalize with tracing disabled and bounded focus-report guarding enabled. The trace token writes cang-terminal.trace in the host current working directory for the new launch; guest-init writes the same workspace file through /workspace/cang-terminal.trace. Raw, trace, no-focus-input, and focus-report-guard are independent diagnostics."
    )]
    pty: Option<PtyOptions>,

    #[arg(
        long = "seccomp",
        value_name = "MODE[:POLICY]:PATH",
        value_parser = parse_seccomp_arg,
        help = "Configure host-side cang seccomp mode for this run",
        long_help = "Configure host-side cang seccomp mode for this run. Allowed values are off, audit:TRACE_JSONL, trace:TRACE_JSONL, audit:POLICY_JSON:MISSING_TRACE_JSONL, trace:POLICY_JSON:MISSING_TRACE_JSONL, audit-default:MISSING_TRACE_JSONL, trace-default:MISSING_TRACE_JSONL, and enforce:POLICY_JSON. If omitted for a normal task launch, cang enforces the packaged default policy at $out/share/cang/seccomp/default.json and fails closed if that policy cannot be loaded; pass --seccomp=off to opt out. Audit mode uses strace/ptrace on the VM worker only to write a tracer-owned record file; gap audit records syscalls missing from the baseline policy by syscall name; audit-default and trace-default use the packaged default policy as the baseline and fail closed if it cannot be loaded; enforce mode applies a seccompiler JSON policy in the VM worker immediately before the VMM is built."
    )]
    seccomp: Option<SeccompMode>,
    #[arg(
        long = "landlock",
        value_enum,
        value_name = "MODE",
        help = "Configure host-side cang Landlock mode for this run",
        long_help = "Configure host-side cang Landlock mode for this run. Allowed values are all, relax, best-effort, and off. If omitted for a normal task launch, cang uses relax: filesystem, device ioctl, IPC scope, and audit-flag Landlock coverage remain fail-closed, but TCP BindTcp is not handled so guest-local listeners can bind without publishing a host port. all preserves the stricter BindTcp policy and allows only simple TCP --publish-derived host ports. best-effort uses the relax policy shape but applies the supported subset and reports degraded coverage when the current kernel lacks target Landlock features. off disables this host VM-worker Landlock layer. Landlock is applied to the VM worker before seccomp and before the VMM is built; it does not confine the guest kernel, guest Podman, or helper/network-manager/passt processes started before the VM worker."
    )]
    landlock: Option<LandlockMode>,

    #[arg(
        long = "new-perms",
        value_name = "PERMISSION[,PERMISSION...]",
        value_parser = parse_permissions_arg,
        help = "Grant additional optional permissions inside the guest VM",
        long_help = "Grant comma-separated additional permissions inside the guest VM. Allowed values are io-uring, net-admin, net-raw, bpf, perf, and sys-admin. io-uring and perf relax their existing guest kernel policies; net-admin authorizes CAP_NET_ADMIN, net-raw authorizes CAP_NET_RAW, bpf authorizes CAP_BPF, and sys-admin authorizes CAP_SYS_ADMIN for commands launched through cang-granted. No optional permission is enabled by default."
    )]
    new_perms: Option<GuestPermissions>,

    #[arg(
        long = "alloc",
        value_enum,
        value_name = "ALLOCATOR",
        default_value = "mimalloc",
        help = "Select the allocator for Nix-linked dynamic binaries",
        long_help = "Select the allocator for Nix-linked dynamic binaries. Allowed values are mimalloc, hardened, and glibc. mimalloc is the default; hardened selects GrapheneOS hardened_malloc; glibc disables /etc/ld-nix.so.preload so binaries use the standard glibc allocator. Foreign/FHS, static, and musl binaries are unchanged."
    )]
    alloc: CliAllocatorMode,

    #[arg(
        long = "rootfs-backend",
        value_name = "BACKEND",
        value_parser = parse_rootfs_backend_arg,
        help = "Override the task rootfs backend for this run",
        long_help = "Override the task rootfs backend for this run. Allowed values are btrfs-snapshot and fuse-overlay. If omitted, cang uses [task-rootfs].backend from cang.toml or defaults to btrfs-snapshot."
    )]
    rootfs_backend: Option<TaskRootfsBackend>,

    #[arg(
        long = "container-store",
        value_name = "BACKEND",
        value_parser = parse_container_store_backend_arg,
        help = "Override the nested Podman container-store backend for this run",
        long_help = "Override the nested Podman container-store backend for this run. The only allowed value is raw-disk, which is also the default."
    )]
    container_store_backend: Option<ContainerStoreBackend>,

    #[arg(
        long = "workspace-disk",
        value_name = "PATH",
        conflicts_with = "workspace_disk_path",
        help = "Serve /workspace from a btrfs image inside this directory (or a block device) instead of the host directory",
        long_help = "Serve /workspace from a btrfs image in this directory (created on first use at --workspace-size, as PATH/workspace.raw) or from a block device, instead of the host directory over virtio-fs. A bare positional argument means the same thing: `cang ./work` is `cang --workspace-disk ./work`.\n\nPATH is a directory cang creates and owns from its user namespace, so the image inside it cannot be deleted by accident: `cang unshare -- chown -R 0:0 PATH` hands cang an existing directory, and `cang unshare -- rm -rf PATH` reclaims one. A path to a regular file is refused, with the move spelled out.\n\nThe guest mounts it at /workspace and everything a build writes stays on it: sources, cargo's own ./target, the cargo home (a directory inside the tree, bind mounted at ~/.cargo in the guest) and the agent's magic-context store (cargo/magic-context inside the tree, bind mounted over ~/.local/share/cortexkit/magic-context and seeded once from the share's copy). The host-directory /workspace bind mount and the ~/.cargo bind mount are dropped for such a launch, as is the build disk - nothing is left for it to hold.\n\nA path holding a filesystem other than btrfs is refused rather than reformatted, and so is one smaller than the requested size. An interactive launch also mounts the launch directory on the host, served by the guest's tree - the reverse share is on by default (see --workspace-relay and --no-workspace-relay): `cang workspace serve PATH` keeps that mount up between launches from a long-lived workspace server VM."
    )]
    workspace_disk: Option<PathBuf>,

    #[arg(
        value_name = "DISK",
        help = "Serve /workspace from this btrfs image directory or block device: shorthand for --workspace-disk PATH"
    )]
    workspace_disk_path: Option<PathBuf>,

    #[arg(
        long = "workspace-relay",
        help = "Force the launch directory to be mounted on the host, served by the guest's /workspace tree",
        long_help = "Mount the launch directory on the host, served by the guest's /workspace tree over a FUSE relay (the reverse share).\n\nA --workspace-disk launch mounts it by default (an interactive one: a launch that runs a trailing command does not, and neither does a --daemon launch). This flag forces the mount instead, and refuses by name when the launch cannot carry it. The image may sit in the launch directory itself: the mount then hides the image file's own pathname for the launch's life, but the VM has the image open before the mount can appear.\n\nThe mount is there only while this cang process runs, it is read-write, and nothing invalidates the host's caches when the guest writes unless the guest-side watcher is on: CANG_WORKSPACE_RELAY_WATCH=1 makes the relay invalidate the host's cached pages for a file the guest rewrote, so a host descriptor that is already open refreshes in about a millisecond instead of after its 5 s attribute timeout (it invalidates cache and never synthesises a host inotify event). For a host view that outlives the launch, use `cang workspace serve PATH`: a long-lived workspace server VM owns the image between launches and holds the same mount up.\n\nThe mount is at the launch directory, which is where the host's view belongs: the host copy of the tree is shadowed for the life of the launch. If the guest stops answering, every host syscall fails with EIO and the mount stays until cang exits (it never silently reverts to the host tree). When cang exits it unmounts the mount; a host process whose working directory or open file is inside it keeps it busy, and a refused unmount is then repeated as a lazy detach (`fusermount3 -u -z`), so the path shows the host tree again instead of becoming a dead end. A shell still sitting in the old mount has to `cd` to an absolute path outside it (for example `cd ~`) and back, because `cd ..` does not escape a detached mount.\n\nWhile a workspace server holds the image, a --workspace-disk launch naming the same image is refused by name: only one guest may mount it at a time, and `cang workspace stop PATH` is how the server is stopped.\n\nRefused with --daemon (a daemon launch returns while the task keeps running, and the mount's lifetime is this process's) and with a --workspace-disk image inside the launch directory itself when the launch runs a command (the mount would hide the image file's own pathname for as long as that command runs; an interactive launch mounts over an image the VM has already opened)."
    )]
    workspace_relay: bool,

    #[arg(
        long = "no-workspace-relay",
        conflicts_with = "workspace_relay",
        help = "Do not mount the launch directory on the host for a --workspace-disk launch",
        long_help = "Do not mount the launch directory on the host for a --workspace-disk launch, which mounts it by default. Use it for a launch whose host directory must keep showing the host's own copy of the tree - cang's own working directory moves out of the launch directory while a mount is up, and the host copy is shadowed for the launch's lifetime."
    )]
    no_workspace_relay: bool,

    #[arg(
        long = "workspace-size",
        value_name = "SIZE",
        help = "Creation size for a new --workspace-disk image, for example 64G (default 64G)"
    )]
    workspace_size: Option<String>,

    #[arg(
        long = "workspace-format",
        help = "Format the block device --workspace-disk names with btrfs, if it holds no filesystem",
        long_help = "Format the block device --workspace-disk names with btrfs.\n\nOnly meaningful for a block device that holds **no filesystem**: cang never reformats a host device that already carries one, and never resizes one at all - a device has the size its owner gave it, so --workspace-size is refused with a device. A device that already holds btrfs is attached as it is, without this flag and without being modified."
    )]
    workspace_format: bool,

    #[arg(
        long = "swap-disk",
        value_name = "SIZE",
        value_parser = parse_swap_disk_policy_arg,
        help = "Guest swap disk size, off, or auto (default: auto, ram/2 capped at 16G)",
        long_help = "Configure the guest swap overflow disk (default: auto).\n\nBy default (`auto`), cang derives half of guest RAM capped at 16 GiB (for example 1G for --mem 2, 6G for 12 GiB guest RAM), using at most one quarter of the task state filesystem's free space. If free space is too small, the backing filesystem is tmpfs/ramfs, or preallocation fails, `auto` warns and launches with zram swap only instead of failing.\n\nPass SIZE to force a fixed size, which fails the launch if it cannot be preallocated. SIZE uses the whole-number binary grammar: bytes, K, M, G, T, KiB, MiB, GiB, or TiB, at least 1 MiB and a multiple of 4 KiB. Pass `off` to attach no swap disk.\n\nThe file is private mode-0600, NOCOW and uncompressed on supporting filesystems, fallocate-preallocated without a sparse fallback, attached read-write over direct I/O, and unlinked at teardown. The guest finds it only by the virtio-blk serial 'cang-swap' and sets it up at priority 10 below zram (priority 100), reducing zram's logical capacity to its 25% physical budget. While a swap disk is attached, explicit `-- COMMAND` and `cang exec` jobs share a workload cgroup with `memory.high` at 56.25% of guest RAM; the default interactive shell stays outside it."
    )]
    swap_disk: Option<String>,

    #[arg(
        long = "no-block-root",
        help = "Keep the guest root on the host-composed share instead of a read-only btrfs image",
        long_help = "Keep the guest's `/` on the host-composed virtio-fs share.\n\nBy default libkrun's init composes the guest root from a read-only btrfs image on virtio-blk - every top-level entry of the image's rootfs except `/nix` and `/workspace`, which stay mounts - over a tmpfs upper capped at a quarter of `--mem`, and pivots into it. This flag asks for the previous shape instead, for this launch.\n\nThere is no silent fallback: a launch that did not ask for this flag and whose root image cannot be built or validated is refused by name, and the refusal names this flag as the way to boot the old shape."
    )]
    no_block_root: bool,

    #[arg(
        long = "guest-init",
        value_name = "PATH",
        help = "Override cang-guest-init in the microvm image"
    )]
    guest_init: Option<PathBuf>,

    #[arg(long = "preserve-debug", help = "Preserve task debug state after exit")]
    preserve_debug: bool,

    #[arg(
        long = "freeze-record",
        help = "Write and fsync host memory/PSI/vmstat, worker RSS/swap and kernel alert samples every second to <task_dir>/freeze-record.log for post-reboot diagnosis of a host-wide freeze"
    )]
    freeze_record: bool,

    #[arg(
        long = "mem",
        value_name = "GiB",
        value_parser = parse_mem_gib_arg,
        help = "Set microvm memory in GiB"
    )]
    mem_gib: Option<u32>,

    #[arg(
        long = "tsi",
        help = "Use libkrun virtio-vsock/TSI proxy networking instead of the default virtio-net/passt mode"
    )]
    tsi: bool,

    #[arg(
        long = "pulse",
        value_name = "tcp:HOST:PORT",
        help = "Direct guest Pulse clients to a TCP endpoint or bridge localhost to host loopback"
    )]
    pulse: Option<PulseServer>,

    #[arg(
        long = "gpu",
        value_name = "MODE[:shm=SIZE]",
        value_parser = parse_gpu_arg,
        default_value = "off",
        help = "Configure libkrun virtio-gpu mode",
        long_help = "Configure libkrun virtio-gpu mode. Allowed modes are off and drm; drm may take shm=SIZE to override the virtio-gpu shared-memory window the guest maps venus blob resources through (default 4 GiB; a bare number is MiB, or 512M/4G/65536K suffixes). Wayland passthrough requires drm and enables it automatically. A window below 1 GiB is allowed but logged: a Vulkan backend mapping hundreds of MiB may run out of live mappings and silently fall back to the CPU."
    )]
    gpu: CliGpu,

    #[arg(
        long = "zero-copy-shm",
        help = "Ask the guest for the udmabuf zero-copy shared-memory fast path",
        long_help = "Ask the virtio-gpu device for the udmabuf zero-copy shared-memory fast path (wl_shm pools imported as guest blobs with host handles). Requires --gpu=drm. When the host cannot serve it (no /dev/udmabuf) cang logs why and the guest runs the copy path; guest RAM stays anonymous, so the virtio-balloon reclaims host memory with MADV_DONTNEED. On fast-path runs guest RAM is file-backed and shared, and the balloon reclaims it with MADV_REMOVE."
    )]
    zero_copy_shm: bool,

    #[arg(
        long = "virtiofs",
        value_name = "KEY:VALUE",
        value_parser = parse_virtiofs_option,
        help = "Set a virtio-fs share option",
        long_help = "Set a virtio-fs share option as KEY:VALUE; repeat for more than one.\n\n  zero-message-open:on|off\n    `on` (cang's default) asks the share for zero-message opens: the guest kernel stops sending FUSE_OPEN/FUSE_RELEASE and keeps a file's page cache across opens, which is worth ~2x on a rust build. What it gives up is the *close-to-open* guarantee: the kernel keeps a file's cached pages across opens, so what a guest reads is what its cache holds rather than a re-fetch per open. Measured on the shipped configuration (guest kernel 7.3.1, wayfinder note 70): a host-side IN-PLACE rewrite was visible at the first 200 ms sample, to a held descriptor and to a reopen alike, at the same size and at a changed size - so in practice the visible cost is attribute/directory-entry freshness (attr_timeout/entry_timeout, 5 s), not file contents. An mmap'd reader has not been measured. A file the host replaces by rename (every editor, git checkout, sed -i) is a new inode and is unaffected. `off` keeps strict close-to-open visibility at the cost of the round trips.\n\n  no-flush:on|off\n    `on` (cang's default) answers FUSE_FLUSH with -ENOSYS, so the guest stops sending the close-time flush: 21% of the requests a rust build issues. The share has nothing to report through it (its flush body is a dup+close of the passthrough descriptor), so what is given up is only a deferred host error at close(2). `off` restores the round trip per close.\n\n  negative-entry:on|off|<milliseconds>\n    `on` (cang's default, 30 s) answers a lookup of a name that does not exist with the FUSE negative entry, which the guest can cache for that long; `-ENOENT` cannot be cached at all, and 91% of a build's lookups are misses. It removes 72% of the lookups and 21% of a cold build's wall time, and at 30 s it also removes the ~9.6k missing-candidate probes a compile-test iteration re-issues, taking an 11.8 s iteration on a 2401-crate tree to 7.9 s. The price is that a file the HOST adds to a directory stays invisible to the guest for up to that lifetime - lower it for a workspace a host process populates while the guest reads it, or `off`/`0` to disable it; a bare number sets the lifetime.\n\n  cache-symlinks:on|off\n    `on` (cang's default) advertises FUSE_CACHE_SYMLINKS, so the guest kernel keeps a symlink's target in the inode instead of issuing a READLINK on every resolution of the same path. A FUSE round trip costs the same whatever opcode it carries, and repeated symlink resolutions were 35-57% of the requests of a spawn-heavy workload (a process-spawn loop, a /nix tool-read loop, a workspace read loop, a compiler-cache write loop, an append loop); advertising the flag removed 98-99% of them. The price is the target's freshness: a symlink the HOST retargets stays stale for entry_timeout (5 s), the same window zero-message-open already exposes file contents to, and nothing at all for a target that never changes such as any /nix/store entry. `off` restores a READLINK per resolution.\n\nRenamed from `--fs=`, and its environment variables from `CANG_FS_*` to `CANG_VIRTIOFS_*`: the old spellings are rejected rather than silently ignored."
    )]
    virtiofs: Vec<FsOption>,

    #[arg(
        long = "wayland",
        help = "Enable guest Wayland passthrough through wl-cross-domain-proxy",
        long_help = "Enable guest Wayland passthrough through wl-cross-domain-proxy. This starts a guest-local Wayland proxy and enables libkrun virtio-gpu DRM native-context support."
    )]
    wayland: bool,

    #[arg(
        long = "scx",
        value_name = "MODE",
        value_parser = parse_scx_arg,
        help = "Start the guest's sched_ext scheduler (on|off, default on)",
        long_help = "Start the guest's sched_ext scheduler (on|off, default on). `on` lets cang-guest-init start `scx_bpfland` from the image before the workload exists, which trades the stock fair scheduler for bpfland's earlier-deadline policy; `off` keeps the fair scheduler. A guest whose firmware predates `CONFIG_SCHED_CLASS_EXT`, or whose image has no `scx_bpfland`, boots either way and records why in /run/cang/scx.status."
    )]
    scx: Option<bool>,

    #[arg(
        long = "balloon",
        value_name = "MODE",
        value_parser = parse_balloon_arg,
        help = "Automatic balloon inflation (auto or off, default auto)",
        long_help = "Automatic balloon inflation for this launch. Allowed values are auto and off; omission means auto, and --balloon=off is the explicit opt-out. Automatic inflation keeps cache reclaim first and never changes the launch memory budget. There is no environment alias, no public manual target command, and attach/exec cannot change the mode. The host writes host-only state to <task-dir>/balloon.status."
    )]
    balloon: Option<BalloonMode>,

    #[arg(
        long = "console-backpressure",
        value_name = "MODE",
        value_parser = parse_console_backpressure_arg,
        help = "Bounded virtio-console TX backpressure (on or off, default on)",
        long_help = "Bounded virtio-console TX backpressure. Allowed values are on and off; omission means on, and --console-backpressure=off opts out. With on, cang appends virtio_console.console_backpressure=on to the guest kernel command line when the matching firmware is used: TTY output returns -EAGAIN on a full TX ring and stays in the bounded HVC outbuf, while kernel-console output drops and counts bytes. With off, the guest kernel keeps its synchronous put_chars wait. Only a new launch accepts this flag; attach and exec reject it. There is no environment alias."
    )]
    console_backpressure: Option<bool>,

    #[arg(
        long,
        value_name = "WORKSPACE",
        value_parser = parse_workspace_arg,
        help = "Select the host directory mounted at /workspace",
        long_help = "Select the absolute host directory mounted at /workspace. If omitted, cang uses the current working directory."
    )]
    workspace: Option<PathBuf>,

    #[arg(
        long = "waypipe",
        value_name = "SOCKET",
        value_parser = parse_waypipe_arg,
        num_args = 0..=1,
        require_equals = true,
        conflicts_with_all = ["wayland"],
        help = "Enable persistent remote Waypipe forwarding, optionally activating an existing SSH-forwarded socket"
    )]
    waypipe: Option<Option<PathBuf>>,

    #[arg(
        long = "registry",
        value_name = "MODE",
        help = "Hand the guest a service registry: auto (default), on, off, or a URL",
        long_help = "Hand the guest a service registry address and token. 'auto' (the default) starts a registry if none is running - best effort: if it cannot start, the launch continues without one and says so once. 'on' starts one if needed and verifies it answers before the guest boots, failing the launch otherwise. 'off' never hands over an address. A URL (http://host:port) overrides the address handed over. The flag never reconfigures or stops a running registry."
    )]
    registry: Option<String>,

    #[arg(
        short = 'p',
        long = "publish",
        value_name = "SPEC",
        value_parser = parse_publish_arg,
        action = ArgAction::Append,
        help = "Publish a host port to the guest; repeatable",
        long_help = "Publish a host port to the guest; repeatable. Default passt mode accepts passt forwarding syntax; tcp:SPEC and udp:SPEC select passt TCP/UDP forwarding, and unprefixed SPEC defaults to TCP. With --tsi, only simple TCP HOST_PORT:GUEST_PORT mappings are accepted."
    )]
    publish: Vec<String>,

    #[arg(
        short = 'v',
        long = "volume",
        value_name = "SOURCE:TARGET[:ro|:rw]",
        value_parser = parse_volume_arg,
        action = ArgAction::Append,
        help = "Bind-mount a host file or directory into the guest; repeatable",
        long_help = "Bind-mount a host file or directory into the guest; repeatable. Syntax is SOURCE:TARGET, SOURCE:TARGET:rw, or SOURCE:TARGET:ro. Omitted mode defaults to read-write. SELinux, ownership, and propagation options are not supported."
    )]
    volumes: Vec<VolumeSpec>,

    #[arg(
        value_name = "COMMAND",
        last = true,
        num_args = 1..,
        allow_hyphen_values = true,
        help = "Run command inside the guest instead of the default fish login shell"
    )]
    guest_command: Vec<String>,

    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub(crate) enum CliCommand {
    #[command(name = "disk", about = "Maintain cang's workspace-scoped raw disks")]
    Disk {
        #[command(subcommand)]
        command: DiskCommand,
    },

    #[command(name = "nix", about = "Maintain the workspace's writable /nix upper")]
    Nix {
        #[command(subcommand)]
        command: NixCommand,
    },

    #[command(
        name = "workspace",
        about = "Serve one workspace disk to the host from a long-lived workspace server VM"
    )]
    Workspace {
        #[command(subcommand)]
        command: WorkspaceCommand,
    },

    #[command(
        name = "decode-launch-conf",
        about = "Decode a hex-encoded cang launch.conf for debugging"
    )]
    DecodeLaunchConf {
        #[arg(value_name = "PATH")]
        path: PathBuf,
    },

    #[command(
        name = "images",
        about = "Manage cang's local image store and btrfs rootfs snapshot cache"
    )]
    Images {
        #[command(subcommand)]
        command: ImagesCommand,
    },

    #[command(
        name = "unshare",
        about = "Run a command inside cang's keep-id user namespace",
        long_about = "Run a command inside cang's keep-id user namespace (reusing the same user/mount id map the microVM worker uses). The command runs directly with no shell wrapper, inherits the current working directory, environment, standard streams and tty, forwards SIGINT/SIGTERM to the child, and exits with the child's status.

Use it to reclaim or re-own directories cang created, or to nest a cang maintenance command such as `cang disk resize`."
    )]
    Unshare {
        #[arg(
            value_name = "COMMAND",
            required = true,
            num_args = 1..,
            trailing_var_arg = true,
            allow_hyphen_values = true,
            help = "Command and arguments to run directly inside the keep-id namespace"
        )]
        command: Vec<OsString>,
    },

    #[command(
        name = "doctor",
        about = "Check the host GPU runtime (no args) or run read-only freeze triage on one task (TASK)"
    )]
    Doctor {
        #[arg(
            value_name = "TASK",
            help = "Task id or handle selector for freeze triage (same selector rule as `cang exec`); omit for the GPU check"
        )]
        task: Option<String>,
        #[arg(
            long = "timeout-secs",
            value_name = "SECS",
            value_parser = clap::value_parser!(u64).range(3..=120),
            help = "Guest exec probe deadline in seconds (default 20; only with TASK)"
        )]
        timeout_secs: Option<u64>,
    },

    #[command(name = "ps", about = "List active cang task VMs across workspaces")]
    Ps,

    #[command(name = "tasks", about = "Maintain cang task state directories")]
    Tasks {
        #[command(subcommand)]
        command: TasksCommand,
    },

    #[command(
        name = "registry",
        about = "Run and inspect the host-side service registry guests discover services through"
    )]
    Registry {
        #[command(subcommand)]
        command: RegistryCommand,
    },

    #[command(name = "exec", about = "Run a command in an active cang task VM")]
    Exec {
        #[arg(value_name = "TASK")]
        task_id: String,

        #[arg(
            value_name = "COMMAND",
            required = true,
            num_args = 1..,
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        command: Vec<String>,
    },

    #[command(
        name = "attach",
        visible_alias = "a",
        about = "Attach to an active cang task VM session"
    )]
    Attach {
        #[arg(value_name = "TASK_ID_OR_HANDLE_SELECTOR")]
        task_id: String,

        #[arg(
            long = "force",
            action = ArgAction::SetTrue,
            help = "Take the session over from the client that currently holds it"
        )]
        force: bool,
    },

    #[command(name = "kill", about = "Terminate an active cang task VM")]
    Kill {
        #[arg(value_name = "TASK_ID_OR_HANDLE_SELECTOR")]
        task_id: String,
    },

    #[command(
        name = "seccomp",
        about = "Audit and synthesize cang host-side seccomp policies"
    )]
    Seccomp {
        #[command(subcommand)]
        command: SeccompCommand,
    },
}

impl DiskCommand {
    /// A resize must name at least one disk, and a reset must name the one disk
    /// that has a recreate path. Both are user errors with a message rather than
    /// a launch that silently does nothing.
    fn validate(&self) -> anyhow::Result<()> {
        match self {
            // `--build` stays parseable so an old script or habit reaches this
            // message: the disk it names is gone, and the replacement is a flag
            // that did not exist when the script was written.
            Self::Resize { build: Some(_), .. } => anyhow::bail!(
                "cang disk resize --build is retired: cang no longer creates or attaches a build disk, because cargo's target/ and the cargo home now live in the workspace image's tree - grow that image instead with `cang disk resize --workspace-disk PATH SIZE`"
            ),
            Self::Resize {
                workspace_disk: None,
                containers: None,
                ..
            } => anyhow::bail!(
                "cang disk resize needs --containers SIZE, or --workspace-disk PATH SIZE"
            ),
            Self::Resize {
                workspace_disk: Some(_),
                size: None,
                ..
            } => anyhow::bail!(
                "cang disk resize --workspace-disk PATH needs a size: pass the new grow-only size as the positional SIZE, for example `cang disk resize --workspace-disk work.raw 96G`"
            ),
            Self::Resize {
                workspace_disk: None,
                size: Some(_),
                ..
            } => anyhow::bail!(
                "cang disk resize SIZE needs --workspace-disk PATH: a bare SIZE has no disk to grow (the --build disk it used to mean is retired)"
            ),
            Self::Reset {
                containers: false, ..
            } => anyhow::bail!(
                "cang disk reset needs --containers: it is the only disk with a recreate path"
            ),
            Self::Trim { .. } => Ok(()),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub(crate) enum DiskCommand {
    #[command(
        name = "resize",
        about = "Grow a raw disk and its guest btrfs filesystem"
    )]
    Resize {
        #[arg(
            long = "build",
            value_name = "SIZE",
            help = "Retired: the build disk is gone. Use --workspace-disk PATH SIZE instead",
            long_help = "Retired with the build disk (its cargo cache and /nix upper moved into the workspace image's tree). Accepted so an old script fails with a message that names the replacement rather than an unknown-flag error: cang disk resize --workspace-disk PATH SIZE"
        )]
        build: Option<String>,
        #[arg(
            long = "containers",
            value_name = "SIZE",
            help = "New grow-only size for the container-store disk, for example 128G"
        )]
        containers: Option<String>,
        #[arg(
            long = "workspace-disk",
            value_name = "PATH",
            help = "The workspace image to grow, named as the launch named it; give its new size as the positional SIZE",
            long_help = "Grow a `--workspace-disk` image to the new size given as the positional SIZE, for example `cang disk resize --workspace-disk work.raw 96G`.\n\nThe image must already exist: a launch creates and formats it, and a resize only grows it. The host file is extended first, then one maintenance VM expands the btrfs filesystem inside it to the new device size. Growing is the only direction, and a `cang workspace serve` also grows the image itself before it mounts it once its tree is under 10% free; a one-shot launch does not, which is why this command exists."
        )]
        workspace_disk: Option<PathBuf>,
        #[arg(
            value_name = "SIZE",
            help = "New grow-only size for --workspace-disk's image, for example 96G"
        )]
        size: Option<String>,
    },

    #[command(name = "reset", about = "Delete and recreate a raw disk")]
    Reset {
        #[arg(
            long = "containers",
            action = ArgAction::SetTrue,
            help = "Reset the container-store disk, the only one with a recreate path"
        )]
        containers: bool,
        #[arg(long = "force", action = ArgAction::SetTrue, help = "Confirm destructive disk reset")]
        force: bool,
    },

    #[command(
        name = "trim",
        about = "Discard the free blocks of a workspace image to the host with fstrim"
    )]
    Trim {
        #[arg(
            long = "workspace-disk",
            value_name = "PATH",
            help = "The workspace image to trim, named as the launch named it",
            long_help = "Discard the free blocks of a `--workspace-disk` image to the host with fstrim, for example `cang disk trim --workspace-disk work`.\n\nDeleting files inside the guest only frees space in the guest's btrfs filesystem; the image's logical size never shrinks. Trim asks the guest to discard the blocks the filesystem no longer uses, so the host's allocated blocks for the sparse image may drop. The image must already exist: a launch creates it, and this command never creates or formats one. A block device works too. One maintenance VM runs fstrim as root, so no guest sudo is needed."
        )]
        workspace_disk: Option<PathBuf>,
        #[arg(
            long = "dry-run",
            help = "Report what would be trimmed without discarding any blocks"
        )]
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub(crate) enum ImagesCommand {
    #[command(
        name = "import",
        about = "Import a Docker archive or OCI layout into cang's local image store"
    )]
    Import {
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
        #[arg(
            long = "name",
            value_name = "REFERENCE",
            help = "Record the imported image under this reference"
        )]
        name: Option<String>,
    },

    #[command(
        name = "sync",
        about = "Sync an image into cang's btrfs rootfs cache (tags pull latest; digests stay pinned)"
    )]
    Sync {
        #[arg(value_name = "REFERENCE_OR_SELECTOR")]
        reference: String,
    },

    #[command(
        name = "list",
        about = "List cached rootfs entries and shared-store images (CACHE=uncached)"
    )]
    List,

    #[command(
        name = "remove",
        about = "Remove a cached rootfs entry and its shared-store image record by unique selector"
    )]
    Remove {
        #[arg(
            long = "dry-run",
            action = ArgAction::SetTrue,
            help = "Preview the cache and store removal without mutating state",
            long_help = "Preview the cache entry and shared-store image record that would be removed, without mutating either."
        )]
        dry_run: bool,

        #[arg(value_name = "IMAGE_SELECTOR")]
        target: String,
    },
}

#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub(crate) enum TasksCommand {
    #[command(name = "prune", about = "Remove stale task state")]
    Prune {
        #[command(subcommand)]
        command: PruneTasksCommand,
    },
}

#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub(crate) enum PruneTasksCommand {
    #[command(
        name = "orphan",
        about = "Remove task directories that cang ps does not show as running"
    )]
    Orphan {
        #[arg(
            long = "dry-run",
            action = ArgAction::SetTrue,
            help = "Report what would be pruned without removing anything"
        )]
        dry_run: bool,

        #[arg(
            long = "min-age-secs",
            value_name = "SECS",
            value_parser = clap::value_parser!(u64),
            default_value_t = crate::runtime::session::task_control::DEFAULT_ORPHAN_MIN_AGE_SECS,
            help = "Only prune task directories without an active-task record when older than SECS (protects in-flight launches)"
        )]
        min_age_secs: u64,
    },
}

#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub(crate) enum NixCommand {
    #[command(
        name = "gc",
        about = "Reclaim the /nix upper generations a workspace no longer needs: keep the one it used last, collect the rest"
    )]
    Gc {
        #[arg(
            long = "all",
            help = "Collect the generation this workspace used last as well, so the next launch starts from an empty upper"
        )]
        all: bool,
        #[arg(
            long = "dry-run",
            help = "Report what would be collected without deleting anything"
        )]
        dry_run: bool,
        #[arg(
            long = "workspace-disk",
            value_name = "PATH",
            help = "Collect the generations of a --workspace-disk image instead of the build disk's",
            long_help = "Collect the /nix upper generations of a --workspace-disk image instead of the build disk's.\n\nA --workspace-disk launch keeps its `/nix` upper inside that image's tree (`/workspace/.cang/nix/<digest-key>/`), so its generations are not on the build disk and `cang nix gc` alone collects nothing. Pass the same path the launch used. Relative paths are resolved against the current directory, exactly as the launch flag resolves them."
        )]
        workspace_disk: Option<PathBuf>,
    },
}

/// `cang registry`: the host-side service registry (tickets 04-08).
#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub(crate) enum RegistryCommand {
    #[command(
        name = "serve",
        about = "Run the registry daemon in the foreground until interrupted"
    )]
    Serve,

    #[command(
        name = "status",
        about = "Report the registry and the address guests use"
    )]
    Status,

    #[command(name = "stop", about = "Stop a running registry daemon")]
    Stop,
}

/// The host's view of one workspace image: up (`serve`), down (`stop`), or
/// reported (`status`).
#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub(crate) enum WorkspaceCommand {
    #[command(
        name = "serve",
        about = "Start a workspace server VM: mount the image at a host directory until interrupted"
    )]
    Serve {
        #[arg(
            value_name = "DISK",
            help = "The directory holding the btrfs workspace image (or a block device) to serve; created on first use"
        )]
        disk: PathBuf,

        #[arg(
            long = "mount-at",
            value_name = "PATH",
            help = "The host directory the guest's tree is mounted on (default: the current directory)",
            long_help = "The host directory the guest's tree is mounted on. Defaults to the current directory, which is where ticket 23 puts the host's view - the mount shadows that directory's own contents for as long as the server runs, so run it from an empty directory or pass --mount-at to name another one."
        )]
        mount_at: Option<PathBuf>,

        #[arg(
            long = "workspace-size",
            value_name = "SIZE",
            help = "Creation size for a new image, for example 64G (default 64G)"
        )]
        workspace_size: Option<String>,
    },

    #[command(
        name = "init",
        about = "Fill a new workspace image with an existing host tree, once"
    )]
    Init {
        #[arg(
            value_name = "DISK",
            help = "The directory holding the btrfs workspace image to fill; created at --workspace-size when absent"
        )]
        disk: PathBuf,

        #[arg(
            long = "from",
            value_name = "DIR",
            help = "The host tree to copy in (default: the current directory)"
        )]
        from: Option<PathBuf>,

        #[arg(
            long = "workspace-size",
            value_name = "SIZE",
            help = "Creation size for a new image, for example 64G (default 64G)"
        )]
        workspace_size: Option<String>,
    },

    #[command(
        name = "stop",
        about = "Stop the workspace server serving one image and unmount its host view"
    )]
    Stop {
        #[arg(
            value_name = "DISK",
            help = "The workspace image whose server should stop (the path the server was started with)"
        )]
        disk: PathBuf,
    },

    #[command(
        name = "status",
        about = "Report the workspace server and host mount for one image"
    )]
    Status {
        #[arg(value_name = "DISK", help = "The workspace image to report on")]
        disk: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NixGcOptions {
    pub(crate) all: bool,
    pub(crate) dry_run: bool,
    pub(crate) workspace_disk: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiskTrimOptions {
    pub(crate) dry_run: bool,
    pub(crate) workspace_disk: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CliAction {
    /// Boxed because a launch's option set is much larger than every other
    /// action's payload; the indirection is one allocation at startup.
    Run(Box<RuntimeOptions>),
    DecodeLaunchConf {
        path: PathBuf,
    },
    Disk {
        command: DiskCommand,
        options: DiskMaintenanceOptions,
    },
    Nix {
        command: NixCommand,
        options: DiskMaintenanceOptions,
    },
    Images {
        command: ImagesCommand,
        log_settings: LogSettings,
    },
    Ps {
        log_settings: LogSettings,
    },
    PruneOrphanTasks {
        dry_run: bool,
        min_age_secs: u64,
        log_settings: LogSettings,
    },
    Registry {
        command: RegistryCommand,
        log_settings: LogSettings,
    },
    Exec {
        task_id: String,
        command: Vec<String>,
        waypipe: Option<Option<PathBuf>>,
        log_settings: LogSettings,
    },
    Kill {
        task_id: String,
        log_settings: LogSettings,
    },
    Attach {
        task_id: String,
        force: bool,
        log_settings: LogSettings,
    },
    Seccomp {
        command: SeccompCommand,
        log_settings: LogSettings,
    },
    Unshare {
        command: Vec<OsString>,
    },
    Doctor {
        task: Option<String>,
        timeout_secs: Option<u64>,
        log_settings: LogSettings,
    },
    WorkspaceStop {
        disk: PathBuf,
        log_settings: LogSettings,
    },
    WorkspaceStatus {
        disk: PathBuf,
        log_settings: LogSettings,
    },
}

impl Cli {
    pub(crate) fn try_into_action(self) -> anyhow::Result<CliAction> {
        if let Some(command) = self.command.clone() {
            if self.balloon.is_some() {
                return Err(anyhow::anyhow!(
                    "--balloon is only valid for a new launch, not subcommand `{command:?}`"
                ));
            }
            if self.console_backpressure.is_some() {
                return Err(anyhow::anyhow!(
                    "--console-backpressure is only valid for a new launch, not subcommand `{command:?}`"
                ));
            }
            if self.swap_disk.is_some() {
                return Err(anyhow::anyhow!(
                    "--swap-disk is only valid for a new launch, not subcommand `{command:?}`"
                ));
            }
            Ok(match command {
                CliCommand::Disk { command } => {
                    command.validate()?;
                    CliAction::Disk {
                        command,
                        options: self.disk_maintenance_options(),
                    }
                }
                CliCommand::Nix { command } => CliAction::Nix {
                    command,
                    options: self.disk_maintenance_options(),
                },
                CliCommand::DecodeLaunchConf { path } => CliAction::DecodeLaunchConf { path },
                CliCommand::Unshare { command } => CliAction::Unshare { command },
                CliCommand::Images { command } => CliAction::Images {
                    command,
                    log_settings: LogSettings::from_process_env(self.log_level, self.debug),
                },
                CliCommand::Doctor { task, timeout_secs } => {
                    if task.is_none() && timeout_secs.is_some() {
                        return Err(anyhow::anyhow!(
                            "--timeout-secs requires a TASK selector for guest freeze triage"
                        ));
                    }
                    CliAction::Doctor {
                        task,
                        timeout_secs,
                        log_settings: LogSettings::from_process_env(self.log_level, self.debug),
                    }
                }
                CliCommand::Ps => CliAction::Ps {
                    log_settings: LogSettings::from_process_env(self.log_level, self.debug),
                },
                CliCommand::Tasks { command } => match command {
                    TasksCommand::Prune {
                        command:
                            PruneTasksCommand::Orphan {
                                dry_run,
                                min_age_secs,
                            },
                    } => CliAction::PruneOrphanTasks {
                        dry_run,
                        min_age_secs,
                        log_settings: LogSettings::from_process_env(self.log_level, self.debug),
                    },
                },
                CliCommand::Registry { command } => CliAction::Registry {
                    command,
                    log_settings: LogSettings::from_process_env(self.log_level, self.debug),
                },
                CliCommand::Exec { task_id, command } => CliAction::Exec {
                    task_id,
                    command,
                    waypipe: self.waypipe,
                    log_settings: LogSettings::from_process_env(self.log_level, self.debug),
                },
                CliCommand::Kill { task_id } => CliAction::Kill {
                    task_id,
                    log_settings: LogSettings::from_process_env(self.log_level, self.debug),
                },
                CliCommand::Attach { task_id, force } => CliAction::Attach {
                    task_id,
                    force,
                    log_settings: LogSettings::from_process_env(self.log_level, self.debug),
                },
                CliCommand::Seccomp { command } => CliAction::Seccomp {
                    command,
                    log_settings: LogSettings::from_process_env(self.log_level, self.debug),
                },
                CliCommand::Workspace { command } => match command {
                    WorkspaceCommand::Stop { disk } => CliAction::WorkspaceStop {
                        disk,
                        log_settings: LogSettings::from_process_env(self.log_level, self.debug),
                    },
                    WorkspaceCommand::Status { disk } => CliAction::WorkspaceStatus {
                        disk,
                        log_settings: LogSettings::from_process_env(self.log_level, self.debug),
                    },
                    WorkspaceCommand::Init {
                        disk,
                        from,
                        workspace_size,
                    } => {
                        let mut options = self.try_into_runtime_options()?;
                        if options.daemon {
                            anyhow::bail!(
                                "--daemon cannot be used with 'cang workspace init': the seed runs one VM and its exit status is the answer"
                            );
                        }
                        let from = match from {
                            Some(path) => path,
                            None => anyhow::Context::context(
                                std::env::current_dir(),
                                "'cang workspace init' needs a tree to seed from; pass --from DIR",
                            )?,
                        };
                        let from = std::fs::canonicalize(&from).map_err(|err| {
                            anyhow::anyhow!(
                                "failed to resolve the tree to seed from '{}': {err}",
                                from.display()
                            )
                        })?;
                        if !from.is_dir() {
                            anyhow::bail!(
                                "'{}' is not a directory; --from names the host tree a seed copies",
                                from.display()
                            );
                        }
                        // Refuse before booting rather than halfway through the copy.
                        let requested = match workspace_size.as_deref() {
                            Some(size) => Some(
                                crate::runtime::maintenance::disk_resize::parse_size_bytes_for_label(
                                    size,
                                    "cang workspace image size",
                                )?,
                            ),
                            None => None,
                        };
                        let disk = if disk.is_absolute() {
                            disk
                        } else {
                            std::env::current_dir()?.join(disk)
                        };
                        let tree =
                            crate::runtime::maintenance::workspace_seed::source_bytes(&from)?;
                        let image = crate::runtime::maintenance::workspace_seed::image_bytes(
                            &disk, requested,
                        )?;
                        crate::runtime::maintenance::workspace_seed::check_fits(tree, image)?;

                        options.workspace = Some(from.clone());
                        options.workspace_disk = Some(disk);
                        options.workspace_size = workspace_size;
                        options.volumes = vec![VolumeSpec {
                            source: from,
                            target: crate::runtime::maintenance::workspace_seed::SEED_SOURCE_TARGET
                                .to_owned(),
                            read_only: true,
                        }];
                        options.guest_command =
                            crate::runtime::maintenance::workspace_seed::seed_command();
                        CliAction::Run(Box::new(options))
                    }
                    WorkspaceCommand::Serve {
                        disk,
                        mount_at,
                        workspace_size,
                    } => {
                        let mut options = self.try_into_runtime_options()?;
                        if options.daemon {
                            anyhow::bail!(
                                "--daemon cannot be used with 'cang workspace serve': the host mount lives exactly as long as the server process, and a daemon launch returns while the VM keeps running"
                            );
                        }
                        let mount_at = match mount_at {
                            Some(path) => path,
                            None => anyhow::Context::context(
                                std::env::current_dir(),
                                "'cang workspace serve' needs a current directory to mount the guest's tree on; pass --mount-at PATH",
                            )?,
                        };
                        // A relative disk resolves against the workspace, and here the
                        // workspace *is* the mount point - so `serve work --mount-at mnt`
                        // would lease and create `mnt/work` rather than the `work` the
                        // user named, and the mount would then hide it. Refuse instead of
                        // silently serving a disk under the tree.
                        if disk.is_relative() {
                            anyhow::bail!(
                                "'cang workspace serve {0} --mount-at PATH' would resolve the disk \
                                 against the mount point, not against the directory you are in \
                                 (it would serve '{1}/{0}'). Pass an absolute path: \
                                 `cang workspace serve {2} --mount-at PATH`",
                                disk.display(),
                                mount_at.display(),
                                std::path::absolute(&disk)
                                    .map(|path| path.display().to_string())
                                    .unwrap_or_else(|_| disk.display().to_string())
                            );
                        }
                        options.workspace = Some(mount_at.clone());
                        options.workspace_disk = Some(disk.clone());
                        options.workspace_size = workspace_size;
                        options.workspace_relay = Some(true);
                        options.guest_command = WORKSPACE_SERVER_COMMAND
                            .iter()
                            .map(|arg| (*arg).to_owned())
                            .collect();
                        options.workspace_serve = true;
                        CliAction::Run(Box::new(options))
                    }
                },
            })
        } else {
            Ok(CliAction::Run(Box::new(self.try_into_runtime_options()?)))
        }
    }

    fn disk_maintenance_options(&self) -> DiskMaintenanceOptions {
        DiskMaintenanceOptions {
            image: self.image.clone(),
            pull_latest: self.pull_latest,
            guest_init: self.guest_init.clone(),
            mem_gib: self.mem_gib,
            log_settings: LogSettings::from_process_env(self.log_level, self.debug),
        }
    }

    pub(crate) fn try_into_runtime_options(self) -> anyhow::Result<RuntimeOptions> {
        let log_settings = LogSettings::from_process_env(self.log_level, self.debug);
        Ok(RuntimeOptions {
            image: self.image,
            pull_latest: self.pull_latest,
            debug: self.debug,
            log_settings,
            profile: self.profile,
            root: self.root,
            daemon: self.daemon,
            pty: self.pty.unwrap_or(PtyOptions::DEFAULT),
            seccomp: self.seccomp,
            landlock: self.landlock,
            new_perms: self.new_perms.unwrap_or_default(),
            allocator: self.alloc.into(),
            rootfs_backend: self.rootfs_backend,
            container_store_backend: self.container_store_backend,
            guest_init: self.guest_init,
            preserve_debug: self.preserve_debug,
            freeze_record: self.freeze_record,
            workspace_disk: self.workspace_disk.or(self.workspace_disk_path),
            workspace_relay: if self.no_workspace_relay {
                Some(false)
            } else if self.workspace_relay {
                Some(true)
            } else {
                None
            },
            workspace_size: self.workspace_size,
            workspace_format: self.workspace_format,
            swap_disk: self.swap_disk,
            workspace_serve: false,
            no_block_root: self.no_block_root,

            mem_gib: self.mem_gib,
            network_mode: if self.tsi {
                NetworkMode::Tsi
            } else {
                NetworkMode::Passt
            },
            pulse: self.pulse,
            gpu_mode: if self.wayland {
                GpuMode::Drm
            } else {
                self.gpu.mode
            },
            gpu_shm_bytes: self.gpu.shm_bytes,
            zero_copy_shm: self.zero_copy_shm,
            zero_message_open: virtiofs_zero_message_open(&self.virtiofs),
            no_flush: virtiofs_no_flush(&self.virtiofs),
            cache_symlinks: virtiofs_cache_symlinks(&self.virtiofs),
            negative_entry_millis: virtiofs_negative_entry(&self.virtiofs),
            wayland: self.wayland,
            scx_enabled: self.scx.unwrap_or(true),
            console_backpressure: self.console_backpressure.unwrap_or(true),
            balloon: self.balloon.unwrap_or(BalloonMode::Auto),
            workspace: self.workspace,
            waypipe: self.waypipe,
            publish: self.publish,
            registry: self.registry,
            volumes: self.volumes,
            guest_command: self.guest_command,
        })
    }
}

/// Options a maintenance VM needs: an image to boot, an optional
/// `cang-guest-init` override, the VM's memory, and logging. Shared by every
/// maintenance command (`cang disk ...`, `cang nix ...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiskMaintenanceOptions {
    pub(crate) image: Option<String>,
    pub(crate) pull_latest: bool,
    pub(crate) guest_init: Option<PathBuf>,
    pub(crate) mem_gib: Option<u32>,
    pub(crate) log_settings: LogSettings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeOptions {
    pub(crate) image: Option<String>,
    pub(crate) pull_latest: bool,
    pub(crate) debug: bool,
    pub(crate) log_settings: LogSettings,
    pub(crate) profile: bool,
    pub(crate) root: bool,
    pub(crate) daemon: bool,
    pub(crate) pty: PtyOptions,
    pub(crate) seccomp: Option<SeccompMode>,
    pub(crate) landlock: Option<LandlockMode>,
    pub(crate) new_perms: GuestPermissions,
    pub(crate) allocator: AllocatorMode,
    pub(crate) rootfs_backend: Option<TaskRootfsBackend>,
    pub(crate) container_store_backend: Option<ContainerStoreBackend>,
    pub(crate) guest_init: Option<PathBuf>,
    pub(crate) preserve_debug: bool,
    pub(crate) freeze_record: bool,
    pub(crate) workspace_disk: Option<PathBuf>,
    /// `--workspace-relay` (`Some(true)`), `--no-workspace-relay`
    /// (`Some(false)`), or cang's default (`None`): mount the launch directory on
    /// the host whenever the launch can carry it.
    pub(crate) workspace_relay: Option<bool>,
    pub(crate) workspace_size: Option<String>,
    pub(crate) workspace_format: bool,
    /// `--swap-disk SIZE`: opt-in ephemeral guest swap overflow disk.
    pub(crate) swap_disk: Option<String>,
    /// `--no-block-root`: keep the guest's `/` on the host-composed share. The
    /// block root is the default, so this is the only spelling of the decision.
    pub(crate) no_block_root: bool,
    /// `cang workspace serve`: the same launch with the server's lifetime, its
    /// exclusive image lease and its mount ownership. The disk is
    /// `workspace_disk` and the mount point is `workspace`, exactly as for a
    /// launch that spells those flags itself.
    pub(crate) workspace_serve: bool,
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
    /// `--scx`: whether the guest is asked for a sched_ext scheduler.
    pub(crate) scx_enabled: bool,
    /// `--console-backpressure`: bounded virtio-console TX backpressure
    /// (default on; `=off` opts out).
    pub(crate) console_backpressure: bool,
    /// `--balloon`: automatic balloon inflation for this launch (default auto, --balloon=off opt-out).
    pub(crate) balloon: BalloonMode,
    pub(crate) workspace: Option<PathBuf>,
    pub(crate) waypipe: Option<Option<PathBuf>>,
    pub(crate) publish: Vec<String>,
    /// `--registry MODE`: auto (default), on, off, or a URL. Parsed where the
    /// launch's state root and hostname are known.
    pub(crate) registry: Option<String>,
    pub(crate) volumes: Vec<VolumeSpec>,
    pub(crate) guest_command: Vec<String>,
}

impl RuntimeOptions {
    /// The options a maintenance VM this launch boots would need (`cang disk ...`,
    /// `cang nix gc`, and a serve's workspace auto-grow): the same image, the same
    /// `--guest-init` override and the same memory, so a maintenance run reads the
    /// image the launch itself is about to boot rather than whatever the default
    /// selection would pick.
    pub(crate) fn disk_maintenance_options(&self) -> DiskMaintenanceOptions {
        DiskMaintenanceOptions {
            image: self.image.clone(),
            pull_latest: self.pull_latest,
            guest_init: self.guest_init.clone(),
            mem_gib: self.mem_gib,
            log_settings: self.log_settings.clone(),
        }
    }
}

/// One `--virtiofs=KEY:VALUE` share option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FsOption {
    ZeroMessageOpen(bool),
    NoFlush(bool),
    CacheSymlinks(bool),
    /// Cacheable negative entries, as a lifetime in milliseconds; `0` keeps the
    /// `-ENOENT` reply.
    NegativeEntry(u64),
}

/// Parse `--virtiofs=KEY:VALUE`. An unknown key or value is an error rather than a
/// silently ignored flag, because a launch that asked for a behaviour it did not
/// get is worse than a launch that failed.
fn parse_virtiofs_option(value: &str) -> Result<FsOption, String> {
    let (key, raw) = value
        .split_once(':')
        .ok_or_else(|| format!("{value}: expected KEY:VALUE"))?;
    let key = key.trim();
    let raw = raw.trim();
    match key {
        "zero-message-open" => parse_on_off(raw)
            .map(FsOption::ZeroMessageOpen)
            .ok_or_else(|| format!("{value}: expected on or off")),
        "no-flush" => parse_on_off(raw)
            .map(FsOption::NoFlush)
            .ok_or_else(|| format!("{value}: expected on or off")),
        "cache-symlinks" => parse_on_off(raw)
            .map(FsOption::CacheSymlinks)
            .ok_or_else(|| format!("{value}: expected on or off")),
        "negative-entry" => parse_negative_entry(raw)
            .map(FsOption::NegativeEntry)
            .ok_or_else(|| format!("{value}: expected on, off, or a lifetime in milliseconds")),
        "" => Err(format!("{value}: expected KEY:VALUE")),
        other => Err(format!(
            "{other}: unknown virtio-fs option (supported: zero-message-open, \
             no-flush, negative-entry, cache-symlinks)"
        )),
    }
}

fn parse_on_off(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "1" | "true" | "yes" => Some(true),
        "off" | "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

/// `negative-entry`'s value: `on` takes cang's default lifetime, `off` disables
/// the cacheable reply, and a bare number is a lifetime in milliseconds.
fn parse_negative_entry(value: &str) -> Option<u64> {
    if let Some(on) = parse_on_off(value) {
        return Some(if on {
            cang_libkrun::CANG_VIRTIOFS_NEGATIVE_ENTRY_TIMEOUT_MILLIS
        } else {
            0
        });
    }
    value.trim().parse::<u64>().ok()
}

/// The launch's `FUSE_FLUSH` choice, from the `--virtiofs` options.
fn virtiofs_no_flush(options: &[FsOption]) -> Option<bool> {
    options.iter().rev().find_map(|option| match option {
        FsOption::NoFlush(enabled) => Some(*enabled),
        _ => None,
    })
}

/// The launch's `FUSE_CACHE_SYMLINKS` choice, from the `--virtiofs` options.
fn virtiofs_cache_symlinks(options: &[FsOption]) -> Option<bool> {
    options.iter().rev().find_map(|option| match option {
        FsOption::CacheSymlinks(enabled) => Some(*enabled),
        _ => None,
    })
}

/// The launch's negative-entry lifetime, in milliseconds, from the `--virtiofs`
/// options.
fn virtiofs_negative_entry(options: &[FsOption]) -> Option<u64> {
    options.iter().rev().find_map(|option| match option {
        FsOption::NegativeEntry(millis) => Some(*millis),
        _ => None,
    })
}

/// The launch's zero-message-open choice, from the `--virtiofs` options: `None` keeps
/// the environment override and then cang's default in play, `Some` is the user
/// overriding both for this launch.
fn virtiofs_zero_message_open(options: &[FsOption]) -> Option<bool> {
    // Last one wins, so a repeated option behaves like a flag given twice.
    options.iter().rev().find_map(|option| match option {
        FsOption::ZeroMessageOpen(enabled) => Some(*enabled),
        _ => None,
    })
}

fn parse_permissions_arg(value: &str) -> Result<GuestPermissions, String> {
    value.parse()
}

fn parse_swap_disk_policy_arg(value: &str) -> Result<String, String> {
    crate::runtime::swap_disk::parse_cli_policy(value)
        .map(|_| value.trim().to_owned())
        .map_err(|err| format!("{err:#}"))
}

/// `--scx on|off`, with the spellings `parse_env_flag` already accepts elsewhere
/// so a launch and a script can say the same thing.
fn parse_balloon_arg(value: &str) -> Result<BalloonMode, String> {
    BalloonMode::parse(value)
}

fn parse_scx_arg(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "1" | "true" | "yes" => Ok(true),
        "off" | "0" | "false" | "no" => Ok(false),
        other => Err(format!("scx mode '{other}' is invalid; use on or off")),
    }
}

fn parse_console_backpressure_arg(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "1" | "true" | "yes" => Ok(true),
        "off" | "0" | "false" | "no" => Ok(false),
        other => Err(format!(
            "console-backpressure mode '{other}' is invalid; use on or off"
        )),
    }
}

pub(crate) fn parse_gpu_arg(value: &str) -> Result<CliGpu, String> {
    let mut parts = value.split(':');
    let mode = match parts.next() {
        Some("off") => GpuMode::Off,
        Some("drm") => GpuMode::Drm,
        Some(other) => {
            return Err(format!("gpu mode '{other}' is invalid; use off or drm"));
        }
        None => return Err("gpu mode is empty; use off or drm".to_owned()),
    };
    let mut shm_bytes = None;
    for option in parts {
        let (key, val) = option
            .split_once('=')
            .ok_or_else(|| format!("gpu option '{option}' is missing '='; expected shm=SIZE"))?;
        match key {
            "shm" => {
                if shm_bytes.is_some() {
                    return Err("gpu option shm=SIZE is given more than once".to_owned());
                }
                if mode == GpuMode::Off {
                    return Err("gpu option shm=SIZE requires mode drm".to_owned());
                }
                shm_bytes = Some(parse_gpu_shm_arg(val)?);
            }
            other => {
                return Err(format!(
                    "gpu option '{other}' is unknown; only shm=SIZE is supported"
                ));
            }
        }
    }
    Ok(CliGpu { mode, shm_bytes })
}

pub(crate) fn parse_gpu_shm_arg(value: &str) -> Result<u64, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("gpu shm size must be a positive integer with an optional K/M/G unit suffix (e.g. 512M, 4G, 65536K); a bare number is MiB".to_owned());
    }
    let (digits, unit) = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .map_or((trimmed, ""), |idx| (&trimmed[..idx], &trimmed[idx..]));
    if digits.is_empty() {
        return Err(format!("gpu shm size '{trimmed}' has no numeric part"));
    }
    let number: u64 = digits
        .parse()
        .map_err(|_| format!("gpu shm size '{trimmed}' is not a valid number"))?;
    let factor: u64 = match unit.to_ascii_uppercase().as_str() {
        "" | "M" | "MB" | "MIB" => 1024 * 1024,
        "K" | "KB" | "KIB" => 1024,
        "G" | "GB" | "GIB" => 1024 * 1024 * 1024,
        other => {
            return Err(format!(
                "gpu shm size unit '{other}' is invalid; use K, M, or G (bare numbers are MiB)"
            ));
        }
    };
    let bytes = number
        .checked_mul(factor)
        .ok_or_else(|| format!("gpu shm size '{trimmed}' overflows"))?;
    if bytes == 0 {
        return Err("gpu shm size must be greater than 0".to_owned());
    }
    Ok(bytes)
}

pub(crate) fn parse_mem_gib_arg(value: &str) -> Result<u32, String> {
    let mem_gib = value
        .parse::<u32>()
        .map_err(|_| "memory must be a positive integer GiB value".to_owned())?;

    if mem_gib == 0 {
        return Err("memory must be greater than 0 GiB".to_owned());
    }

    Ok(mem_gib)
}

fn parse_rootfs_backend_arg(value: &str) -> Result<TaskRootfsBackend, String> {
    TaskRootfsBackend::parse_config_value(value)
}

fn parse_container_store_backend_arg(value: &str) -> Result<ContainerStoreBackend, String> {
    ContainerStoreBackend::parse_config_value(value)
}

fn parse_pty_arg(value: &str) -> Result<PtyOptions, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(
            "pty value must include normalize, raw, trace, no-focus-input, or focus-report-guard"
                .to_owned(),
        );
    }

    let mut mode = None;
    let mut trace = false;
    let mut suppress_focus_input = false;
    let mut focus_report_guard = true;
    let mut focus_report_guard_token_seen = false;
    for token in value.split(',') {
        let token = token.trim();
        if token.is_empty() {
            return Err("pty mode tokens must not be empty".to_owned());
        }
        match token {
            "normalize" => {
                if mode.replace(PtyMode::Normalized).is_some() {
                    return Err("pty mode must specify at most one of normalize or raw".to_owned());
                }
            }
            "raw" => {
                if mode.replace(PtyMode::RawPassthrough).is_some() {
                    return Err("pty mode must specify at most one of normalize or raw".to_owned());
                }
            }
            "trace" => {
                if trace {
                    return Err("pty trace token must not be duplicated".to_owned());
                }
                trace = true;
            }
            "no-focus-input" => {
                if suppress_focus_input {
                    return Err("pty no-focus-input token must not be duplicated".to_owned());
                }
                suppress_focus_input = true;
            }
            "focus-report-guard" => {
                if focus_report_guard_token_seen {
                    return Err("pty focus-report-guard token must not be duplicated".to_owned());
                }
                focus_report_guard_token_seen = true;
                focus_report_guard = true;
            }
            other => {
                return Err(format!(
                    "unsupported pty token '{other}'; use normalize, raw, trace, no-focus-input, or focus-report-guard"
                ));
            }
        }
    }

    Ok(PtyOptions {
        mode: mode.unwrap_or(PtyMode::Normalized),
        trace,
        suppress_focus_input,
        focus_report_guard,
    })
}

fn parse_seccomp_arg(value: &str) -> Result<SeccompMode, String> {
    let value = value.trim();
    if value == "off" {
        return Ok(SeccompMode::Off);
    }
    let parts = value.split(':').collect::<Vec<_>>();
    match parts.as_slice() {
        ["audit" | "trace", trace_path] if !trace_path.trim().is_empty() => {
            Ok(SeccompMode::Audit(AuditMode::Full {
                trace_path: PathBuf::from(trace_path),
            }))
        }
        ["audit-default" | "trace-default", trace_path] if !trace_path.trim().is_empty() => {
            Ok(SeccompMode::Audit(AuditMode::DefaultGap {
                trace_path: PathBuf::from(trace_path),
            }))
        }
        ["audit" | "trace", baseline_policy_path, trace_path]
            if !baseline_policy_path.trim().is_empty() && !trace_path.trim().is_empty() =>
        {
            Ok(SeccompMode::Audit(AuditMode::Gap {
                baseline_policy_path: PathBuf::from(baseline_policy_path),
                trace_path: PathBuf::from(trace_path),
            }))
        }
        ["enforce", policy_path] if !policy_path.trim().is_empty() => Ok(SeccompMode::Enforce {
            policy_path: PathBuf::from(policy_path),
        }),
        ["audit" | "trace", ..] => Err(
            "seccomp audit mode must be audit:TRACE_JSONL or audit:POLICY_JSON:TRACE_JSONL"
                .to_owned(),
        ),
        ["audit-default" | "trace-default", ..] => {
            Err("seccomp default gap audit mode must be audit-default:TRACE_JSONL or trace-default:TRACE_JSONL".to_owned())
        }
        ["enforce", ..] => Err("seccomp enforce mode must be enforce:POLICY_JSON".to_owned()),
        _ => Err(
            "seccomp mode must be off, audit, trace, audit-default, trace-default, or enforce"
                .to_owned(),
        ),
    }
}

fn parse_workspace_arg(value: &str) -> Result<PathBuf, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("workspace path must not be empty".to_owned());
    }

    let workspace = PathBuf::from(value);
    if !workspace.is_absolute() {
        return Err("workspace must be an absolute path".to_owned());
    }

    Ok(workspace)
}

fn parse_waypipe_arg(value: &str) -> Result<PathBuf, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("waypipe socket path must not be empty".to_owned());
    }

    let socket = PathBuf::from(value);
    if !socket.is_absolute() {
        return Err("waypipe socket must be an absolute path".to_owned());
    }

    Ok(socket)
}

fn parse_publish_arg(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("publish spec must not be empty".to_owned());
    }
    Ok(value.to_owned())
}

fn parse_volume_arg(value: &str) -> Result<VolumeSpec, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("volume spec must not be empty".to_owned());
    }
    let parts = value.split(':').collect::<Vec<_>>();
    if parts.len() < 2 {
        return Err("volume spec must use SOURCE:TARGET syntax".to_owned());
    }
    if parts.len() > 3 {
        return Err(
            "volume spec supports only SOURCE:TARGET, SOURCE:TARGET:ro, or SOURCE:TARGET:rw"
                .to_owned(),
        );
    }
    let source = parts[0].trim();
    let target = parts[1].trim();
    if source.is_empty() {
        return Err("volume source must not be empty".to_owned());
    }
    if target.is_empty() {
        return Err("volume target must not be empty".to_owned());
    }
    let read_only = match parts.get(2).map(|part| part.trim()) {
        None | Some("rw") => false,
        Some("ro") => true,
        Some(option) => {
            return Err(format!(
                "volume option '{option}' is not supported; use ro or rw"
            ));
        }
    };
    Ok(VolumeSpec {
        source: PathBuf::from(source),
        target: target.to_owned(),
        read_only,
    })
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use std::path::PathBuf;

    use crate::cli::{Cli, PtyMode, PtyOptions};
    use crate::logging::LogLevel;
    use crate::runtime::landlock::LandlockMode;
    use crate::runtime::launch::config::NetworkMode;
    use crate::runtime::seccomp::{AuditMode, SeccompCommand, SeccompMode};
    use crate::task_rootfs::TaskRootfsBackend;

    #[test]
    fn parses_gpu_shm_size_with_unit_suffixes() {
        use crate::cli::parse_gpu_shm_arg;
        assert_eq!(parse_gpu_shm_arg("512M").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_gpu_shm_arg("4G").unwrap(), 4 * 1024 * 1024 * 1024);
        assert_eq!(parse_gpu_shm_arg("65536K").unwrap(), 64 * 1024 * 1024);
        assert_eq!(parse_gpu_shm_arg("1024").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_gpu_shm_arg("2GiB").unwrap(), 2 * 1024 * 1024 * 1024);
        assert!(parse_gpu_shm_arg("0M").is_err());
        assert!(parse_gpu_shm_arg("4X").is_err());
        assert!(parse_gpu_shm_arg("").is_err());
    }

    /// `cang disk` offers reset for the container store, resize for the container
    /// store and workspace image, and trim for the workspace image's free blocks.
    /// None of them deletes a workspace image.
    #[test]
    fn disk_commands_offer_only_the_expected_surface() {
        use clap::CommandFactory;

        let mut command = Cli::command();
        let disk = command
            .find_subcommand_mut("disk")
            .expect("cang has a disk command");
        let mut names = Vec::new();
        for subcommand in disk.get_subcommands_mut() {
            let mut option_names: Vec<String> = subcommand
                .get_arguments()
                .filter_map(|argument| argument.get_long())
                .map(str::to_owned)
                .collect();
            option_names.sort();
            names.push((subcommand.get_name().to_owned(), option_names));
        }
        names.sort();

        assert_eq!(
            names,
            vec![
                (
                    "reset".to_owned(),
                    vec!["containers".to_owned(), "force".to_owned()]
                ),
                (
                    "resize".to_owned(),
                    vec![
                        "build".to_owned(),
                        "containers".to_owned(),
                        "workspace-disk".to_owned()
                    ]
                ),
                (
                    "trim".to_owned(),
                    vec!["dry-run".to_owned(), "workspace-disk".to_owned()]
                ),
            ],
            "`cang disk` exposes only the expected subcommands and flags"
        );
    }

    #[test]
    fn parses_gpu_arg_modes_and_shm_option() {
        use crate::cli::parse_gpu_arg;
        use crate::runtime::vm::gpu::GpuMode;

        let drm = parse_gpu_arg("drm").unwrap();
        assert_eq!(drm.mode, GpuMode::Drm);
        assert_eq!(drm.shm_bytes, None);

        let off = parse_gpu_arg("off").unwrap();
        assert_eq!(off.mode, GpuMode::Off);
        assert_eq!(off.shm_bytes, None);

        let sized = parse_gpu_arg("drm:shm=512M").unwrap();
        assert_eq!(sized.mode, GpuMode::Drm);
        assert_eq!(sized.shm_bytes, Some(512 * 1024 * 1024));

        assert!(parse_gpu_arg("off:shm=512M").is_err());
        assert!(parse_gpu_arg("drm:shm=4X").is_err());
        assert!(parse_gpu_arg("drm:shm=512M:shm=1G").is_err());
        assert!(parse_gpu_arg("drm:foo=1").is_err());
        assert!(parse_gpu_arg("").is_err());
        assert!(parse_gpu_arg("other").is_err());
    }

    #[test]
    fn gpu_arg_parses_through_cli_and_reaches_runtime_options() {
        let cli =
            Cli::try_parse_from(["cang", "--gpu=drm:shm=1G"]).expect("drm with shm should parse");
        let options = cli.try_into_runtime_options().expect("valid options");
        assert_eq!(options.gpu_mode, crate::runtime::vm::gpu::GpuMode::Drm);
        assert_eq!(options.gpu_shm_bytes, Some(1024 * 1024 * 1024));
    }

    #[test]
    fn swap_disk_cli_checks_size_and_is_launch_only() {
        let default = Cli::try_parse_from(["cang"]).expect("bare launch parses");
        assert_eq!(
            default
                .try_into_runtime_options()
                .expect("valid options")
                .swap_disk,
            None,
            "--swap-disk has no explicit CLI value by default (the plan applies auto)"
        );

        let sized = Cli::try_parse_from(["cang", "--swap-disk", "16G"]).expect("16G should parse");
        assert_eq!(
            sized
                .try_into_runtime_options()
                .expect("valid options")
                .swap_disk
                .as_deref(),
            Some("16G")
        );
        let one_gib = Cli::try_parse_from(["cang", "--swap-disk", "1G"]).expect("1G should parse");
        assert_eq!(
            one_gib
                .try_into_runtime_options()
                .expect("valid options")
                .swap_disk
                .as_deref(),
            Some("1G")
        );

        let off = Cli::try_parse_from(["cang", "--swap-disk", "off"]).expect("off should parse");
        assert_eq!(
            off.try_into_runtime_options()
                .expect("valid options")
                .swap_disk
                .as_deref(),
            Some("off")
        );

        for bad in [
            "",
            "0",
            "4096",
            "4097",
            "1.5G",
            "16GB",
            "18446744073709551616",
        ] {
            assert!(
                Cli::try_parse_from(["cang", "--swap-disk", bad]).is_err(),
                "swap disk size {bad:?} must be refused at the CLI boundary"
            );
        }

        let on_subcommand = Cli::try_parse_from(["cang", "--swap-disk", "16G", "attach", "task-a"])
            .expect("global parse succeeds");
        let err = on_subcommand
            .try_into_action()
            .expect_err("--swap-disk is only valid for a launch");
        assert!(format!("{err:#}").contains("--swap-disk"));
    }

    #[test]
    fn parses_console_backpressure_mode_and_defaults_on() {
        use crate::cli::parse_console_backpressure_arg;

        assert!(parse_console_backpressure_arg("on").unwrap());
        assert!(parse_console_backpressure_arg(" ON ").unwrap());
        assert!(!parse_console_backpressure_arg("off").unwrap());
        assert!(!parse_console_backpressure_arg("0").unwrap());
        assert!(parse_console_backpressure_arg("maybe").is_err());
        assert!(parse_console_backpressure_arg("").is_err());

        let default = Cli::try_parse_from(["cang"]).expect("a bare launch parses");
        assert!(
            default
                .try_into_runtime_options()
                .expect("valid options")
                .console_backpressure,
            "bounded backpressure is on unless the caller opts out"
        );
        let on = Cli::try_parse_from(["cang", "--console-backpressure=on", "--", "true"])
            .expect("on parses");
        assert!(
            on.try_into_runtime_options()
                .expect("valid options")
                .console_backpressure
        );
        let off = Cli::try_parse_from(["cang", "--console-backpressure=off", "--", "true"])
            .expect("off parses");
        assert!(
            !off.try_into_runtime_options()
                .expect("valid options")
                .console_backpressure
        );
        for bad in ["maybe", ""] {
            assert!(
                Cli::try_parse_from([
                    "cang",
                    &format!("--console-backpressure={bad}"),
                    "--",
                    "true"
                ])
                .is_err(),
                "console-backpressure mode {bad:?} must be rejected"
            );
        }
        let pre = Cli::try_parse_from(["cang", "--console-backpressure=on", "attach", "task-a"])
            .expect("global parse succeeds");
        assert!(
            pre.try_into_action().is_err(),
            "attach cannot select the experiment"
        );
    }

    #[test]
    fn console_backpressure_flag_has_no_environment_alias() {
        use clap::CommandFactory;
        let command = Cli::command();
        let arg = command
            .get_arguments()
            .find(|arg| arg.get_long() == Some("console-backpressure"))
            .expect("console-backpressure flag exists");
        assert!(
            arg.get_env().is_none(),
            "no environment alias may enable the experimental policy"
        );
    }

    #[test]
    fn parses_scx_mode_and_defaults_on() {
        use crate::cli::parse_scx_arg;

        assert!(parse_scx_arg("on").unwrap());
        assert!(!parse_scx_arg("off").unwrap());
        assert!(!parse_scx_arg(" OFF ").unwrap());
        assert!(parse_scx_arg("maybe").is_err());
        assert!(parse_scx_arg("").is_err());

        let default = Cli::try_parse_from(["cang"]).expect("a bare launch parses");
        assert!(
            default
                .try_into_runtime_options()
                .expect("valid options")
                .scx_enabled,
            "the scheduler is on unless the caller says off"
        );
        let off = Cli::try_parse_from(["cang", "--scx=off"]).expect("off parses");
        assert!(
            !off.try_into_runtime_options()
                .expect("valid options")
                .scx_enabled
        );
    }

    #[test]
    fn parses_single_runtime_options_without_subcommand() {
        let cli = Cli::try_parse_from([
            "cang",
            "--rootfs-backend",
            "fuse-overlay",
            "--mem",
            "8",
            "--guest-init",
            "./cang-guest-init",
            "--preserve-debug",
            "--root",
            "--profile",
            "--debug",
        ])
        .expect("single runtime options should parse");
        let options = cli.try_into_runtime_options().expect("valid options");

        assert_eq!(options.rootfs_backend, Some(TaskRootfsBackend::FuseOverlay));
        assert_eq!(options.container_store_backend, None);
        assert_eq!(options.mem_gib, Some(8));
        assert_eq!(
            options.guest_init.as_deref(),
            Some("./cang-guest-init".as_ref())
        );
        assert!(options.preserve_debug);
        assert!(!options.freeze_record);
        assert!(options.root);
        assert!(!options.daemon);
        assert_eq!(options.seccomp, None);
        assert_eq!(options.landlock, None);
        assert!(options.new_perms.is_empty());
        assert!(options.profile);
        assert!(options.debug);
        assert_eq!(options.pty, PtyOptions::DEFAULT);
        assert!(!options.pty.suppress_focus_input);
        assert!(options.pty.focus_report_guard);
        assert_eq!(options.network_mode, NetworkMode::Passt);
        assert!(options.publish.is_empty());
        assert!(options.volumes.is_empty());
        assert_eq!(options.log_settings.level, LogLevel::Debug);
        assert!(options.guest_command.is_empty());
    }

    #[test]
    fn parses_attach_subcommand() {
        let cli =
            Cli::try_parse_from(["cang", "attach", "workspace-123"]).expect("attach should parse");
        let alias =
            Cli::try_parse_from(["cang", "a", "workspace-123"]).expect("a alias should parse");

        assert!(matches!(
            cli.try_into_action().expect("valid action"),
            crate::cli::CliAction::Attach { task_id, .. } if task_id == "workspace-123"
        ));
        assert!(matches!(
            alias.try_into_action().expect("valid action"),
            crate::cli::CliAction::Attach { task_id, .. } if task_id == "workspace-123"
        ));
    }

    #[test]
    fn parses_attach_force_flag() {
        let cli = Cli::try_parse_from(["cang", "attach", "--force", "workspace-123"])
            .expect("attach --force should parse");
        let alias = Cli::try_parse_from(["cang", "a", "--force", "workspace-123"])
            .expect("a --force should parse");

        assert!(matches!(
            cli.try_into_action().expect("valid action"),
            crate::cli::CliAction::Attach {
                task_id,
                force: true,
                ..
            } if task_id == "workspace-123"
        ));
        assert!(matches!(
            alias.try_into_action().expect("valid action"),
            crate::cli::CliAction::Attach {
                task_id,
                force: true,
                ..
            } if task_id == "workspace-123"
        ));
    }

    #[test]
    fn exec_requires_task_and_command() {
        let err = Cli::try_parse_from(["cang", "exec"])
            .expect_err("exec without task and command should fail");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);

        let err = Cli::try_parse_from(["cang", "exec", "task-a"])
            .expect_err("exec without command should fail");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn exec_parses_trailing_command_arguments() {
        let cli = Cli::try_parse_from([
            "cang",
            "exec",
            "task-a",
            "--",
            "printf",
            "--format=%s",
            "hello world",
        ])
        .expect("exec should parse");

        assert!(matches!(
            cli.try_into_action().expect("valid action"),
            crate::cli::CliAction::Exec { task_id, command, .. }
                if task_id == "task-a"
                    && command == ["printf", "--format=%s", "hello world"]
        ));
    }

    #[test]
    fn doctor_subcommand_parses() {
        let action = Cli::try_parse_from(["cang", "doctor"])
            .expect("doctor should parse")
            .try_into_action()
            .expect("valid action");

        assert!(matches!(
            action,
            crate::cli::CliAction::Doctor { task: None, .. }
        ));
    }

    #[test]
    fn doctor_task_freeze_triage_parses() {
        let action = Cli::try_parse_from(["cang", "doctor", "task-123", "--timeout-secs", "30"])
            .expect("doctor TASK should parse")
            .try_into_action()
            .expect("valid action");

        assert!(matches!(
            action,
            crate::cli::CliAction::Doctor {
                task: Some(t),
                timeout_secs: Some(30),
                ..
            } if t == "task-123"
        ));
    }

    #[test]
    fn doctor_timeout_without_task_is_refused() {
        let cli = Cli::try_parse_from(["cang", "doctor", "--timeout-secs", "30"])
            .expect("clap parses flag surface");
        assert!(cli.try_into_action().is_err());
    }

    #[test]
    fn waypipe_capability_without_initial_target_parses() {
        let options = Cli::try_parse_from(["cang", "--waypipe"])
            .expect("valueless Waypipe capability should parse")
            .try_into_runtime_options()
            .expect("valid options");

        assert_eq!(options.waypipe, Some(None));
    }

    #[test]
    fn valueless_waypipe_exec_reuses_running_server() {
        let cli = Cli::try_parse_from([
            "cang",
            "--waypipe",
            "exec",
            "task-a",
            "--",
            "gui-application",
        ])
        .expect("valueless Waypipe exec should parse");

        assert!(matches!(
            cli.try_into_action().expect("valid action"),
            crate::cli::CliAction::Exec { task_id, command, waypipe, .. }
                if task_id == "task-a"
                    && command == ["gui-application"]
                    && waypipe == Some(None)
        ));
    }

    #[test]
    fn valued_waypipe_exec_replaces_running_server() {
        let cli = Cli::try_parse_from([
            "cang",
            "--waypipe=/tmp/waypipe-client.sock",
            "exec",
            "task-a",
            "--",
            "gui-application",
        ])
        .expect("valued Waypipe exec should parse");

        assert!(matches!(
            cli.try_into_action().expect("valid action"),
            crate::cli::CliAction::Exec { task_id, command, waypipe, .. }
                if task_id == "task-a"
                    && command == ["gui-application"]
                    && waypipe == Some(Some(PathBuf::from("/tmp/waypipe-client.sock")))
        ));
    }
    #[test]
    fn parses_daemon_runtime_option() {
        let cli =
            Cli::try_parse_from(["cang", "--daemon"]).expect("daemon runtime option should parse");
        let options = cli.try_into_runtime_options().expect("valid options");

        assert!(options.daemon);
    }

    #[test]
    fn parses_pty_runtime_modes() {
        for (arg, expected) in [
            (
                "normalize",
                PtyOptions {
                    mode: PtyMode::Normalized,
                    trace: false,
                    suppress_focus_input: false,
                    focus_report_guard: true,
                },
            ),
            (
                "raw",
                PtyOptions {
                    mode: PtyMode::RawPassthrough,
                    trace: false,
                    suppress_focus_input: false,
                    focus_report_guard: true,
                },
            ),
            (
                "normalize,trace",
                PtyOptions {
                    mode: PtyMode::Normalized,
                    trace: true,
                    suppress_focus_input: false,
                    focus_report_guard: true,
                },
            ),
            (
                "trace",
                PtyOptions {
                    mode: PtyMode::Normalized,
                    trace: true,
                    suppress_focus_input: false,
                    focus_report_guard: true,
                },
            ),
            (
                "raw,trace",
                PtyOptions {
                    mode: PtyMode::RawPassthrough,
                    trace: true,
                    suppress_focus_input: false,
                    focus_report_guard: true,
                },
            ),
            (
                "normalize,no-focus-input",
                PtyOptions {
                    mode: PtyMode::Normalized,
                    trace: false,
                    suppress_focus_input: true,
                    focus_report_guard: true,
                },
            ),
            (
                "no-focus-input",
                PtyOptions {
                    mode: PtyMode::Normalized,
                    trace: false,
                    suppress_focus_input: true,
                    focus_report_guard: true,
                },
            ),
            (
                "trace,no-focus-input",
                PtyOptions {
                    mode: PtyMode::Normalized,
                    trace: true,
                    suppress_focus_input: true,
                    focus_report_guard: true,
                },
            ),
            (
                "raw,no-focus-input,trace",
                PtyOptions {
                    mode: PtyMode::RawPassthrough,
                    trace: true,
                    suppress_focus_input: true,
                    focus_report_guard: true,
                },
            ),
            (
                "focus-report-guard",
                PtyOptions {
                    mode: PtyMode::Normalized,
                    trace: false,
                    suppress_focus_input: false,
                    focus_report_guard: true,
                },
            ),
            (
                "trace,focus-report-guard",
                PtyOptions {
                    mode: PtyMode::Normalized,
                    trace: true,
                    suppress_focus_input: false,
                    focus_report_guard: true,
                },
            ),
            (
                "raw,focus-report-guard,trace",
                PtyOptions {
                    mode: PtyMode::RawPassthrough,
                    trace: true,
                    suppress_focus_input: false,
                    focus_report_guard: true,
                },
            ),
            (
                "normalize,no-focus-input,focus-report-guard",
                PtyOptions {
                    mode: PtyMode::Normalized,
                    trace: false,
                    suppress_focus_input: true,
                    focus_report_guard: true,
                },
            ),
        ] {
            let options = Cli::try_parse_from(["cang", "--pty", arg])
                .expect("pty mode should parse")
                .try_into_runtime_options()
                .expect("valid options");

            assert_eq!(options.pty, expected);
        }
    }

    #[test]
    fn rejects_malformed_pty_runtime_modes() {
        for arg in [
            "",
            "raw,normalize",
            "normalize,raw",
            "raw,raw",
            "trace,trace",
            "raw,trace,trace",
            "normalize,no-focus-input,no-focus-input",
            "no-focus-input,no-focus-input",
            "focus-report-guard,focus-report-guard",
            "focus-startup-guard",
            "raw,",
            ",raw",
            "passthrough",
        ] {
            let err =
                Cli::try_parse_from(["cang", "--pty", arg]).expect_err("bad pty mode should fail");
            assert!(matches!(
                err.kind(),
                clap::error::ErrorKind::ValueValidation | clap::error::ErrorKind::InvalidValue
            ));
        }
    }

    #[test]
    fn rejects_removed_pty_raw_passthrough_flag() {
        let err = Cli::try_parse_from(["cang", "--pty-raw-passthrough"])
            .expect_err("removed raw passthrough flag should fail");

        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn pty_option_is_inert_for_attach_subcommand() {
        let cli = Cli::try_parse_from(["cang", "--pty", "raw,trace", "attach", "workspace-123"])
            .expect("pty option stays parse-compatible for attach");

        assert!(matches!(
            cli.try_into_action().expect("valid action"),
            crate::cli::CliAction::Attach { task_id, .. } if task_id == "workspace-123"
        ));
    }

    #[test]
    fn daemon_is_inert_for_management_subcommands() {
        let cli = Cli::try_parse_from(["cang", "--daemon", "ps"])
            .expect("daemon stays parse-compatible for management commands");

        assert!(matches!(
            cli.try_into_action().expect("valid action"),
            crate::cli::CliAction::Ps { .. }
        ));
    }

    #[test]
    fn parses_landlock_runtime_modes() {
        for (value, expected) in [
            ("all", LandlockMode::All),
            ("relax", LandlockMode::Relax),
            ("best-effort", LandlockMode::BestEffort),
            ("off", LandlockMode::Off),
        ] {
            let actual = Cli::try_parse_from(["cang", "--landlock", value])
                .expect("landlock mode should parse")
                .try_into_runtime_options()
                .expect("valid options")
                .landlock;
            assert_eq!(actual, Some(expected));
        }
    }

    #[test]
    fn rejects_malformed_landlock_runtime_modes() {
        for value in ["", "audit", "default", "best_effort", "enforce"] {
            let err = Cli::try_parse_from(["cang", "--landlock", value])
                .expect_err("bad landlock mode should fail");
            assert!(matches!(
                err.kind(),
                clap::error::ErrorKind::ValueValidation | clap::error::ErrorKind::InvalidValue
            ));
        }
    }

    #[test]
    fn parses_seccomp_runtime_modes() {
        let audit = Cli::try_parse_from(["cang", "--seccomp", "audit:/tmp/trace.jsonl"])
            .expect("audit seccomp should parse")
            .try_into_runtime_options()
            .expect("valid options")
            .seccomp;
        assert_eq!(
            audit,
            Some(SeccompMode::Audit(AuditMode::Full {
                trace_path: "/tmp/trace.jsonl".into(),
            }))
        );

        let trace_alias = Cli::try_parse_from(["cang", "--seccomp", "trace:/tmp/trace.jsonl"])
            .expect("trace alias should parse")
            .try_into_runtime_options()
            .expect("valid options")
            .seccomp;
        assert_eq!(
            trace_alias,
            Some(SeccompMode::Audit(AuditMode::Full {
                trace_path: "/tmp/trace.jsonl".into(),
            }))
        );

        let gap_audit = Cli::try_parse_from([
            "cang",
            "--seccomp",
            "audit:/tmp/baseline.json:/tmp/denied.jsonl",
        ])
        .expect("gap audit seccomp should parse")
        .try_into_runtime_options()
        .expect("valid options")
        .seccomp;
        assert_eq!(
            gap_audit,
            Some(SeccompMode::Audit(AuditMode::Gap {
                baseline_policy_path: "/tmp/baseline.json".into(),
                trace_path: "/tmp/denied.jsonl".into(),
            }))
        );

        let trace_gap_alias = Cli::try_parse_from([
            "cang",
            "--seccomp",
            "trace:/tmp/baseline.json:/tmp/denied.jsonl",
        ])
        .expect("trace gap alias should parse")
        .try_into_runtime_options()
        .expect("valid options")
        .seccomp;
        assert_eq!(
            trace_gap_alias,
            Some(SeccompMode::Audit(AuditMode::Gap {
                baseline_policy_path: "/tmp/baseline.json".into(),
                trace_path: "/tmp/denied.jsonl".into(),
            }))
        );

        let default_gap_audit =
            Cli::try_parse_from(["cang", "--seccomp", "audit-default:/tmp/denied.jsonl"])
                .expect("default gap audit seccomp should parse")
                .try_into_runtime_options()
                .expect("valid options")
                .seccomp;
        assert_eq!(
            default_gap_audit,
            Some(SeccompMode::Audit(AuditMode::DefaultGap {
                trace_path: "/tmp/denied.jsonl".into(),
            }))
        );

        let default_trace_alias =
            Cli::try_parse_from(["cang", "--seccomp", "trace-default:/tmp/denied.jsonl"])
                .expect("default trace alias should parse")
                .try_into_runtime_options()
                .expect("valid options")
                .seccomp;
        assert_eq!(
            default_trace_alias,
            Some(SeccompMode::Audit(AuditMode::DefaultGap {
                trace_path: "/tmp/denied.jsonl".into(),
            }))
        );

        let enforce = Cli::try_parse_from(["cang", "--seccomp", "enforce:/tmp/policy.json"])
            .expect("enforce seccomp should parse")
            .try_into_runtime_options()
            .expect("valid options")
            .seccomp;
        assert_eq!(
            enforce,
            Some(SeccompMode::Enforce {
                policy_path: "/tmp/policy.json".into(),
            })
        );
    }

    #[test]
    fn seccomp_rejects_malformed_runtime_modes() {
        for args in [
            ["cang", "--seccomp", ""],
            ["cang", "--seccomp", "audit:"],
            ["cang", "--seccomp", "audit::trace.jsonl"],
            ["cang", "--seccomp", "audit:policy.json:"],
            ["cang", "--seccomp", "audit:policy.json:trace.jsonl:extra"],
            ["cang", "--seccomp", "audit-default:"],
            ["cang", "--seccomp", "audit-default:policy.json:trace.jsonl"],
            ["cang", "--seccomp", "trace-default:"],
            ["cang", "--seccomp", "enforce:"],
            ["cang", "--seccomp", "enforce:/tmp/policy.json:extra"],
            ["cang", "--seccomp", "default"],
            ["cang", "--seccomp", "log:/tmp/trace.jsonl"],
        ] {
            let err = Cli::try_parse_from(args).expect_err("bad seccomp mode should fail");
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        }
    }

    #[test]
    fn parses_seccomp_synthesize_subcommand() {
        let cli = Cli::try_parse_from([
            "cang",
            "seccomp",
            "synthesize",
            "--input",
            "trace.jsonl",
            "--output",
            "policy.json",
        ])
        .expect("seccomp synthesize command should parse");

        assert!(matches!(
            cli.try_into_action().expect("valid action"),
            crate::cli::CliAction::Seccomp { .. }
        ));
    }

    #[test]
    fn parses_seccomp_extend_subcommand() {
        let cli = Cli::try_parse_from([
            "cang",
            "seccomp",
            "extend",
            "--policy",
            "baseline.json",
            "--trace",
            "denied.jsonl",
            "--output",
            "updated.json",
        ])
        .expect("seccomp extend command should parse");

        match cli.try_into_action().expect("valid action") {
            crate::cli::CliAction::Seccomp {
                command:
                    SeccompCommand::Extend {
                        policy,
                        default_policy,
                        trace,
                        output,
                    },
                ..
            } => {
                assert_eq!(policy, Some(PathBuf::from("baseline.json")));
                assert!(!default_policy);
                assert_eq!(trace, PathBuf::from("denied.jsonl"));
                assert_eq!(output, PathBuf::from("updated.json"));
            }
            other => panic!("expected seccomp extend action, got {other:?}"),
        }
    }

    #[test]
    fn parses_seccomp_extend_default_policy_subcommand() {
        let cli = Cli::try_parse_from([
            "cang",
            "seccomp",
            "extend",
            "--default-policy",
            "--trace",
            "denied.jsonl",
            "--output",
            "updated.json",
        ])
        .expect("seccomp extend default policy command should parse");

        match cli.try_into_action().expect("valid action") {
            crate::cli::CliAction::Seccomp {
                command:
                    SeccompCommand::Extend {
                        policy,
                        default_policy,
                        trace,
                        output,
                    },
                ..
            } => {
                assert_eq!(policy, None);
                assert!(default_policy);
                assert_eq!(trace, PathBuf::from("denied.jsonl"));
                assert_eq!(output, PathBuf::from("updated.json"));
            }
            other => panic!("expected seccomp extend action, got {other:?}"),
        }
    }

    #[test]
    fn seccomp_extend_requires_exactly_one_baseline_source() {
        let missing = Cli::try_parse_from([
            "cang",
            "seccomp",
            "extend",
            "--trace",
            "denied.jsonl",
            "--output",
            "updated.json",
        ])
        .expect_err("extend without a baseline source should fail");
        assert_eq!(
            missing.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );

        let conflict = Cli::try_parse_from([
            "cang",
            "seccomp",
            "extend",
            "--policy",
            "baseline.json",
            "--default-policy",
            "--trace",
            "denied.jsonl",
            "--output",
            "updated.json",
        ])
        .expect_err("extend with both baseline sources should fail");
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn tsi_flag_selects_tsi_network_mode() {
        let cli = Cli::try_parse_from(["cang", "--tsi"]).expect("tsi flag should parse");
        let options = cli.try_into_runtime_options().expect("valid options");

        assert_eq!(options.network_mode, NetworkMode::Tsi);
    }

    #[test]
    fn pulse_server_accepts_ip_socket_addresses_and_canonicalizes_them() {
        let ipv4 = Cli::try_parse_from(["cang", "--pulse=tcp:192.0.2.10:4713"])
            .expect("IPv4 Pulse endpoint should parse")
            .try_into_runtime_options()
            .expect("valid options");
        let ipv6 = Cli::try_parse_from(["cang", "--pulse=tcp:[2001:db8::10]:4713"])
            .expect("IPv6 Pulse endpoint should parse")
            .try_into_runtime_options()
            .expect("valid options");

        assert_eq!(
            ipv4.pulse
                .expect("Pulse endpoint should be present")
                .direct_env_value()
                .as_deref(),
            Some("tcp:192.0.2.10:4713")
        );
        assert_eq!(
            ipv6.pulse
                .expect("Pulse endpoint should be present")
                .direct_env_value()
                .as_deref(),
            Some("tcp:[2001:db8::10]:4713")
        );
    }

    #[test]
    fn pulse_server_accepts_host_loopback_bridge_spellings() {
        for value in ["tcp:localhost:4714", "tcp:127.0.0.1:4714"] {
            let options = Cli::try_parse_from(["cang", &format!("--pulse={value}")])
                .expect("host-loopback Pulse endpoint should parse")
                .try_into_runtime_options()
                .expect("valid options");
            assert_eq!(
                options
                    .pulse
                    .expect("Pulse endpoint should be present")
                    .host_loopback_port(),
                Some(4714)
            );
        }
    }

    #[test]
    fn pulse_server_coexists_with_tsi() {
        let options = Cli::try_parse_from(["cang", "--tsi", "--pulse=tcp:127.0.0.1:4713"])
            .expect("Pulse endpoint should coexist with TSI")
            .try_into_runtime_options()
            .expect("valid options");

        assert_eq!(options.network_mode, NetworkMode::Tsi);
        assert_eq!(
            options
                .pulse
                .expect("Pulse endpoint should be present")
                .host_loopback_port(),
            Some(4713)
        );
    }

    #[test]
    fn pulse_server_rejects_invalid_endpoints() {
        for value in [
            "udp:192.0.2.10:4713",
            "tcp:pulse.example.test:4713",
            "tcp:192.0.2.10",
            "tcp:192.0.2.10:0",
            "tcp:2001:db8::10:4713",
            "/run/user/1000/pulse/native",
        ] {
            let error = Cli::try_parse_from(["cang", &format!("--pulse={value}")])
                .expect_err("invalid Pulse endpoint should fail");

            assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
        }
    }

    #[test]
    fn passt_flag_is_removed() {
        let err =
            Cli::try_parse_from(["cang", "--passt"]).expect_err("removed passt flag should fail");

        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn new_perms_flag_parses_supported_values() {
        let cli = Cli::try_parse_from([
            "cang",
            "--new-perms=perf,bpf,sys-admin,io-uring,net-admin,net-raw,bpf,sys-admin",
        ])
        .expect("new permissions should parse");
        let options = cli.try_into_runtime_options().expect("valid options");

        assert_eq!(
            options.new_perms.to_string(),
            "io-uring,net-admin,net-raw,bpf,perf,sys-admin"
        );
    }

    #[test]
    fn new_perms_flag_rejects_unknown_and_empty_values() {
        for value in ["", "io-uring,,perf", "mount-admin"] {
            let error = Cli::try_parse_from(["cang", &format!("--new-perms={value}")])
                .expect_err("invalid new permissions should fail");

            assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
        }
    }

    #[test]
    fn permissions_flag_is_rejected() {
        let error = Cli::try_parse_from(["cang", "--permissions=net-raw"])
            .expect_err("removed permissions flag should fail");

        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn removed_guest_permission_flags_fail() {
        for flag in ["--io-uring", "--perf"] {
            let error = Cli::try_parse_from(["cang", flag])
                .expect_err("removed permission flag should fail");

            assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }

    #[test]
    fn workspace_and_waypipe_flags_parse_independently() {
        let cli = Cli::try_parse_from([
            "cang",
            "--workspace=/home/dev/foo",
            "--waypipe=/tmp/cang-waypipe.sock",
            "--",
            "gui-application",
        ])
        .expect("workspace and waypipe flags should parse");
        let options = cli.try_into_runtime_options().expect("valid options");

        assert_eq!(options.workspace, Some(PathBuf::from("/home/dev/foo")));
        assert_eq!(
            options.waypipe,
            Some(Some(PathBuf::from("/tmp/cang-waypipe.sock")))
        );
        assert_eq!(options.guest_command, ["gui-application"]);
    }

    #[test]
    fn workspace_flag_is_independent_of_waypipe() {
        let cli = Cli::try_parse_from(["cang", "--workspace=/home/dev/foo"])
            .expect("workspace flag should parse without waypipe");
        let options = cli.try_into_runtime_options().expect("valid options");

        assert_eq!(options.workspace, Some(PathBuf::from("/home/dev/foo")));
        assert_eq!(options.waypipe, None);
    }

    #[test]
    fn workspace_and_waypipe_flags_require_absolute_nonempty_paths() {
        for args in [
            vec!["cang", "--workspace", ""],
            vec!["cang", "--workspace", "relative"],
            vec!["cang", "--waypipe="],
            vec!["cang", "--waypipe=relative.sock"],
        ] {
            let err = Cli::try_parse_from(args).expect_err("invalid path should fail");

            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        }
    }
}

#[test]
fn waypipe_flag_conflicts_with_local_wayland_but_accepts_drm() {
    let err = Cli::try_parse_from(["cang", "--waypipe=/tmp/waypipe.sock", "--wayland"])
        .expect_err("waypipe and local Wayland should conflict");
    assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);

    let cli = Cli::try_parse_from(["cang", "--waypipe=/tmp/waypipe.sock", "--gpu=drm"])
        .expect("waypipe and DRM should parse");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert_eq!(options.gpu_mode, GpuMode::Drm);
    assert_eq!(
        options.waypipe,
        Some(Some(PathBuf::from("/tmp/waypipe.sock")))
    );
}

#[test]
fn publish_flag_is_repeatable() {
    let cli = Cli::try_parse_from(["cang", "-p", "8080:80", "--publish", "8443:443"])
        .expect("publish flags should parse");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert_eq!(options.publish, ["8080:80", "8443:443"]);
}

#[test]
fn volume_flag_is_repeatable_and_parses_access_modes() {
    let cli = Cli::try_parse_from([
        "cang",
        "-v",
        "/host/dir:/guest/dir",
        "--volume",
        "/host/file:/guest/file:ro",
        "-v",
        "/host/cache:/home/dev/cache:rw",
    ])
    .expect("volume flags should parse");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert_eq!(
        options.volumes,
        [
            VolumeSpec {
                source: "/host/dir".into(),
                target: "/guest/dir".to_owned(),
                read_only: false,
            },
            VolumeSpec {
                source: "/host/file".into(),
                target: "/guest/file".to_owned(),
                read_only: true,
            },
            VolumeSpec {
                source: "/host/cache".into(),
                target: "/home/dev/cache".to_owned(),
                read_only: false,
            },
        ]
    );
}

#[test]
fn volume_rejects_empty_or_unsupported_specs() {
    for args in [
        ["cang", "-v", ""],
        ["cang", "-v", "/host-only"],
        ["cang", "-v", ":/guest"],
        ["cang", "-v", "/host:"],
        ["cang", "-v", "/host:/guest:z"],
        ["cang", "-v", "/host:/guest:"],
        ["cang", "-v", "/host:/guest:ro:rshared"],
    ] {
        let err = Cli::try_parse_from(args).expect_err("volume spec should fail");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }
}

#[test]
fn publish_rejects_empty_spec() {
    let empty_err = Cli::try_parse_from(["cang", "-p", ""]).expect_err("empty publish should fail");
    let whitespace_err =
        Cli::try_parse_from(["cang", "--publish", "   "]).expect_err("blank publish should fail");

    assert_eq!(empty_err.kind(), clap::error::ErrorKind::ValueValidation);
    assert_eq!(
        whitespace_err.kind(),
        clap::error::ErrorKind::ValueValidation
    );
}

#[test]
fn parses_allocator_modes() {
    for (value, expected) in [
        ("mimalloc", AllocatorMode::Mimalloc),
        ("hardened", AllocatorMode::Hardened),
        ("glibc", AllocatorMode::Glibc),
    ] {
        let cli =
            Cli::try_parse_from(["cang", "--alloc", value]).expect("allocator mode should parse");

        assert_eq!(
            cli.try_into_runtime_options()
                .expect("valid options")
                .allocator,
            expected
        );
    }
}

#[test]
fn allocator_defaults_to_mimalloc() {
    let options = Cli::try_parse_from(["cang"])
        .expect("default CLI should parse")
        .try_into_runtime_options()
        .expect("valid options");

    assert_eq!(options.allocator, AllocatorMode::Mimalloc);
}

#[test]
fn rejects_unknown_allocator_mode() {
    let err = Cli::try_parse_from(["cang", "--alloc", "jemalloc"])
        .expect_err("unknown allocator should fail");

    assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
}

#[test]
fn allocator_is_inert_for_management_subcommands() {
    let cli = Cli::try_parse_from(["cang", "--alloc", "glibc", "images", "list"])
        .expect("allocator stays parse-compatible for management commands");

    match cli.try_into_action().expect("valid action") {
        crate::cli::CliAction::Images { command, .. } => {
            assert_eq!(command, crate::cli::ImagesCommand::List)
        }
        other => panic!("expected images action, got {other:?}"),
    }
}

#[test]
fn parses_explicit_guest_command_after_delimiter() {
    let cli = Cli::try_parse_from(["cang", "--", "bash", "-lc", "echo ok"])
        .expect("guest command should parse after delimiter");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert_eq!(options.guest_command, ["bash", "-lc", "echo ok"]);
}

#[test]
fn publish_preserves_guest_command() {
    let cli = Cli::try_parse_from(["cang", "-p", "8080:80", "--", "bash", "-lc", "echo ok"])
        .expect("publish and command should parse");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert_eq!(options.publish, ["8080:80"]);
    assert!(options.volumes.is_empty());
    assert_eq!(options.guest_command, ["bash", "-lc", "echo ok"]);
}

#[test]
fn parses_explicit_guest_command_after_options_and_delimiter() {
    let cli = Cli::try_parse_from([
        "cang",
        "--guest-init",
        "/tmp/cang-guest-init",
        "--log-level",
        "debug",
        "--profile",
        "--",
        "sh",
        "/workspace/probe.sh",
    ])
    .expect("guest command should parse after options and delimiter");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert_eq!(
        options.guest_init.as_deref(),
        Some("/tmp/cang-guest-init".as_ref())
    );
    assert_eq!(options.log_settings.level, LogLevel::Debug);
    assert!(options.profile);
    assert_eq!(options.guest_command, ["sh", "/workspace/probe.sh"]);
}

#[test]
fn parses_decode_launch_conf_subcommand() {
    let cli = Cli::try_parse_from(["cang", "decode-launch-conf", "/tmp/launch.conf"])
        .expect("decode subcommand should parse");

    assert_eq!(
        cli.try_into_action().expect("valid action"),
        crate::cli::CliAction::DecodeLaunchConf {
            path: "/tmp/launch.conf".into(),
        }
    );
}

#[test]
fn decode_launch_conf_is_not_confused_with_guest_command() {
    let cli = Cli::try_parse_from(["cang", "--", "decode-launch-conf", "/tmp/launch.conf"])
        .expect("delimited words should remain a guest command");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert_eq!(
        options.guest_command,
        ["decode-launch-conf", "/tmp/launch.conf"]
    );
}

#[test]
fn a_bare_word_is_the_workspace_disk_not_a_guest_command() {
    let options = Cli::try_parse_from(["cang", "microvm"])
        .expect("a bare word is the positional workspace disk")
        .try_into_runtime_options()
        .expect("valid options");

    assert_eq!(options.workspace_disk, Some(PathBuf::from("microvm")));
    assert_eq!(
        options.guest_command,
        Vec::<String>::new(),
        "guest commands still need an explicit delimiter"
    );
}

#[test]
fn image_env_uses_cang_prefix() {
    let cli =
        Cli::try_parse_from(["cang", "--image", "example/cang:dev"]).expect("image should parse");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert_eq!(options.image.as_deref(), Some("example/cang:dev"));
}

#[test]
fn pull_latest_records_canonical_refresh_intent() {
    let cli = Cli::try_parse_from(["cang", "--pull-latest"]).expect("pull flag should parse");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert!(options.pull_latest);
    assert_eq!(options.image, None);
}

#[test]
fn image_and_pull_latest_are_mutually_exclusive() {
    let err = Cli::try_parse_from(["cang", "--image", "example/cang:dev", "--pull-latest"])
        .expect_err("explicit image and canonical refresh should conflict");

    assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
}

#[test]
fn rootfs_backend_rejects_removed_values() {
    let auto_err = Cli::try_parse_from(["cang", "--rootfs-backend", "auto"])
        .expect_err("auto backend should fail");
    let reflink_err = Cli::try_parse_from(["cang", "--rootfs-backend", "reflink"])
        .expect_err("reflink backend should fail");

    assert_eq!(auto_err.kind(), clap::error::ErrorKind::ValueValidation);
    assert_eq!(reflink_err.kind(), clap::error::ErrorKind::ValueValidation);
}

#[test]
fn container_store_backend_accepts_raw_disk_only() {
    let raw = Cli::try_parse_from(["cang", "--container-store", "raw-disk"])
        .expect("raw disk container store should parse")
        .try_into_runtime_options()
        .expect("valid options");

    assert_eq!(
        raw.container_store_backend,
        Some(ContainerStoreBackend::RawDisk)
    );
}

#[test]
fn container_store_backend_rejects_invalid_values() {
    let bind_err = Cli::try_parse_from(["cang", "--container-store", "bind"])
        .expect_err("bind container store should fail");
    let err = Cli::try_parse_from(["cang", "--container-store", "auto"])
        .expect_err("unknown container store should fail");

    assert_eq!(bind_err.kind(), clap::error::ErrorKind::ValueValidation);
    assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
}

#[test]
fn legacy_storage_flag_is_not_accepted() {
    let err = Cli::try_parse_from(["cang", "--storage", "auto"])
        .expect_err("storage flag should not exist");

    assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
}

#[test]
fn parses_explicit_log_level() {
    let cli =
        Cli::try_parse_from(["cang", "--log-level", "trace"]).expect("log level should parse");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert_eq!(options.log_settings.level, LogLevel::Trace);
}

#[test]
fn rejects_invalid_log_level() {
    let err = Cli::try_parse_from(["cang", "--log-level", "verbose"])
        .expect_err("unknown log level should fail");

    assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
}

#[test]
fn explicit_log_level_overrides_debug_compatibility() {
    let cli = Cli::try_parse_from(["cang", "--debug", "--log-level", "info"])
        .expect("log level should parse");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert!(options.debug);
    assert_eq!(options.log_settings.level, LogLevel::Info);
}

#[test]
fn memory_must_be_positive_gib() {
    let err = Cli::try_parse_from(["cang", "--mem", "0"]).expect_err("zero memory should fail");

    assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
}
#[test]
fn parses_images_sync_subcommand() {
    let cli = Cli::try_parse_from(["cang", "images", "sync", "ghcr.io/example/cang:dev"])
        .expect("images sync should parse");

    match cli.try_into_action().expect("valid action") {
        crate::cli::CliAction::Images { command, .. } => assert_eq!(
            command,
            crate::cli::ImagesCommand::Sync {
                reference: "ghcr.io/example/cang:dev".to_owned()
            }
        ),
        other => panic!("expected images action, got {other:?}"),
    }
}

#[test]
fn parses_images_list_and_remove_subcommands() {
    let list = Cli::try_parse_from(["cang", "images", "list"]).expect("images list should parse");
    let remove = Cli::try_parse_from(["cang", "images", "remove", "sha256-feedface"])
        .expect("images remove should parse");
    let dry_run = Cli::try_parse_from(["cang", "images", "remove", "--dry-run", "sha256-feedface"])
        .expect("images remove dry-run should parse");

    match list.try_into_action().expect("valid action") {
        crate::cli::CliAction::Images { command, .. } => {
            assert_eq!(command, crate::cli::ImagesCommand::List);
        }
        other => panic!("expected images list action, got {other:?}"),
    }
    match remove.try_into_action().expect("valid action") {
        crate::cli::CliAction::Images { command, .. } => assert_eq!(
            command,
            crate::cli::ImagesCommand::Remove {
                dry_run: false,
                target: "sha256-feedface".to_owned()
            }
        ),
        other => panic!("expected images remove action, got {other:?}"),
    }
    match dry_run.try_into_action().expect("valid action") {
        crate::cli::CliAction::Images { command, .. } => assert_eq!(
            command,
            crate::cli::ImagesCommand::Remove {
                dry_run: true,
                target: "sha256-feedface".to_owned()
            }
        ),
        other => panic!("expected images remove dry-run action, got {other:?}"),
    }
}

#[test]
fn images_remove_help_mentions_dry_run() {
    let err =
        Cli::try_parse_from(["cang", "images", "remove", "--help"]).expect_err("help should exit");
    let rendered = err.to_string();

    assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    assert!(rendered.contains("--dry-run"));
    assert!(rendered.contains("without mutating either"));
}

#[test]
fn images_import_cli_accepts_required_archive_and_optional_name() {
    let named = Cli::try_parse_from([
        "cang",
        "images",
        "import",
        "/tmp/image.tar.gz",
        "--name",
        "localhost/cang:latest",
    ])
    .expect("images import with --name should parse");
    match named.try_into_action().expect("valid action") {
        crate::cli::CliAction::Images { command, .. } => assert_eq!(
            command,
            crate::cli::ImagesCommand::Import {
                archive: PathBuf::from("/tmp/image.tar.gz"),
                name: Some("localhost/cang:latest".to_owned()),
            }
        ),
        other => panic!("expected images import action, got {other:?}"),
    }
    let unnamed = Cli::try_parse_from(["cang", "images", "import", "/tmp/image.tar.gz"])
        .expect("images import without --name should parse");
    match unnamed.try_into_action().expect("valid action") {
        crate::cli::CliAction::Images { command, .. } => assert_eq!(
            command,
            crate::cli::ImagesCommand::Import {
                archive: PathBuf::from("/tmp/image.tar.gz"),
                name: None,
            }
        ),
        other => panic!("expected images import action, got {other:?}"),
    }
}

#[test]
fn unshare_cli_requires_command_after_separator_and_keeps_argv_direct() {
    let parsed = Cli::try_parse_from(["cang", "unshare", "--", "echo", "a; touch /tmp/x"])
        .expect("cang unshare -- command should parse");
    match parsed.try_into_action().expect("valid action") {
        crate::cli::CliAction::Unshare { command } => assert_eq!(
            command,
            vec![
                std::ffi::OsString::from("echo"),
                std::ffi::OsString::from("a; touch /tmp/x"),
            ]
        ),
        other => panic!("expected unshare action, got {other:?}"),
    }
    assert!(Cli::try_parse_from(["cang", "unshare"]).is_err());
    assert!(Cli::try_parse_from(["cang", "unshare", "--"]).is_err());
}

#[test]
fn parses_task_control_ps_and_kill_subcommands() {
    let ps = Cli::try_parse_from(["cang", "ps"]).expect("ps should parse");
    let kill = Cli::try_parse_from(["cang", "kill", "workspace-1-42"]).expect("kill should parse");

    match ps.try_into_action().expect("valid action") {
        crate::cli::CliAction::Ps { .. } => {}
        other => panic!("expected ps action, got {other:?}"),
    }
    match kill.try_into_action().expect("valid action") {
        crate::cli::CliAction::Kill { task_id, .. } => {
            assert_eq!(task_id, "workspace-1-42");
        }
        other => panic!("expected kill action, got {other:?}"),
    }
}

#[test]
fn parses_tasks_prune_orphan_with_dry_run_and_min_age() {
    let cli = Cli::try_parse_from(["cang", "tasks", "prune", "orphan"])
        .expect("tasks prune orphan should parse");
    match cli.try_into_action().expect("valid action") {
        crate::cli::CliAction::PruneOrphanTasks {
            dry_run,
            min_age_secs,
            ..
        } => {
            assert!(!dry_run);
            assert_eq!(
                min_age_secs,
                crate::runtime::session::task_control::DEFAULT_ORPHAN_MIN_AGE_SECS
            );
        }
        other => panic!("expected prune orphan action, got {other:?}"),
    }

    let cli = Cli::try_parse_from([
        "cang",
        "tasks",
        "prune",
        "orphan",
        "--dry-run",
        "--min-age-secs",
        "0",
    ])
    .expect("dry-run flags should parse");
    match cli.try_into_action().expect("valid action") {
        crate::cli::CliAction::PruneOrphanTasks {
            dry_run,
            min_age_secs,
            ..
        } => {
            assert!(dry_run);
            assert_eq!(min_age_secs, 0);
        }
        other => panic!("expected prune orphan action, got {other:?}"),
    }

    assert!(Cli::try_parse_from(["cang", "tasks", "prune"]).is_err());
    assert!(Cli::try_parse_from(["cang", "tasks"]).is_err());
}

#[test]
fn the_resize_surface_grows_a_named_workspace_image_and_refuses_the_old_spelling() {
    use std::path::PathBuf;

    let grown = Cli::try_parse_from([
        "cang",
        "disk",
        "resize",
        "--workspace-disk",
        "work.raw",
        "96G",
    ])
    .expect("--workspace-disk with a positional size should parse");
    match grown.try_into_action().expect("valid action") {
        crate::cli::CliAction::Disk { command, .. } => assert_eq!(
            command,
            crate::cli::DiskCommand::Resize {
                build: None,
                containers: None,
                workspace_disk: Some(PathBuf::from("work.raw")),
                size: Some("96G".to_owned()),
            }
        ),
        other => panic!("expected disk resize action, got {other:?}"),
    }

    for (argv, expected) in [
        (
            vec!["cang", "disk", "resize", "--build", "100G"],
            "--build is retired",
        ),
        (
            vec!["cang", "disk", "resize", "--workspace-disk", "work.raw"],
            "needs a size",
        ),
        (
            vec!["cang", "disk", "resize", "96G"],
            "or --workspace-disk PATH SIZE",
        ),
    ] {
        let err = Cli::try_parse_from(argv)
            .expect("the flags still parse")
            .try_into_action()
            .expect_err("the surface must refuse");
        let message = format!("{err:#}");
        assert!(
            message.contains(expected),
            "expected {expected:?} in {message:?}"
        );
    }
}

#[test]
fn parses_the_disk_resize_and_reset_subcommands() {
    let both = Cli::try_parse_from([
        "cang",
        "disk",
        "resize",
        "--workspace-disk",
        "work.raw",
        "100G",
        "--containers",
        "128G",
    ])
    .expect("both disks in one invocation should parse");
    let reset = Cli::try_parse_from(["cang", "disk", "reset", "--containers", "--force"])
        .expect("disk reset --containers should parse");

    match both.try_into_action().expect("valid action") {
        crate::cli::CliAction::Disk { command, .. } => assert_eq!(
            command,
            crate::cli::DiskCommand::Resize {
                build: None,
                containers: Some("128G".to_owned()),
                workspace_disk: Some(std::path::PathBuf::from("work.raw")),
                size: Some("100G".to_owned()),
            }
        ),
        other => panic!("expected disk resize action, got {other:?}"),
    }
    match reset.try_into_action().expect("valid action") {
        crate::cli::CliAction::Disk { command, .. } => assert_eq!(
            command,
            crate::cli::DiskCommand::Reset {
                containers: true,
                force: true,
            }
        ),
        other => panic!("expected disk reset action, got {other:?}"),
    }
}

#[test]
fn a_disk_resize_names_at_least_one_disk() {
    let options = Cli::try_parse_from(["cang", "disk", "resize"]).expect("parse");
    let err = options
        .try_into_action()
        .expect_err("a resize that names no disk is refused");
    assert!(format!("{err:#}").contains("--workspace-disk"), "{err:#}");

    let err = Cli::try_parse_from(["cang", "disk", "resize", "--size", "100G"])
        .expect_err("the old per-disk --size spelling is gone");
    assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
}

#[test]
fn parses_the_disk_trim_subcommand_and_defers_the_missing_disk_refusal() {
    let trim = Cli::try_parse_from([
        "cang",
        "disk",
        "trim",
        "--workspace-disk",
        "work.raw",
        "--dry-run",
    ])
    .expect("disk trim should parse");
    match trim.try_into_action().expect("valid action") {
        crate::cli::CliAction::Disk { command, .. } => assert_eq!(
            command,
            crate::cli::DiskCommand::Trim {
                workspace_disk: Some(std::path::PathBuf::from("work.raw")),
                dry_run: true,
            }
        ),
        other => panic!("expected disk trim action, got {other:?}"),
    }

    // The missing flag is a runtime refusal naming --workspace-disk, like nix gc,
    // so validation accepts the bare subcommand.
    let missing = Cli::try_parse_from(["cang", "disk", "trim"]).expect("parse");
    match missing
        .try_into_action()
        .expect("trim is accepted by validate")
    {
        crate::cli::CliAction::Disk { command, .. } => assert_eq!(
            command,
            crate::cli::DiskCommand::Trim {
                workspace_disk: None,
                dry_run: false,
            }
        ),
        other => panic!("expected disk trim action, got {other:?}"),
    }

    let err =
        Cli::try_parse_from(["cang", "disk", "trim", "--help"]).expect_err("help should exit");
    assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    let rendered = err.to_string();
    assert!(rendered.contains("--workspace-disk"));
    assert!(rendered.contains("--dry-run"));
}

#[test]
fn disk_reset_requires_the_containers_flag_and_reports_a_missing_force() {
    let err = Cli::try_parse_from(["cang", "disk", "reset"])
        .expect("parses")
        .try_into_action()
        .expect_err("reset names no disk");
    assert!(format!("{err:#}").contains("--containers"), "{err:#}");

    let reset = Cli::try_parse_from(["cang", "disk", "reset", "--containers"])
        .expect("runtime should produce the force-specific error");
    match reset.try_into_action().expect("valid action") {
        crate::cli::CliAction::Disk { command, .. } => assert_eq!(
            command,
            crate::cli::DiskCommand::Reset {
                containers: true,
                force: false,
            }
        ),
        other => panic!("expected disk reset action, got {other:?}"),
    }
}

#[test]
fn images_words_after_delimiter_remain_guest_command() {
    let cli = Cli::try_parse_from(["cang", "--", "images", "list"])
        .expect("delimited images words should parse as guest command");
    let options = cli.try_into_runtime_options().expect("valid options");

    assert_eq!(options.guest_command, ["images", "list"]);
}

#[test]
fn virtiofs_zero_message_open_option_is_parsed_and_overrides() {
    let cli = Cli::try_parse_from(["cang", "--virtiofs=zero-message-open:off", "--", "true"])
        .expect("--virtiofs=zero-message-open:off should parse");
    assert_eq!(
        cli.try_into_runtime_options()
            .expect("valid options")
            .zero_message_open,
        Some(false),
        "an explicit off reaches the launcher as a choice, not as a default"
    );

    let cli = Cli::try_parse_from(["cang", "--virtiofs=zero-message-open:on", "--", "true"])
        .expect("--virtiofs=zero-message-open:on should parse");
    assert_eq!(
        cli.try_into_runtime_options()
            .expect("valid options")
            .zero_message_open,
        Some(true)
    );

    let cli = Cli::try_parse_from(["cang", "--", "true"]).expect("plain launch should parse");
    assert_eq!(
        cli.try_into_runtime_options()
            .expect("valid options")
            .zero_message_open,
        None,
        "no option means cang's default, with the environment able to override it"
    );
}

#[test]
fn virtiofs_no_flush_and_negative_entry_options_are_parsed_and_overridden() {
    let cli = Cli::try_parse_from(["cang", "--virtiofs=no-flush:off", "--", "true"])
        .expect("--virtiofs=no-flush:off should parse");
    assert_eq!(
        cli.try_into_runtime_options()
            .expect("valid options")
            .no_flush,
        Some(false)
    );

    let cli = Cli::try_parse_from(["cang", "--virtiofs=negative-entry:1000", "--", "true"])
        .expect("--virtiofs=negative-entry:1000 should parse");
    assert_eq!(
        cli.try_into_runtime_options()
            .expect("valid options")
            .negative_entry_millis,
        Some(1000)
    );

    let cli = Cli::try_parse_from(["cang", "--virtiofs=negative-entry:off", "--", "true"])
        .expect("--virtiofs=negative-entry:off should parse");
    assert_eq!(
        cli.try_into_runtime_options()
            .expect("valid options")
            .negative_entry_millis,
        Some(0),
        "off reaches the launcher as 0, which is the disabled lifetime"
    );

    let cli = Cli::try_parse_from(["cang", "--virtiofs=negative-entry:on", "--", "true"])
        .expect("--virtiofs=negative-entry:on should parse");
    assert_eq!(
        cli.try_into_runtime_options()
            .expect("valid options")
            .negative_entry_millis,
        Some(cang_libkrun::CANG_VIRTIOFS_NEGATIVE_ENTRY_TIMEOUT_MILLIS),
        "on means cang's default lifetime, not every launch spelling its own number"
    );

    let cli = Cli::try_parse_from(["cang", "--", "true"]).expect("plain launch should parse");
    let options = cli.try_into_runtime_options().expect("valid options");
    assert_eq!(options.no_flush, None);
    assert_eq!(options.negative_entry_millis, None);

    // The last occurrence of a key wins, so a repeated option behaves like a
    // flag given twice rather than like an error.
    let cli = Cli::try_parse_from([
        "cang",
        "--virtiofs=no-flush:on",
        "--virtiofs=no-flush:off",
        "--",
        "true",
    ])
    .expect("repeated --virtiofs keys should parse");
    assert_eq!(
        cli.try_into_runtime_options()
            .expect("valid options")
            .no_flush,
        Some(false)
    );
}

#[test]
fn virtiofs_cache_symlinks_option_is_parsed_and_overridden() {
    let cli = Cli::try_parse_from(["cang", "--virtiofs=cache-symlinks:off", "--", "true"])
        .expect("--virtiofs=cache-symlinks:off should parse");
    assert_eq!(
        cli.try_into_runtime_options()
            .expect("valid options")
            .cache_symlinks,
        Some(false)
    );

    let cli = Cli::try_parse_from(["cang", "--virtiofs=cache-symlinks:on", "--", "true"])
        .expect("--virtiofs=cache-symlinks:on should parse");
    assert_eq!(
        cli.try_into_runtime_options()
            .expect("valid options")
            .cache_symlinks,
        Some(true)
    );

    let cli = Cli::try_parse_from(["cang", "--", "true"]).expect("plain launch should parse");
    assert_eq!(
        cli.try_into_runtime_options()
            .expect("valid options")
            .cache_symlinks,
        None,
        "no option means cang's default, with the environment able to override it"
    );
}

#[test]
fn workspace_serve_is_the_normal_launch_with_the_server_marker() {
    let cli = Cli::try_parse_from(["cang", "workspace", "serve", "/tmp/ws.raw"])
        .expect("serve should parse");
    let action = cli.try_into_action().expect("serve should resolve");

    match action {
        crate::cli::CliAction::Run(options) => {
            assert!(options.workspace_serve, "serve must mark the launch");
            assert_eq!(options.workspace_disk, Some(PathBuf::from("/tmp/ws.raw")));
            assert_eq!(
                options.workspace_relay,
                Some(true),
                "the server always mounts the tree"
            );
            assert!(!options.daemon);
            assert_eq!(
                options.workspace,
                Some(std::env::current_dir().expect("cwd")),
                "the mount lands on the launch directory by default"
            );
            assert_eq!(
                options.guest_command,
                crate::cli::WORKSPACE_SERVER_COMMAND
                    .iter()
                    .map(|arg| (*arg).to_owned())
                    .collect::<Vec<_>>(),
                "the guest payload must outlive host tooling"
            );
        }
        other => panic!("serve must resolve to a run action, got {other:?}"),
    }
}

#[test]
fn workspace_serve_mount_at_and_size_override_the_defaults() {
    let cli = Cli::try_parse_from([
        "cang",
        "workspace",
        "serve",
        "--mount-at",
        "/tmp/serve-here",
        "--workspace-size",
        "32G",
        "/tmp/serve-here/work",
    ])
    .expect("serve with overrides should parse");
    match cli.try_into_action().expect("serve should resolve") {
        crate::cli::CliAction::Run(options) => {
            assert!(options.workspace_serve);
            assert_eq!(
                options.workspace_disk,
                Some(PathBuf::from("/tmp/serve-here/work"))
            );
            assert_eq!(
                options.workspace,
                Some(PathBuf::from("/tmp/serve-here")),
                "named overrides are carried by their own fields"
            );
            assert_eq!(options.workspace_size.as_deref(), Some("32G"));
        }
        other => panic!("serve must resolve to a run action, got {other:?}"),
    }
}

#[test]
fn workspace_serve_refuses_a_relative_disk_under_its_mount_point() {
    // A relative disk resolves against the workspace, and for `serve` the workspace
    // *is* the mount point: `serve work --mount-at mnt` would lease, create and serve
    // `mnt/work` - and then hide it under the mount. Refuse by name instead.
    let cli = Cli::try_parse_from([
        "cang",
        "workspace",
        "serve",
        "work",
        "--mount-at",
        "/tmp/mnt",
    ])
    .expect("the flag combination parses, cang refuses it");
    let err = cli
        .try_into_action()
        .expect_err("a relative disk with --mount-at must be refused");
    let message = format!("{err:#}");
    assert!(
        message.contains("would resolve the disk against the mount point"),
        "{message}"
    );
    assert!(message.contains("/tmp/mnt/work"), "{message}");
    assert!(message.contains("Pass an absolute path"), "{message}");
}

#[test]
fn workspace_serve_refuses_daemon_by_name() {
    let err = Cli::try_parse_from(["cang", "--daemon", "workspace", "serve", "/tmp/ws.raw"])
        .expect("the flag combination parses, cang refuses it")
        .try_into_action()
        .expect_err("--daemon with a workspace server must be refused");

    let message = format!("{err:#}");
    assert!(
        message.contains("--daemon cannot be used with 'cang workspace serve'"),
        "{message}"
    );
    assert!(
        message.contains("mount lives exactly as long as"),
        "{message}"
    );
}

#[test]
fn workspace_stop_and_status_need_no_vm() {
    match Cli::try_parse_from(["cang", "workspace", "stop", "/tmp/ws.raw"])
        .expect("stop should parse")
        .try_into_action()
        .expect("stop should resolve")
    {
        crate::cli::CliAction::WorkspaceStop { disk, .. } => {
            assert_eq!(disk, PathBuf::from("/tmp/ws.raw"));
        }
        other => panic!("stop must resolve to a stop action, got {other:?}"),
    }
    match Cli::try_parse_from(["cang", "workspace", "status", "/tmp/ws.raw"])
        .expect("status should parse")
        .try_into_action()
        .expect("status should resolve")
    {
        crate::cli::CliAction::WorkspaceStatus { disk, .. } => {
            assert_eq!(disk, PathBuf::from("/tmp/ws.raw"));
        }
        other => panic!("status must resolve to a status action, got {other:?}"),
    }
    assert!(
        Cli::try_parse_from(["cang", "workspace", "serve"]).is_err(),
        "serve needs a disk to serve"
    );
    assert!(
        Cli::try_parse_from(["cang", "workspace", "bogus", "/tmp/ws.raw"]).is_err(),
        "the workspace surface is exactly serve/stop/status"
    );
}

#[test]
fn the_block_root_is_the_default_and_one_flag_opts_out() {
    let options = Cli::try_parse_from(["cang", "--", "true"])
        .expect("plain launch should parse")
        .try_into_runtime_options()
        .expect("valid options");
    assert!(
        !options.no_block_root,
        "a launch that says nothing gets the block root"
    );

    let options = Cli::try_parse_from(["cang", "--no-block-root", "--", "true"])
        .expect("the opt-out should parse")
        .try_into_runtime_options()
        .expect("valid options");
    assert!(options.no_block_root);

    assert!(
        Cli::try_parse_from(["cang", "--block-root"]).is_err(),
        "there is no flag that asks for the default back"
    );
}

#[test]
fn a_plain_launch_has_no_workspace_server_marker() {
    let options = Cli::try_parse_from(["cang", "--", "true"])
        .expect("plain launch should parse")
        .try_into_runtime_options()
        .expect("valid options");

    assert!(!options.workspace_serve);
    assert_eq!(
        options.workspace_relay, None,
        "no flag is cang's own default"
    );
}

#[test]
fn a_bare_positional_argument_is_the_workspace_disk() {
    let options = Cli::try_parse_from(["cang", "/tmp/work.raw", "--", "true"])
        .expect("a positional workspace disk should parse")
        .try_into_runtime_options()
        .expect("valid options");
    assert_eq!(options.workspace_disk, Some(PathBuf::from("/tmp/work.raw")));
    assert_eq!(options.guest_command, vec!["true".to_owned()]);

    let options = Cli::try_parse_from(["cang", "--workspace-disk", "/tmp/other.raw"])
        .expect("the flag should parse")
        .try_into_runtime_options()
        .expect("valid options");
    assert_eq!(
        options.workspace_disk,
        Some(PathBuf::from("/tmp/other.raw"))
    );

    assert!(
        Cli::try_parse_from(["cang", "--workspace-disk", "/tmp/a.raw", "/tmp/b.raw"]).is_err(),
        "the shorthand and the flag are one setting, not two"
    );
}

#[test]
fn workspace_relay_is_auto_by_default_with_both_explicit_spellings() {
    let options = Cli::try_parse_from(["cang", "--workspace-disk", "/tmp/work.raw"])
        .expect("a disk launch should parse")
        .try_into_runtime_options()
        .expect("valid options");
    assert_eq!(
        options.workspace_relay, None,
        "no flag means cang's default, which the plan resolves per launch"
    );

    let options = Cli::try_parse_from([
        "cang",
        "--workspace-disk",
        "/tmp/work.raw",
        "--workspace-relay",
    ])
    .expect("a forced mount should parse")
    .try_into_runtime_options()
    .expect("valid options");
    assert_eq!(options.workspace_relay, Some(true));

    let options = Cli::try_parse_from(["cang", "/tmp/work.raw", "--no-workspace-relay"])
        .expect("an opt-out should parse")
        .try_into_runtime_options()
        .expect("valid options");
    assert_eq!(options.workspace_relay, Some(false));

    assert!(
        Cli::try_parse_from([
            "cang",
            "--workspace-disk",
            "/tmp/work.raw",
            "--workspace-relay",
            "--no-workspace-relay",
        ])
        .is_err(),
        "one mount request has two spellings, not two settings"
    );
}

#[test]
fn virtiofs_option_rejects_unknown_keys_and_values() {
    assert!(Cli::try_parse_from(["cang", "--virtiofs=no-such-thing:on", "--", "true"]).is_err());
    assert!(
        Cli::try_parse_from(["cang", "--virtiofs=zero-message-open:maybe", "--", "true"]).is_err()
    );
    assert!(Cli::try_parse_from(["cang", "--virtiofs=zero-message-open", "--", "true"]).is_err());
    assert!(Cli::try_parse_from(["cang", "--virtiofs=no-flush:maybe", "--", "true"]).is_err());
    assert!(
        Cli::try_parse_from(["cang", "--virtiofs=cache-symlinks:maybe", "--", "true"]).is_err()
    );
    assert!(Cli::try_parse_from(["cang", "--virtiofs=negative-entry:soon", "--", "true"]).is_err());
}

#[test]
fn balloon_flag_accepts_only_auto_or_off_and_defaults_auto() {
    let default = Cli::try_parse_from(["cang", "--", "true"]).expect("plain launch parses");
    assert_eq!(
        default.try_into_runtime_options().unwrap().balloon,
        crate::runtime::launch::config::BalloonMode::Auto
    );
    let auto = Cli::try_parse_from(["cang", "--balloon=auto", "--", "true"]).expect("auto parses");
    assert_eq!(
        auto.try_into_runtime_options().unwrap().balloon,
        crate::runtime::launch::config::BalloonMode::Auto
    );
    let off = Cli::try_parse_from(["cang", "--balloon", " OFF ", "--", "true"])
        .expect("trimmed case-insensitive off parses");
    assert_eq!(
        off.try_into_runtime_options().unwrap().balloon,
        crate::runtime::launch::config::BalloonMode::Off
    );
    for bad in ["on", "1", "true", "yes", "manual", ""] {
        assert!(
            Cli::try_parse_from(["cang", &format!("--balloon={bad}"), "--", "true"]).is_err(),
            "balloon mode {bad:?} must be rejected"
        );
    }
    // Attach and exec subcommands cannot set or change the mode, while omitting --balloon is accepted there.
    assert!(Cli::try_parse_from(["cang", "attach", "--balloon=auto", "task-a"]).is_err());
    assert!(Cli::try_parse_from(["cang", "exec", "--balloon=auto", "task-a"]).is_err());
    let pre = Cli::try_parse_from(["cang", "--balloon=auto", "attach", "task-a"])
        .expect("global parse succeeds");
    assert!(pre.try_into_action().is_err());
    let pre_off = Cli::try_parse_from(["cang", "--balloon=off", "attach", "task-a"])
        .expect("global parse succeeds");
    assert!(pre_off.try_into_action().is_err());
}

#[test]
fn balloon_flag_has_no_environment_alias() {
    use clap::CommandFactory;
    let command = Cli::command();
    let arg = command
        .get_arguments()
        .find(|arg| arg.get_long() == Some("balloon"))
        .expect("balloon flag exists");
    assert!(
        arg.get_env().is_none(),
        "no environment alias may activate automatic balloon inflation"
    );
}

#[cfg(test)]
mod freeze_record_cli_tests {
    use super::*;

    #[test]
    fn freeze_record_flag_parses_into_runtime_options() {
        let cli = Cli::try_parse_from(["cang", "--freeze-record", "--preserve-debug"])
            .expect("freeze-record flag parses");
        let options = cli.try_into_runtime_options().expect("valid options");
        assert!(options.freeze_record);
        assert!(options.preserve_debug);
    }
}
