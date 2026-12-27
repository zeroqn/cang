//! The keep-id user namespace maintenance commands run in.
//!
//! Preparing the root (bind mounts), mounting a disk and starting `libkrun` are all
//! privileged operations that a rootless caller can only perform inside a user
//! namespace. A task VM's worker gets one from the session supervisor; a maintenance
//! command is an ordinary CLI invocation, so it wraps its own VM step instead -
//! `unshare(1)` with this user's uid mapped to 0, a private mount namespace, and the
//! subordinate ID ranges mapped too, because the rootfs snapshot the guest boots from
//! is owned by IDs from those ranges.
//!
//! Rootfs extraction, ownership rewrite, btrfs subvolume creation/snapshot/delete,
//! root-image staging, the `/nix` lower image build and the workspace disk's
//! host-side operations all run through this same namespace.

use anyhow::{Result, anyhow};
use std::ffi::OsStr;
use std::process::{Command, Output, Stdio};

use crate::runtime::session::supervisor::identity::{KeepIdLauncher, UNSHARE_PROGRAM};

/// Wrap `command` so it runs inside the keep-id user namespace, unless this process
/// is already root or already in a namespace of its own.
pub(crate) fn wrap(command: &mut Command) -> Result<()> {
    if !wrap_required() {
        return Ok(());
    }
    let launcher = KeepIdLauncher::from_current_system()?;
    let program = command.get_program().to_owned();
    let args: Vec<_> = command.get_args().map(|arg| arg.to_owned()).collect();
    let mut wrapped = Command::new(UNSHARE_PROGRAM);
    wrapped
        .args(launcher.namespace_args())
        .arg(program)
        .args(args);
    *command = wrapped;
    Ok(())
}

/// Run `program args...` inside the keep-id user namespace and return its complete
/// output. Callers judge the exit status themselves; a missing program is named.
pub(crate) fn run_program(program: impl AsRef<OsStr>, args: &[String]) -> Result<Output> {
    let program = program.as_ref();
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    wrap(&mut command)?;
    command.output().map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => anyhow!(
            "'{}' is not installed or not available on PATH (cang runs it in its keep-id user namespace)",
            program.to_string_lossy()
        ),
        _ => anyhow::Error::new(err).context(format!(
            "failed to run '{}' inside cang's keep-id user namespace",
            program.to_string_lossy()
        )),
    })
}

/// Run `program args...` inside the keep-id user namespace and require success.
pub(crate) fn run_program_checked(program: impl AsRef<OsStr>, args: &[String]) -> Result<()> {
    let program = program.as_ref();
    let output = run_program(program, args)?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        anyhow::bail!(
            "{} failed inside cang's keep-id user namespace ({})",
            program.to_string_lossy(),
            output.status
        );
    }
    anyhow::bail!(
        "{} failed inside cang's keep-id user namespace ({}): {stderr}",
        program.to_string_lossy(),
        output.status
    )
}

/// Whether this process needs the keep-id wrapper: not root, and not already
/// in a user namespace of its own. A nested `cang unshare` or helper inside
/// an existing namespace must run its command directly, because creating a
/// second user namespace would fail to write `uid_map`.
pub(crate) fn wrap_required() -> bool {
    wrap_required_for(current_uid(), in_user_namespace())
}

fn wrap_required_for(uid: u32, in_namespace: bool) -> bool {
    uid != 0 && !in_namespace
}

/// True when this process runs in a user namespace of its own, which is the case
/// exactly when its user namespace is not pid 1's.
fn in_user_namespace() -> bool {
    same_namespace("/proc/self/ns/user", "/proc/1/ns/user") == Some(false)
}

fn same_namespace(left: &str, right: &str) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    let left = std::fs::metadata(left).ok()?;
    let right = std::fs::metadata(right).ok()?;
    Some(left.ino() == right.ino() && left.dev() == right.dev())
}

fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(test)]
mod tests {
    #[test]
    fn nested_wraps_skip_when_already_in_a_user_namespace_or_root() {
        assert!(super::wrap_required_for(1000, false));
        assert!(!super::wrap_required_for(1000, true));
        assert!(!super::wrap_required_for(0, false));
        assert!(!super::wrap_required_for(0, true));
    }

    #[test]
    fn the_namespace_test_compares_namespace_identity_not_its_contents() {
        // Two paths into one namespace are that namespace...
        assert_eq!(
            super::same_namespace("/proc/self/ns/user", "/proc/self/ns/user"),
            Some(true)
        );
        // ...and another namespace is another, whatever its map says.
        assert_eq!(
            super::same_namespace("/proc/self/ns/user", "/proc/self/ns/mnt"),
            Some(false)
        );
        assert_eq!(
            super::same_namespace("/proc/does-not-exist", "/proc/self/ns/user"),
            None
        );
    }
}
