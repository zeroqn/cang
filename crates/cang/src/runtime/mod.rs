//! Runtime orchestration split by launch dataflow ownership.
//!
//! - `launch` resolves host intent and assembles the helper/libkrun launch contract.
//! - `session` owns the host-side launch workflow and helper process supervision.
//! - `vm` owns libkrun, prepared-root, and VM network mechanics.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::process::ExitCode;
use std::time::Instant;

use crate::cli::{DiskCommand, DiskMaintenanceOptions, NixCommand, RuntimeOptions};
use crate::runtime::seccomp::SeccompCommand;
use crate::runtime::session::rootfs::image_source::ImageCacheCommand;
use crate::runtime::session::task_control::TaskControlCommand;

pub(crate) mod digest;
pub(crate) mod fork_child;
pub(crate) mod host_tools;
pub(crate) mod landlock;
pub(crate) mod launch;
pub(crate) mod maintenance;
pub(crate) mod publish;
pub(crate) mod registry;
pub(crate) mod seccomp;
pub(crate) mod session;
pub(crate) mod swap_disk;
pub(crate) mod vm;

#[derive(Debug, Clone, Copy)]
pub(crate) struct RuntimeProfileScope {
    started_at: Instant,
}

impl RuntimeProfileScope {
    pub(crate) fn from_started_at(started_at: Instant) -> Self {
        Self { started_at }
    }

    pub(crate) fn started_at(self) -> Instant {
        self.started_at
    }
}

/// `cang registry ...`: resolve the state layout and the `[registry]` table, then
/// hand off to the daemon module.
pub(crate) fn run_registry_command(command: crate::cli::RegistryCommand) -> Result<()> {
    use crate::cli::RegistryCommand;

    let cwd = std::env::current_dir().context("failed to read the current directory")?;
    let config = crate::config::state::read_config(
        std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .as_deref(),
        std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .as_deref(),
    )?;
    let layout = crate::state::resolve_state_layout_from_parts(
        &cwd,
        std::env::var_os("XDG_STATE_HOME")
            .map(std::path::PathBuf::from)
            .as_deref(),
        std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .as_deref(),
        config.state_location_override(),
    )?;
    let settings = config.registry_settings()?;
    let app_dir = layout.app_dir();

    match command {
        RegistryCommand::Serve => registry::serve(&settings, app_dir),
        RegistryCommand::Status => registry::status(app_dir),
        RegistryCommand::Stop => registry::stop(app_dir),
    }
}

pub(crate) fn run(options: RuntimeOptions, profile_scope: RuntimeProfileScope) -> Result<ExitCode> {
    session::run(options, profile_scope)
}

pub(crate) fn run_image_command(command: ImageCacheCommand) -> Result<String> {
    session::run_image_command(command)
}

pub(crate) fn run_unshare_command(command: Vec<OsString>) -> Result<ExitCode> {
    session::run_unshare_command(command)
}

pub(crate) fn run_disk_command(
    command: DiskCommand,
    options: DiskMaintenanceOptions,
) -> Result<String> {
    maintenance::run_disk_command(command, options)
}

pub(crate) fn run_nix_command(
    command: NixCommand,
    options: DiskMaintenanceOptions,
) -> Result<String> {
    maintenance::run_nix_command(command, options)
}

pub(crate) fn run_task_control_command(command: TaskControlCommand) -> Result<String> {
    session::run_task_control_command(command)
}

pub(crate) fn run_workspace_stop(disk: &std::path::Path) -> Result<String> {
    session::workspace_server::run_stop(disk)
}

pub(crate) fn run_workspace_status(disk: &std::path::Path) -> Result<String> {
    session::workspace_server::run_status(disk)
}

pub(crate) fn run_seccomp_command(command: SeccompCommand) -> Result<String> {
    seccomp::run_seccomp_command(command)
}

pub(crate) fn run_internal(args: Vec<OsString>) -> Result<()> {
    session::run_internal(args)
}
