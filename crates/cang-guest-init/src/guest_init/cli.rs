use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser, PartialEq, Eq)]
#[command(
    name = "cang-guest-init",
    version,
    about = "Initialize a cang direct-libkrun microvm guest"
)]
pub(in crate::guest_init) struct GuestInitCli {
    #[command(subcommand)]
    pub(in crate::guest_init) command: GuestInitCommand,
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub(in crate::guest_init) enum GuestInitCommand {
    Enter(EnterCommand),
    /// Report guest file-descriptor pressure and its likely origin.
    #[command(name = "fd-report")]
    FdReport(FdReportCommand),
    #[command(name = "as-dev", hide = true)]
    AsDev(AsDevCommand),
    #[command(hide = true)]
    Internal(InternalCommand),
}

#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct FdReportCommand {
    /// Keep printing a fresh report every interval instead of exiting.
    #[arg(long)]
    pub(in crate::guest_init) watch: bool,
    /// Seconds between samples while watching.
    #[arg(long, value_name = "SECONDS", default_value_t = 10)]
    pub(in crate::guest_init) interval_secs: u64,
}

#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct EnterCommand {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(in crate::guest_init) command: Vec<String>,
}

impl EnterCommand {
    pub(in crate::guest_init) fn resolved_command(&self) -> Vec<String> {
        resolved_dev_command(&self.command)
    }
}

#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct AsDevCommand {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(in crate::guest_init) command: Vec<String>,
}

impl AsDevCommand {
    pub(in crate::guest_init) fn resolved_command(&self) -> Vec<String> {
        resolved_dev_command(&self.command)
    }
}

fn resolved_dev_command(command: &[String]) -> Vec<String> {
    let command = command.strip_prefix(&["--".to_owned()]).unwrap_or(command);
    if command.is_empty() {
        vec!["fish".to_owned(), "-l".to_owned()]
    } else {
        command.to_vec()
    }
}

#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct InternalCommand {
    #[command(subcommand)]
    pub(in crate::guest_init) command: InternalSubcommand,
}

#[derive(Debug, Subcommand, Clone, PartialEq, Eq)]
pub(in crate::guest_init) enum InternalSubcommand {
    Nix(NixCommand),
    Podman(PodmanCommand),
    Pulse(PulseCommand),
    Resize(ResizeCommand),
    #[command(name = "relay-supervise")]
    RelaySupervise(RelaySuperviseCommand),
    Swap(SwapCommand),
    Workspace(WorkspaceCommand),
}

/// Detached supervisor for `cang-guest-relay` when the recovery arm is on: it
/// respawns the relay after exit and republishes its generation and pid.
#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct RelaySuperviseCommand {
    #[arg(long)]
    pub(in crate::guest_init) port_name: String,
    #[arg(long)]
    pub(in crate::guest_init) root: String,
    #[arg(long)]
    pub(in crate::guest_init) relay_binary: PathBuf,
    #[arg(long)]
    pub(in crate::guest_init) ready_file: PathBuf,
}

/// `cang-guest-init internal swap ...`: the guest swap worker `cang enter`
/// starts detached, so the workload does not wait 0.6-1.2 s for the zram device
/// to be sized, signed and activated.
#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct SwapCommand {
    #[command(subcommand)]
    pub(in crate::guest_init) command: SwapSubcommand,
}

#[derive(Debug, Subcommand, Clone, PartialEq, Eq)]
pub(in crate::guest_init) enum SwapSubcommand {
    /// Activate the guest's zram swap device and record the outcome in
    /// `/run/cang/swap.status`. Idempotent: an already active device is read
    /// back, never resized.
    Ensure {
        /// Wait for stdin to reach EOF before activating. `cang enter` passes
        /// this and hands the worker a pipe whose write end closes when it
        /// `exec`s, so the sizing does not compete with the enter path.
        #[arg(long)]
        after_exec: bool,
    },
}

/// `cang-guest-init internal workspace ...`: one-shot reads and maintenance of the
/// workspace tree that run in a maintenance VM, because the disk is a raw image
/// the host cannot mount.
#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct WorkspaceCommand {
    #[command(subcommand)]
    pub(in crate::guest_init) command: WorkspaceSubcommand,
}

