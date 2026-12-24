//! The guest end of the workspace relay's virtio-console port.
//!
//! The host pump is that port's *device* (a vhost-user backend, see
//! `cang-relay-pump`), so the guest only has to open the other side: the node the
//! virtio-console driver created when the host named the port.
//!
//! Two facts from the driver decide this module's shape. The node's name is
//! `vport<dev>p<id>`, where `<dev>` is the guest's probe order for *all* virtio
//! devices, so it cannot be computed here - the port's **name** in
//! `/sys/class/virtio-ports/<node>/name` is the stable handle (`pty-on-console`
//! note 03 §5). And the `name` file appears a moment after the node exists, so
//! the lookup polls instead of concluding "absent" on the first pass.
//!
//! A data port is single-opener (`port_fops_open` answers `EBUSY` to a second
//! `open(2)`), which matches the relay: one host pump, one connection, one port.

use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::ErrorKind;
use std::time::{Duration, Instant};

const CLASS_DIR: &str = "/sys/class/virtio-ports";
const RETRY: Duration = Duration::from_millis(50);

/// An open console data port, as one duplex byte stream.
pub struct ConsolePort {
    file: File,
}

impl ConsolePort {
    /// Open the port whose `name` is `name`, waiting for it to appear.
    pub fn open_by_name(name: &str, deadline: Duration) -> Result<Self> {
        if name.is_empty() {
            bail!("the workspace relay port name is empty");
        }
        let started = Instant::now();
        let mut last = format!("no virtio-ports class directory at {CLASS_DIR}");
        // A port that never appears is this module's silent failure mode, and the
        // guest-init gate above it has a shorter deadline than the wait here, so
        // the wait narrates what it sees: one line when it starts, then one per
        // second naming the ports that do exist. stderr is inherited, which is how
        // these lines reach the launch's log.
        eprintln!(
            "relay: waiting up to {deadline:?} for the console port named '{name}' ({CLASS_DIR}: {})",
            describe_ports()
        );
        let mut next_report = Instant::now() + Duration::from_secs(1);
        let mut logged_open_attempt = false;
        loop {
            if Instant::now() >= next_report {
                eprintln!(
                    "relay: still waiting for '{name}' ({CLASS_DIR}: {})",
                    describe_ports()
                );
                next_report = Instant::now() + Duration::from_secs(1);
            }
            match find_node(name) {
                Ok(Some(node)) => {
                    let path = format!("/dev/{node}");
                    if !logged_open_attempt {
                        // `open(2)` sends PORT_OPEN on the control queue and
                        // busy-waits in the kernel; if `console port ... is ...`
                        // below never appears, this is the bracket.
                        eprintln!("relay: calling open(2) on {path}");
                        logged_open_attempt = true;
                    }
                    match File::options().read(true).write(true).open(&path) {
                        Ok(file) => {
                            eprintln!("relay: console port '{name}' is {path}");
                            return Ok(Self { file });
                        }
                        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                            last = format!(
                                "'{path}' is not openable by this identity ({err}); \
                                 the node is created 0600 root:root"
                            );
                        }
                        Err(err) => last = format!("failed to open '{path}': {err}"),
                    }
                }
                Ok(None) => last = format!("no port named '{name}' under {CLASS_DIR}"),
                Err(err) => last = format!("{err:#}"),
            }
            if started.elapsed() >= deadline {
                bail!(
                    "gave up after {:.1}s: {last}",
                    started.elapsed().as_secs_f64()
                );
            }
            std::thread::sleep(RETRY);
        }
    }

    /// A second handle onto the port, for the reply side of the serve loop: the
    /// port's two directions are independent queues, so reads and writes do not
    /// contend (unlike one shared descriptor's locks).
    pub fn try_clone(&self) -> Result<File> {
        self.file
            .try_clone()
            .context("failed to duplicate the console port for reading")
    }

    /// The port as the serve loop's writer.
    pub fn into_file(self) -> File {
        self.file
    }
}

/// What the guest's virtio-ports class directory currently holds, for the wait
/// lines above: `node=name` pairs, or the reason there are none.
fn describe_ports() -> String {
    let entries = match std::fs::read_dir(CLASS_DIR) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return "absent".to_owned(),
        Err(err) => return format!("unreadable ({err})"),
    };
    let mut found: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let node = entry.file_name().to_string_lossy().into_owned();
        let name = std::fs::read_to_string(entry.path().join("name"))
            .map(|name| name.trim().to_owned())
            .unwrap_or_else(|_| "<no name file>".to_owned());
        found.push(format!("{node}={name}"));
    }
    if found.is_empty() {
        "no ports".to_owned()
    } else {
        found.sort();
        found.join(" ")
    }
}

/// The `/dev` node whose port name matches, if any.
fn find_node(name: &str) -> Result<Option<String>> {
    let entries = match std::fs::read_dir(CLASS_DIR) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("failed to read {CLASS_DIR}")),
    };
    for entry in entries {
        let entry = entry.context("failed to read a virtio-ports entry")?;
        let node = entry.file_name().to_string_lossy().into_owned();
        let Ok(contents) = std::fs::read_to_string(entry.path().join("name")) else {
            // The name file appears after the node: skip, do not fail.
            continue;
        };
        if contents.trim() == name {
            return Ok(Some(node));
        }
    }
    Ok(None)
}
