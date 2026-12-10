//! Which thread parses the session's screen model.
//!
//! `crates/cang-guest-init` keeps a `vt100` parser while no client is attached so
//! a later attach can be repainted. Inline, that parse runs on the pump thread -
//! the same thread that serves keystrokes - so it is a candidate for the input
//! lane's worst case. The model already exists on its own worker
//! (`SCREEN_MODEL_THREAD` in the guest); this variable lets one image run either
//! arm, which is what an A/B of the two needs.
//!
//! Unset leaves the guest's compiled default in place: a launch that does not ask
//! for an arm behaves exactly as before.

pub(in crate::runtime::session) const SCREEN_MODEL_ENV: &str = "CANG_GUEST_SCREEN_MODEL";

/// The arm values a guest accepts. The guest owns the meanings; the host only
/// refuses to forward something it does not recognise.
const ARMS: [&str; 2] = ["inline", "thread"];

pub(in crate::runtime::session) fn guest_env_pair_from_process_env() -> Option<(String, String)> {
    guest_env_pair_from_value(std::env::var(SCREEN_MODEL_ENV).ok().as_deref())
}

pub(in crate::runtime::session) fn guest_env_pair_from_value(
    value: Option<&str>,
) -> Option<(String, String)> {
    let arm = value?.trim().to_ascii_lowercase();
    ARMS.contains(&arm.as_str())
        .then(|| (SCREEN_MODEL_ENV.to_owned(), arm))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_arms_are_forwarded_lowercased() {
        assert_eq!(
            guest_env_pair_from_value(Some("thread")),
            Some((SCREEN_MODEL_ENV.to_owned(), "thread".to_owned()))
        );
        assert_eq!(
            guest_env_pair_from_value(Some("  Inline ")),
            Some((SCREEN_MODEL_ENV.to_owned(), "inline".to_owned()))
        );
    }

    #[test]
    fn an_unset_or_unknown_arm_changes_nothing() {
        for value in [None, Some(""), Some("0"), Some("threaded"), Some("worker")] {
            assert_eq!(
                guest_env_pair_from_value(value),
                None,
                "{value:?} must leave the guest default alone"
            );
        }
    }
}
