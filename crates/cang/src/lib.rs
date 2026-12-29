use anyhow::Result;
use clap::Parser;
use std::ffi::OsString;
use std::process::ExitCode;
use std::time::Instant;

// cang's own binaries allocate through mimalloc: the same allocator the guest
// image preloads for its Nix-linked binaries (README "Task allocator"), so a
// cang run pays one allocator's behaviour on both sides of the VM boundary
// instead of glibc's on the host. Declared in the library rather than in
// `main.rs` so every binary of the crate gets it.
//
// The workspace dependency selects the C library's `secure` build
// (`MI_SECURE=ON`: metadata guard pages, checked frees, encoded free lists).
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod cli;
mod config;
mod doctor;
mod freeze_doctor;
mod freeze_record;
mod logging;
mod naming;
mod runtime;
mod state;
mod task_rootfs;
mod va_driver;

use cli::{Cli, CliAction, RuntimeOptions};

const DEFAULT_IMAGE: &str = "localhost/cang:latest";
const DEFAULT_FALLBACK_IMAGE: &str = "ghcr.io/zeroqn/cang:latest";

pub fn entrypoint() -> ExitCode {
    // Link cang's `dlopen` interposer in (see `va_driver`).
    va_driver::install();
    let host_session_started_at = Instant::now();
    let args = std::env::args_os().collect::<Vec<_>>();
    if is_internal_invocation(&args) {
        return match run_internal(args.into_iter().skip(2).collect()) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("cang internal: {err:#}");
                ExitCode::from(1)
            }
        };
    }

    let action = match Cli::parse().try_into_action() {
        Ok(action) => action,
        Err(err) => {
            eprintln!("cang: {err:#}");
            return ExitCode::from(2);
        }
    };
    match action {
        CliAction::Run(options) => run_with_logging(
            *options,
            runtime::RuntimeProfileScope::from_started_at(host_session_started_at),
        ),
        CliAction::Disk { command, options } => {
            if let Err(err) = logging::init_tracing(&options.log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::run_disk_command(command, options) {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Nix { command, options } => {
            if let Err(err) = logging::init_tracing(&options.log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::run_nix_command(command, options) {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::DecodeLaunchConf { path } => {
            match runtime::launch::config::LaunchConfig::decode_file_for_debug(&path) {
                Ok(decoded) => {
                    print!("{decoded}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Images {
            command,
            log_settings,
        } => {
            if let Err(err) = logging::init_tracing(&log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::run_image_command(image_cache_command_from_cli(command)) {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Exec {
            task_id,
            command,
            waypipe,
            log_settings,
        } => {
            if let Err(err) = logging::init_tracing(&log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::session::run_exec_command(task_id, command, waypipe) {
                Ok(code) => code,
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Doctor {
            task,
            timeout_secs,
            log_settings,
        } => {
            if let Err(err) = logging::init_tracing(&log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match task {
                Some(task) => freeze_doctor::run(
                    &task,
                    timeout_secs.unwrap_or(freeze_doctor::DEFAULT_TIMEOUT_SECS),
                ),
                None => doctor::run(),
            }
        }
        CliAction::Ps { log_settings } => {
            if let Err(err) = logging::init_tracing(&log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::run_task_control_command(
                runtime::session::task_control::TaskControlCommand::Ps,
            ) {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::PruneOrphanTasks {
            dry_run,
            min_age_secs,
            log_settings,
        } => {
            if let Err(err) = logging::init_tracing(&log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::run_task_control_command(
                runtime::session::task_control::TaskControlCommand::PruneOrphan {
                    dry_run,
                    min_age_secs,
                },
            ) {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Registry {
            command,
            log_settings,
        } => {
            if let Err(err) = logging::init_tracing(&log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::run_registry_command(command) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Attach {
            task_id,
            force,
            log_settings,
        } => {
            if let Err(err) = logging::init_tracing(&log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::run_task_control_command(
                runtime::session::task_control::TaskControlCommand::Attach { task_id, force },
            ) {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Kill {
            task_id,
            log_settings,
        } => {
            if let Err(err) = logging::init_tracing(&log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::run_task_control_command(
                runtime::session::task_control::TaskControlCommand::Kill { task_id },
            ) {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::WorkspaceStop { disk, log_settings } => {
            if let Err(err) = logging::init_tracing(&log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::run_workspace_stop(&disk) {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::WorkspaceStatus { disk, log_settings } => {
            if let Err(err) = logging::init_tracing(&log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::run_workspace_status(&disk) {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Seccomp {
            command,
            log_settings,
        } => {
            if let Err(err) = logging::init_tracing(&log_settings) {
                eprintln!("cang: {err:#}");
                return ExitCode::from(1);
            }
            match runtime::run_seccomp_command(command) {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("cang: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Unshare { command } => match runtime::run_unshare_command(command) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("cang: {err:#}");
                ExitCode::from(1)
            }
        },
    }
}

fn image_cache_command_from_cli(
    command: cli::ImagesCommand,
) -> runtime::session::rootfs::image_source::ImageCacheCommand {
    match command {
        cli::ImagesCommand::Import { archive, name } => {
            runtime::session::rootfs::image_source::ImageCacheCommand::Import { archive, name }
        }
        cli::ImagesCommand::Sync { reference } => {
            runtime::session::rootfs::image_source::ImageCacheCommand::Sync { reference }
        }
        cli::ImagesCommand::List => runtime::session::rootfs::image_source::ImageCacheCommand::List,
        cli::ImagesCommand::Remove { target, dry_run } => {
            runtime::session::rootfs::image_source::ImageCacheCommand::Remove { target, dry_run }
        }
    }
}

fn run_with_logging(
    options: RuntimeOptions,
    profile_scope: runtime::RuntimeProfileScope,
) -> ExitCode {
    if let Err(err) = logging::init_tracing(&options.log_settings) {
        eprintln!("cang: {err:#}");
        return ExitCode::from(1);
    }

    match run(options, profile_scope) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("cang: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn run(options: RuntimeOptions, profile_scope: runtime::RuntimeProfileScope) -> Result<ExitCode> {
    runtime::run(options, profile_scope)
}

fn is_internal_invocation(args: &[OsString]) -> bool {
    args.get(1).and_then(|arg| arg.to_str()) == Some("internal")
}

fn run_internal(args: Vec<OsString>) -> Result<ExitCode> {
    runtime::run_internal(args)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use crate::cli::Cli;

    #[test]
    fn global_allocator_is_mimalloc_3_7_1() {
        // The guest image preloads mimalloc for its Nix-linked binaries; cang's
        // own binaries link it so a run does not mix allocators across the VM
        // boundary. The linked C library is the one the workspace dependency's
        // git `tag` points at (`mimalloc` is v3.7.1 -> 30701), which is also
        // what `nix/lib/mimalloc-cang.nix` preloads for the image.
        assert_eq!(mimalloc::version(), 30701);
    }

    #[test]
    fn command_help_renders() {
        Cli::command().debug_assert();
    }

    #[test]
    fn top_level_cli_does_not_accept_microvm_subcommand() {
        // A bare word is the positional workspace disk (`cang work.raw`), so the
        // invariant this guards is the subcommand surface itself: `microvm` is
        // not one of cang's commands.
        let command = Cli::command();
        let names: Vec<&str> = command
            .get_subcommands()
            .map(|sub| sub.get_name())
            .collect();

        assert!(
            !names.contains(&"microvm"),
            "microvm is not a cang command: {names:?}"
        );
    }
}
