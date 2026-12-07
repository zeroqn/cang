//! The guide the daemon serves at `GET /v1/guide`, and at the bare `GET /`.
//!
//! Served from the binary that answers `/v1/discover`, so it cannot describe an
//! API this daemon does not speak (ticket 08); `docs/service-discovery.md` is a
//! copy pinned to this text by a repository test.

pub(crate) const GUIDE: &str = include_str!("../../../assets/registry-guide.md");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guide_reads_the_variables_and_never_hardcodes_an_address() {
        assert!(GUIDE.contains("CANG_REGISTRY_ADDR"));
        assert!(GUIDE.contains("CANG_REGISTRY_TOKEN"));
        assert!(
            !GUIDE.contains("http://169.254.1.2"),
            "a hardcoded address would go stale the moment the bind changes"
        );
    }

    #[test]
    fn the_guide_names_the_routes_the_daemon_serves() {
        for route in [
            "/v1/health",
            "/v1/discover",
            "/v1/register",
            "/v1/services/",
        ] {
            assert!(GUIDE.contains(route), "the guide omits {route}");
        }
    }
}