#[derive(Debug, Subcommand, Clone, PartialEq, Eq)]
pub(in crate::guest_init) enum WorkspaceSubcommand {
    /// Print the free-space marker the tree's last mount recorded, on one line,
    /// so the host can decide whether the image needs to grow before it mounts it
    /// again (the host's client is `maintenance::workspace_grow`).
    FreeBytes,
    /// Discard the workspace image's free blocks to the host with fstrim. Runs in
    /// a maintenance VM as root, so no guest sudo is needed.
    Trim(TrimCommand),
}

#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct TrimCommand {
    #[arg(
        long = "dry-run",
        help = "Report what would be trimmed without discarding any blocks"
    )]
    pub(in crate::guest_init) dry_run: bool,
    #[arg(
        long = "mount",
        value_name = "PATH",
        help = "Where this maintenance VM mounts the workspace disk to trim"
    )]
    pub(in crate::guest_init) mount: PathBuf,
    #[arg(
        long = "disk-label",
        value_name = "LABEL",
        help = "The btrfs label of the workspace disk to trim"
    )]
    pub(in crate::guest_init) disk_label: String,
    #[arg(
        long = "disk-id",
        value_name = "ID",
        help = "The cang disk id of the workspace disk to trim"
    )]
    pub(in crate::guest_init) disk_id: String,
}

#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct PulseCommand {
    pub(in crate::guest_init) port: u32,
    pub(in crate::guest_init) uid: u32,
    pub(in crate::guest_init) gid: u32,
}

#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct NixCommand {
    #[command(subcommand)]
    pub(in crate::guest_init) command: NixSubcommand,
}

#[derive(Debug, Subcommand, Clone, PartialEq, Eq)]
pub(in crate::guest_init) enum NixSubcommand {
    Prep,
    Wait,
    /// Reclaim the workspace image from `/nix` upper generations the workspace no
    /// longer needs. Runs in a maintenance VM, because the upper lives inside a
    /// raw image the host cannot mount.
    Gc(GcCommand),
}

#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct GcCommand {
    #[arg(
        long = "all",
        help = "Collect the generation the workspace used last as well, so the next launch starts from an empty upper"
    )]
    pub(in crate::guest_init) all: bool,
    #[arg(
        long = "dry-run",
        help = "Report what would be collected without deleting anything"
    )]
    pub(in crate::guest_init) dry_run: bool,
    #[arg(
        long = "mount",
        value_name = "PATH",
        help = "Where this maintenance VM mounts the disk that holds the /nix upper generations"
    )]
    pub(in crate::guest_init) mount: PathBuf,
    #[arg(
        long = "generations-dir",
        value_name = "PATH",
        help = "The generations directory inside that disk: relative to --mount, or absolute when the guest already mounted it"
    )]
    pub(in crate::guest_init) generations_dir: PathBuf,
    #[arg(
        long = "disk-label",
        value_name = "LABEL",
        help = "The btrfs label of the disk that holds them"
    )]
    pub(in crate::guest_init) disk_label: String,
    #[arg(
        long = "disk-id",
        value_name = "ID",
        help = "The cang disk id of that disk"
    )]
    pub(in crate::guest_init) disk_id: String,
}

#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct PodmanCommand {
    #[command(subcommand)]
    pub(in crate::guest_init) command: PodmanSubcommand,
}

#[derive(Debug, Subcommand, Clone, PartialEq, Eq)]
pub(in crate::guest_init) enum PodmanSubcommand {
    Prep,
    Wait,
    ServiceWait,
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use crate::guest_init::cli::{
        GuestInitCli, GuestInitCommand, InternalSubcommand, NixSubcommand, PodmanSubcommand,
        SwapSubcommand,
    };

    #[test]
    fn command_help_renders() {
        GuestInitCli::command().debug_assert();
    }

    #[test]
    fn public_help_hides_internal_worker_namespace() {
        let mut help = Vec::new();
        GuestInitCli::command()
            .write_long_help(&mut help)
            .expect("help should render");
        let help = String::from_utf8(help).expect("help should be utf8");

        assert!(help.contains("enter"));
        assert!(help.contains("fd-report"));
        assert!(!help.contains("internal"));
    }

