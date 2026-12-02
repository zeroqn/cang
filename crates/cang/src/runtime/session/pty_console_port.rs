//! The host's contribution to the console-port PTY arm.
//!
//! Map `pty-on-console`, ticket 05 prototype: the guest pump can serve the
//! attached session over a virtio-console port instead of the vsock attach
//! stream. The guest reads the port's *name* from `CANG_PTY_CONSOLE_PORT`; the
//! host only forwards its own value, so a launch without the variable is
//! unchanged and the guest keeps the vsock path.

pub(in crate::runtime::session) const PTY_CONSOLE_PORT_ENV: &str = "CANG_PTY_CONSOLE_PORT";

/// Forward the arm's port name into the guest environment, when the host set it.
pub(in crate::runtime::session) fn guest_env_pair_from_process_env() -> Option<(String, String)> {
    guest_env_pair_from_value(std::env::var(PTY_CONSOLE_PORT_ENV).ok().as_deref())
}

pub(in crate::runtime::session) fn guest_env_pair_from_value(
    value: Option<&str>,
) -> Option<(String, String)> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| (PTY_CONSOLE_PORT_ENV.to_owned(), value.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_named_port_reaches_the_guest() {
        assert_eq!(guest_env_pair_from_value(None), None);
        assert_eq!(guest_env_pair_from_value(Some("")), None);
        assert_eq!(guest_env_pair_from_value(Some("   ")), None);
        assert_eq!(
            guest_env_pair_from_value(Some(" cang-pty ")),
            Some((PTY_CONSOLE_PORT_ENV.to_owned(), "cang-pty".to_owned()))
        );
    }
}
