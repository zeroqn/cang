//! `cang-guest-relay`: the guest half of `--workspace-relay`.
//!
//! The launch sets `CANG_WORKSPACE_RELAY_PORT_NAME` (and, in principle,
//! `CANG_WORKSPACE_RELAY_ROOT`) when the host intends to mount the workspace
//! tree; this component starts the guest's FUSE server on that virtio-console
//! port and waits for its `READY` line, so the task command cannot run before the
//! tree is being served.
//!
//! The binary is a sibling of this executable: both come from the same static
//! musl package (`cang-guest-relay` beside `cang-guest-init`), so no store path
//! has to be baked into the launch.
//!
//! A relay that dies after startup is reported and NOT restarted in stage 1: the
//! host pump answers `EIO` for a dead guest (ticket 23 decision 4(a)), which is
//! the documented behaviour, and a restart would race the pump's reconnect.

use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// The line the relay prints once the console port is open.
/// Must match `cang_guest_relay::READY_MARKER`; the relay crate's own test pins
/// the literal, and this constant is the guest-init side of that pair (the two
/// crates do not depend on each other: guest-init must not gain a FUSE server).
const READY_MARKER: &str = "CANG_WORKSPACE_RELAY_READY";
const READY_TIMEOUT: Duration = Duration::from_secs(10);
pub(in crate::guest_init) const RECOVER_ENV: &str = "CANG_WORKSPACE_RELAY_RECOVER";
const DEFAULT_READY_FILE: &str = "/run/cang-workspace-relay.ready";
/// Bound restart churn if the relay fails to stay up.
const RESTART_DELAY: Duration = Duration::from_millis(500);

pub(in crate::guest_init) fn recover_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn parse_ready(text: &str) -> Option<(u64, u32)> {
    let mut parts = text.split_whitespace();
    let generation = parts.next()?.parse().ok()?;
    let pid = parts.next()?.parse().ok()?;
    (generation > 0 && pid > 0).then_some((generation, pid))
}

fn write_ready(path: &std::path::Path, generation: u64, pid: u32) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, format!("{generation} {pid}\n"))
        .with_context(|| format!("failed to write relay ready marker '{}'", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("failed to publish relay ready marker '{}'", path.display()))?;
    Ok(())
}

/// The relay binary, resolved beside this executable.
pub(in crate::guest_init) fn sibling_binary() -> Result<PathBuf> {
    let current = std::env::current_exe().context("failed to resolve guest-init executable")?;
    let dir = current
        .parent()
        .context("guest-init executable has no parent directory")?;
    let relay = dir.join("cang-guest-relay");
    if !relay.exists() {
        bail!(
            "the guest relay '{}' is missing: this image predates --workspace-relay",
            relay.display()
        );
    }
    Ok(relay)
}

/// Start the guest relay for `root` on the console port `port_name` and wait for
/// its ready line.
pub(in crate::guest_init) fn start(port_name: &str, root: &str) -> Result<()> {
    if recover_enabled(std::env::var(RECOVER_ENV).ok().as_deref()) {
        return start_supervised(port_name, root);
    }
    start_once(port_name, root)
}

