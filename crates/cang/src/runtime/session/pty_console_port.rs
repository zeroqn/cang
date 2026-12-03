//! The console port that carries the managed session's PTY.
//!
//! The guest pump serves the PTY over a named virtio-console data port, the worker
//! publishes `<task>/pty-port.sock` and relays it, and the CLI attaches to that
//! socket. This is the only transport: the earlier guest vsock attach port was
//! retired once the console port had the same capability with resize, takeover and
//! its own readiness fact (`CANG_PTY_TRANSPORT=vsock` is gone, see
//! `docs/wayfinder/pty-on-console/notes/13-console-pty-crate.md`).

pub(in crate::runtime::session) const PTY_CONSOLE_PORT_ENV: &str = "CANG_PTY_CONSOLE_PORT";
/// The port's virtio-console name when the caller does not choose one.
pub(in crate::runtime::session) const DEFAULT_PTY_CONSOLE_PORT: &str = "cang-pty";

/// The guest environment pair that tells the guest to serve the PTY over the port.
pub(in crate::runtime::session) fn guest_env_pair_from_process_env() -> Option<(String, String)> {
    guest_env_pair_from_values(std::env::var(PTY_CONSOLE_PORT_ENV).ok().as_deref())
}

pub(in crate::runtime::session) fn guest_env_pair_from_values(
    port: Option<&str>,
) -> Option<(String, String)> {
    let name = port
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_PTY_CONSOLE_PORT);
    Some((PTY_CONSOLE_PORT_ENV.to_owned(), name.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_port_carries_the_pty_and_its_name_is_passed_through() {
        assert_eq!(
            guest_env_pair_from_values(None),
            Some((
                PTY_CONSOLE_PORT_ENV.to_owned(),
                DEFAULT_PTY_CONSOLE_PORT.to_owned()
            ))
        );
        assert_eq!(
            guest_env_pair_from_values(Some(" my-port ")),
            Some((PTY_CONSOLE_PORT_ENV.to_owned(), "my-port".to_owned()))
        );
    }
}