    #[test]
    fn parses_public_fd_report_command() {
        let cli = GuestInitCli::try_parse_from(["cang-guest-init", "fd-report"])
            .expect("fd-report should parse");
        let GuestInitCommand::FdReport(command) = cli.command else {
            panic!("expected fd-report command");
        };
        assert!(!command.watch);
        assert_eq!(command.interval_secs, 10);

        let cli = GuestInitCli::try_parse_from([
            "cang-guest-init",
            "fd-report",
            "--watch",
            "--interval-secs",
            "3",
        ])
        .expect("fd-report watch should parse");
        let GuestInitCommand::FdReport(command) = cli.command else {
            panic!("expected fd-report command");
        };
        assert!(command.watch);
        assert_eq!(command.interval_secs, 3);
    }

    #[test]
    fn parses_enter_command() {
        let cli =
            GuestInitCli::try_parse_from(["cang-guest-init", "enter", "bash", "-lc", "echo ok"])
                .expect("enter command should parse");

        let GuestInitCommand::Enter(command) = cli.command else {
            panic!("expected enter command");
        };
        assert_eq!(command.resolved_command(), ["bash", "-lc", "echo ok"]);
    }

    #[test]
    fn enter_defaults_to_login_fish() {
        let cli = GuestInitCli::try_parse_from(["cang-guest-init", "enter"])
            .expect("enter command should parse");

        let GuestInitCommand::Enter(command) = cli.command else {
            panic!("expected enter command");
        };
        assert_eq!(command.resolved_command(), ["fish", "-l"]);
    }

    #[test]
    fn enter_allows_explicit_delimiter_before_command() {
        let cli = GuestInitCli::try_parse_from(["cang-guest-init", "enter", "--", "fish", "-l"])
            .expect("enter command should parse");

        let GuestInitCommand::Enter(command) = cli.command else {
            panic!("expected enter command");
        };
        assert_eq!(command.resolved_command(), ["fish", "-l"]);
    }

    #[test]
    fn as_dev_defaults_to_login_fish() {
        let cli = GuestInitCli::try_parse_from(["cang-guest-init", "as-dev"])
            .expect("as-dev command should parse");

        let GuestInitCommand::AsDev(command) = cli.command else {
            panic!("expected as-dev command");
        };
        assert_eq!(command.resolved_command(), ["fish", "-l"]);
    }

    #[test]
    fn as_dev_accepts_explicit_delimiter_before_command() {
        let cli = GuestInitCli::try_parse_from([
            "cang-guest-init",
            "as-dev",
            "--",
            "bash",
            "-lc",
            "id -un",
        ])
        .expect("as-dev command should parse");

        let GuestInitCommand::AsDev(command) = cli.command else {
            panic!("expected as-dev command");
        };
        assert_eq!(command.resolved_command(), ["bash", "-lc", "id -un"]);
    }

    /// `cang enter` starts the swap worker by re-executing this binary, so the
    /// spelling it passes is a contract between the two halves of one process.
    #[test]
    fn parses_the_swap_worker_cang_enter_spawns() {
        let cli = GuestInitCli::try_parse_from([
            "cang-guest-init",
            "internal",
            "swap",
            "ensure",
            "--after-exec",
        ])
        .expect("internal swap ensure should parse");
        let GuestInitCommand::Internal(internal) = cli.command else {
            panic!("expected internal command");
        };
        let InternalSubcommand::Swap(swap) = internal.command else {
            panic!("expected swap command");
        };
        assert_eq!(swap.command, SwapSubcommand::Ensure { after_exec: true });
    }

    #[test]
    fn parses_hidden_internal_worker_commands() {
        let cli = GuestInitCli::try_parse_from(["cang-guest-init", "internal", "nix", "prep"])
            .expect("internal nix prep should parse");
        let GuestInitCommand::Internal(internal) = cli.command else {
            panic!("expected internal command");
        };
        let InternalSubcommand::Nix(nix) = internal.command else {
            panic!("expected nix command");
        };
        assert_eq!(nix.command, NixSubcommand::Prep);

        let cli =
            GuestInitCli::try_parse_from(["cang-guest-init", "internal", "podman", "service-wait"])
                .expect("internal podman service-wait should parse");
        let GuestInitCommand::Internal(internal) = cli.command else {
            panic!("expected internal command");
        };
        let InternalSubcommand::Podman(podman) = internal.command else {
            panic!("expected podman command");
        };
        assert_eq!(podman.command, PodmanSubcommand::ServiceWait);
    }