fn start_supervised(port_name: &str, root: &str) -> Result<()> {
    if port_name.trim().is_empty() {
        bail!("CANG_WORKSPACE_RELAY_PORT_NAME is empty: the guest relay needs a console port");
    }
    let relay = sibling_binary()?;
    let current = std::env::current_exe().context("failed to resolve guest-init executable")?;
    let ready_file = PathBuf::from(DEFAULT_READY_FILE);
    let _ = std::fs::remove_file(&ready_file);
    let mut command = Command::new(&current);
    command
        .arg("internal")
        .arg("relay-supervise")
        .arg("--port-name")
        .arg(port_name)
        .arg("--root")
        .arg(root)
        .arg("--relay-binary")
        .arg(&relay)
        .arg("--ready-file")
        .arg(&ready_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    // SAFETY: setsid is async-signal-safe and takes no arguments. Give the
    // supervisor its own session so terminal signals for the workload's
    // process group (Ctrl-C on the guest shell) never reach it or its children.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to spawn relay supervisor '{}'", current.display()))?;

    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if let Ok(text) = std::fs::read_to_string(&ready_file)
            && parse_ready(&text).is_some()
        {
            eprintln!("cang-guest-init: supervised workspace relay ready on port '{port_name}'");
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            bail!("the relay supervisor exited before the relay became ready: {status}");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("the supervised guest relay did not become ready within {READY_TIMEOUT:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `cang-guest-init internal relay-supervise`: runs in its own process so it
/// survives `cang-guest-init` `exec`ing the session payload. Each generation's
/// stdout is drained here and mirrored to stderr, which never blocks on a pipe
/// after the parent's exec.
pub(in crate::guest_init) fn run_supervisor(
    port_name: String,
    root: String,
    relay_binary: PathBuf,
    ready_file: PathBuf,
) -> Result<()> {
    let mut generation = 0u64;
    loop {
        let _ = std::fs::remove_file(&ready_file);
        let mut child = match Command::new(&relay_binary)
            .arg("--port-name")
            .arg(&port_name)
            .arg("--root")
            .arg(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                eprintln!(
                    "relay-supervisor: failed to spawn '{}': {err:#}",
                    relay_binary.display()
                );
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        let stdout = child
            .stdout
            .take()
            .context("the supervised guest relay has no stdout")?;
        let mut reader = BufReader::new(stdout);
        let mut announced = false;
        loop {
            let mut line = String::new();
            let read = match reader.read_line(&mut line) {
                Ok(read) => read,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            if read == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\n', '\r']);
            eprintln!("cang-guest-relay: {trimmed}");
            if !announced && trimmed.starts_with(READY_MARKER) {
                announced = true;
                generation += 1;
                if let Err(err) = write_ready(&ready_file, generation, child.id()) {
                    eprintln!("relay-supervisor: {err:#}");
                } else {
                    eprintln!(
                        "relay-supervisor: relay ready generation={generation} pid={}",
                        child.id()
                    );
                    let _ = std::io::stderr().flush();
                }
            }
        }
        let status = child
            .wait()
            .context("failed to wait for guest relay child")?;
        let _ = std::fs::remove_file(&ready_file);
        eprintln!("relay-supervisor: relay child exited ({status}); restarting");
        std::thread::sleep(RESTART_DELAY);
    }
}

fn start_once(port_name: &str, root: &str) -> Result<()> {
    if port_name.trim().is_empty() {
        bail!("CANG_WORKSPACE_RELAY_PORT_NAME is empty: the guest relay needs a console port");
    }
    let relay = sibling_binary()?;
    let mut child = Command::new(&relay)
        .arg("--port-name")
        .arg(port_name)
        .arg("--root")
        .arg(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("failed to spawn the guest relay '{}'", relay.display()))?;

    let stdout = child
        .stdout
        .take()
        .context("the guest relay has no stdout to read its ready line from")?;
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
    thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        let mut signalled = false;
        for line in lines.by_ref() {
            let Ok(line) = line else { break };
            if !signalled && line.starts_with(READY_MARKER) {
                signalled = true;
                let _ = ready_tx.send(true);
            }
            eprintln!("cang-guest-relay: {line}");
        }
        if !signalled {
            let _ = ready_tx.send(false);
        }
    });

    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        match ready_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(true) => return Ok(()),
            Ok(false) => bail!(
                "the guest relay '{}' exited before its ready line on port '{port_name}'",
                relay.display()
            ),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    bail!("the guest relay did not become ready within {READY_TIMEOUT:?}");
                }
                if let Ok(Some(status)) = child.try_wait() {
                    bail!("the guest relay exited at startup: {status}");
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                bail!("the guest relay's readiness channel closed unexpectedly")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_port_name_is_refused_by_name() {
        let err = start("  ", "/workspace").expect_err("empty port name");
        assert!(
            format!("{err:#}").contains("CANG_WORKSPACE_RELAY_PORT_NAME is empty"),
            "{err:#}"
        );
    }
    #[test]
    fn the_recovery_switch_is_opt_in() {
        assert!(!recover_enabled(None));
        assert!(!recover_enabled(Some("")));
        assert!(!recover_enabled(Some("0")));
        assert!(recover_enabled(Some("1")));
        assert!(recover_enabled(Some(" true ")));
    }

    #[test]
    fn the_supervisor_spawn_argv_parses_and_ready_lines_round_trip() {
        use crate::guest_init::cli::{GuestInitCli, GuestInitCommand, InternalSubcommand};
        use clap::Parser;
        let cli = GuestInitCli::try_parse_from([
            "cang-guest-init",
            "internal",
            "relay-supervise",
            "--port-name",
            "cang-workspace-relay",
            "--root",
            "/workspace",
            "--relay-binary",
            "/nix/store/abc/bin/cang-guest-relay",
            "--ready-file",
            "/run/cang-workspace-relay.ready",
        ])
        .expect("supervisor argv parses");
        let GuestInitCommand::Internal(internal) = cli.command else {
            panic!("expected internal command");
        };
        let InternalSubcommand::RelaySupervise(command) = internal.command else {
            panic!("expected relay-supervise command");
        };
        assert_eq!(command.port_name, "cang-workspace-relay");
        assert_eq!(command.root, "/workspace");

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("relay.ready");
        write_ready(&path, 2, 4242).expect("write ready");
        let text = std::fs::read_to_string(&path).expect("read ready");
        assert_eq!(parse_ready(&text), Some((2, 4242)));
        assert_eq!(parse_ready("0 123"), None);
        assert_eq!(parse_ready("bad"), None);
    }
}
