//! Which transport carries the managed session's PTY (map `pty-on-console`).
//!
//! The default is the console port: the guest pump serves the PTY over a named
//! virtio-console data port, the worker publishes `<task>/pty-port.sock`, and the
//! CLI attaches to that socket. `CANG_PTY_TRANSPORT=vsock` keeps the previous
//! vsock attach path reachable, which is the map's A/B control until the freeze
//! question is settled.

pub(in crate::runtime::session) const PTY_TRANSPORT_ENV: &str = "CANG_PTY_TRANSPORT";
pub(in crate::runtime::session) const PTY_CONSOLE_PORT_ENV: &str = "CANG_PTY_CONSOLE_PORT";
/// The port's virtio-console name when the caller does not choose one.
pub(in crate::runtime::session) const DEFAULT_PTY_CONSOLE_PORT: &str = "cang-pty";

/// Whether this launch carries the PTY over the console port.
///
/// The default is the port; only an explicit `vsock` selects the old path, so a
/// launch with nothing set behaves like every other launch rather than like an
/// experiment.
pub(in crate::runtime) fn arm_active() -> bool {
    arm_active_from_values(
        std::env::var(PTY_TRANSPORT_ENV).ok().as_deref(),
        std::env::var(PTY_CONSOLE_PORT_ENV).ok().as_deref(),
    )
}

pub(in crate::runtime::session) fn arm_active_from_values(
    transport: Option<&str>,
    port: Option<&str>,
) -> bool {
    // An explicit port name is the arm's own spelling and always selects it.
    if port.map(str::trim).is_some_and(|value| !value.is_empty()) {
        return true;
    }
    !matches!(
        transport
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("vsock")
    )
}

/// The guest environment pair that tells the guest to serve the PTY over the
/// port, or `None` when this launch keeps the vsock path.
pub(in crate::runtime::session) fn guest_env_pair_from_process_env() -> Option<(String, String)> {
    guest_env_pair_from_values(
        std::env::var(PTY_TRANSPORT_ENV).ok().as_deref(),
        std::env::var(PTY_CONSOLE_PORT_ENV).ok().as_deref(),
    )
}

pub(in crate::runtime::session) fn guest_env_pair_from_values(
    transport: Option<&str>,
    port: Option<&str>,
) -> Option<(String, String)> {
    if !arm_active_from_values(transport, port) {
        return None;
    }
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
    fn the_console_port_is_the_default() {
        assert!(arm_active_from_values(None, None));
        assert_eq!(
            guest_env_pair_from_values(None, None),
            Some((
                PTY_CONSOLE_PORT_ENV.to_owned(),
                DEFAULT_PTY_CONSOLE_PORT.to_owned()
            ))
        );
    }

    #[test]
    fn only_an_explicit_vsock_keeps_the_old_path() {
        for value in ["vsock", " VSOCK ", "Vsock"] {
            assert!(!arm_active_from_values(Some(value), None), "{value}");
            assert_eq!(guest_env_pair_from_values(Some(value), None), None);
        }
        // Anything else keeps the default.
        assert!(arm_active_from_values(Some("console"), None));
        assert!(arm_active_from_values(Some(""), None));
    }

    #[test]
    fn an_explicit_port_name_selects_the_port_and_is_passed_through() {
        assert!(arm_active_from_values(Some("vsock"), Some("my-port")));
        assert_eq!(
            guest_env_pair_from_values(Some("vsock"), Some(" my-port ")),
            Some((PTY_CONSOLE_PORT_ENV.to_owned(), "my-port".to_owned()))
        );
    }
}