    /// The workspace image's free-space marker is read by a maintenance VM: the
    /// host's auto-grow client spells that as `internal workspace free-bytes`.
    #[test]
    fn parses_hidden_internal_workspace_free_bytes_command() {
        let cli = GuestInitCli::try_parse_from([
            "cang-guest-init",
            "internal",
            "workspace",
            "free-bytes",
        ])
        .expect("internal workspace free-bytes should parse");
        let GuestInitCommand::Internal(internal) = cli.command else {
            panic!("expected internal command");
        };
        let InternalSubcommand::Workspace(workspace) = internal.command else {
            panic!("expected internal workspace command");
        };
        assert_eq!(
            workspace.command,
            crate::guest_init::cli::WorkspaceSubcommand::FreeBytes
        );
    }

    /// `cang disk trim --workspace-disk PATH` runs fstrim on the workspace image in
    /// a maintenance VM: the host spells that as `internal workspace trim`.
    #[test]
    fn parses_hidden_internal_workspace_trim_command() {
        let cli = GuestInitCli::try_parse_from([
            "cang-guest-init",
            "internal",
            "workspace",
            "trim",
            "--mount",
            "/run/cang/trim-workspace",
            "--disk-label",
            "CANG_WORKSPACE",
            "--disk-id",
            "cang-workspace",
            "--dry-run",
        ])
        .expect("internal workspace trim should parse");
        let GuestInitCommand::Internal(internal) = cli.command else {
            panic!("expected internal command");
        };
        let InternalSubcommand::Workspace(workspace) = internal.command else {
            panic!("expected internal workspace command");
        };
        let crate::guest_init::cli::WorkspaceSubcommand::Trim(trim) = workspace.command else {
            panic!("expected workspace trim command");
        };
        assert!(trim.dry_run);
        assert_eq!(
            trim.mount,
            std::path::PathBuf::from("/run/cang/trim-workspace")
        );
        assert_eq!(trim.disk_label, "CANG_WORKSPACE");
        assert_eq!(trim.disk_id, "cang-workspace");
    }

    /// `cang disk resize --workspace-disk PATH SIZE` grows the workspace image and
    /// then asks the guest to expand the filesystem to the new device size.
    #[test]
    fn parses_hidden_internal_resize_workspace_command() {
        let cli =
            GuestInitCli::try_parse_from(["cang-guest-init", "internal", "resize", "workspace"])
                .expect("internal resize workspace should parse");
        let GuestInitCommand::Internal(internal) = cli.command else {
            panic!("expected internal command");
        };
        let InternalSubcommand::Resize(resize) = internal.command else {
            panic!("expected internal resize command");
        };
        assert_eq!(
            resize.target,
            crate::guest_init::cli::ResizeTarget::Workspace
        );
    }

    #[test]
    fn parses_hidden_internal_resize_command() {
        let cli = GuestInitCli::try_parse_from(["cang-guest-init", "internal", "resize", "nix"])
            .expect("internal resize should parse");
        let GuestInitCommand::Internal(internal) = cli.command else {
            panic!("expected internal command");
        };
        let InternalSubcommand::Resize(resize) = internal.command else {
            panic!("expected resize command");
        };
        assert_eq!(resize.target, crate::guest_init::cli::ResizeTarget::Nix);
    }
}

#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub(in crate::guest_init) struct ResizeCommand {
    #[arg(value_enum)]
    pub(in crate::guest_init) target: ResizeTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(in crate::guest_init) enum ResizeTarget {
    Nix,
    Containers,
    /// The tree `/workspace` is mounted from: `cang disk resize --workspace-disk`
    /// grows the host file, and this expands the filesystem inside it to fit.
    Workspace,
}
