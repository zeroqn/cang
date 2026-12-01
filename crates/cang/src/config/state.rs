use anyhow::{Context, Result, anyhow};
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use crate::runtime::registry::RegistrySettings;
use crate::runtime::registry::server::AuthMode;
use crate::task_rootfs::TaskRootfsBackend;

const APP_DIR_NAME: &str = "cang";
const CONFIG_FILE_NAME: &str = "cang.toml";
const STATE_CONFIG_SECTION: &str = "state";
const STATE_LOCATION_KEY: &str = "location";
const TASK_ROOTFS_CONFIG_SECTION: &str = "task-rootfs";
const TASK_ROOTFS_BACKEND_KEY: &str = "backend";
const ROOT_CONFIG_SECTION: &str = "root";
const ROOT_BLOCK_KEY: &str = "block";
const REGISTRY_CONFIG_SECTION: &str = "registry";
const REGISTRY_BIND_KEY: &str = "bind";
const REGISTRY_PORT_KEY: &str = "port";
const REGISTRY_TTL_KEY: &str = "ttl";
const REGISTRY_AUTH_KEY: &str = "auth";
const REGISTRY_SECRET_KEY: &str = "secret";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CangConfig {
    path: PathBuf,
    loaded: bool,
    state_location_override: Option<PathBuf>,
    task_rootfs_backend: Option<TaskRootfsBackend>,
    root_block: Option<bool>,
    registry_bind: Option<IpAddr>,
    registry_port: Option<u16>,
    registry_ttl: Option<i64>,
    registry_auth: Option<AuthMode>,
    registry_secret: Option<String>,
}

impl CangConfig {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn loaded(&self) -> bool {
        self.loaded
    }

    pub(crate) fn state_location_override(&self) -> Option<&Path> {
        self.state_location_override.as_deref()
    }

    pub(crate) fn task_rootfs_backend(&self) -> Option<TaskRootfsBackend> {
        self.task_rootfs_backend
    }

    /// `[root] block`: whether the guest's `/` is composed over a read-only btrfs
    /// image (the default) or left on the host-composed share. `--no-block-root`
    /// wins over it.
    pub(crate) fn root_block(&self) -> Option<bool> {
        self.root_block
    }

    /// The `[registry]` table, resolved against the settled defaults.
    pub(crate) fn registry_settings(&self) -> Result<RegistrySettings> {
        RegistrySettings::new(
            self.registry_bind,
            self.registry_port,
            self.registry_ttl,
            self.registry_auth,
            self.registry_secret.clone(),
        )
    }

    fn missing(path: PathBuf) -> Self {
        Self {
            path,
            loaded: false,
            state_location_override: None,
            task_rootfs_backend: None,
            root_block: None,
            registry_bind: None,
            registry_port: None,
            registry_ttl: None,
            registry_auth: None,
            registry_secret: None,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ParsedConfig {
    state_location_override: Option<PathBuf>,
    task_rootfs_backend: Option<TaskRootfsBackend>,
    root_block: Option<bool>,
    registry_bind: Option<IpAddr>,
    registry_port: Option<u16>,
    registry_ttl: Option<i64>,
    registry_auth: Option<AuthMode>,
    registry_secret: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    State,
    TaskRootfs,
    Root,
    Registry,
    Unknown,
}

pub(crate) fn read_config(
    xdg_config_home: Option<&Path>,
    home_dir: Option<&Path>,
) -> Result<CangConfig> {
    let config_path = default_config_path(xdg_config_home, home_dir)?;
    read_config_from_path(&config_path)
}

fn default_config_path(xdg_config_home: Option<&Path>, home_dir: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = xdg_config_home {
        return Ok(path.join(APP_DIR_NAME).join(CONFIG_FILE_NAME));
    }

    let home_dir =
        home_dir.ok_or_else(|| anyhow!("HOME is not set and XDG_CONFIG_HOME is not available"))?;
    Ok(home_dir
        .join(".config")
        .join(APP_DIR_NAME)
        .join(CONFIG_FILE_NAME))
}

fn read_config_from_path(config_path: &Path) -> Result<CangConfig> {
    if !config_path.exists() {
        return Ok(CangConfig::missing(config_path.to_path_buf()));
    }

    let contents = fs::read_to_string(config_path)
        .with_context(|| format!("failed to read '{}'", config_path.display()))?;
    let parsed = parse_config(&contents)
        .with_context(|| format!("failed to parse '{}'", config_path.display()))?;

    Ok(CangConfig {
        path: config_path.to_path_buf(),
        loaded: true,
        state_location_override: parsed.state_location_override,
        task_rootfs_backend: parsed.task_rootfs_backend,
        root_block: parsed.root_block,
        registry_bind: parsed.registry_bind,
        registry_port: parsed.registry_port,
        registry_ttl: parsed.registry_ttl,
        registry_auth: parsed.registry_auth,
        registry_secret: parsed.registry_secret,
    })
}

fn parse_config(contents: &str) -> Result<ParsedConfig> {
    let mut section = Section::Unknown;
    let mut parsed = ParsedConfig::default();

    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }

        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = match trimmed[1..trimmed.len() - 1].trim() {
                STATE_CONFIG_SECTION => Section::State,
                TASK_ROOTFS_CONFIG_SECTION => Section::TaskRootfs,
                ROOT_CONFIG_SECTION => Section::Root,
                REGISTRY_CONFIG_SECTION => Section::Registry,
                _ => Section::Unknown,
            };
            continue;
        }

        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();

        match section {
            Section::State if key == STATE_LOCATION_KEY => {
                parsed.state_location_override = Some(parse_state_location_value(value.trim())?);
            }
            Section::TaskRootfs if key == TASK_ROOTFS_BACKEND_KEY => {
                parsed.task_rootfs_backend = Some(parse_task_rootfs_backend_value(value.trim())?);
            }
            Section::Registry => match key {
                REGISTRY_BIND_KEY => {
                    let value = parse_double_quoted_string(value.trim()).ok_or_else(|| {
                        anyhow!("[registry].bind must be a double-quoted IP address")
                    })?;
                    parsed.registry_bind = Some(value.parse::<IpAddr>().map_err(|_| {
                        anyhow!("[registry].bind must be an IP address, for example \"127.0.0.1\"")
                    })?);
                }
                REGISTRY_PORT_KEY => {
                    parsed.registry_port = Some(parse_u16_value(
                        value.trim(),
                        REGISTRY_CONFIG_SECTION,
                        REGISTRY_PORT_KEY,
                    )?);
                }
                REGISTRY_TTL_KEY => {
                    parsed.registry_ttl = Some(parse_i64_value(
                        value.trim(),
                        REGISTRY_CONFIG_SECTION,
                        REGISTRY_TTL_KEY,
                    )?);
                }
                REGISTRY_AUTH_KEY => {
                    let value = parse_double_quoted_string(value.trim()).ok_or_else(|| {
                        anyhow!(
                            "[registry].auth must be a double-quoted string: \"token\" or \"none\""
                        )
                    })?;
                    parsed.registry_auth = Some(AuthMode::parse(value).ok_or_else(|| {
                        anyhow!("[registry].auth must be \"token\" or \"none\", not \"{value}\"")
                    })?);
                }
                REGISTRY_SECRET_KEY => {
                    let value = parse_double_quoted_string(value.trim()).ok_or_else(|| {
                        anyhow!("[registry].secret must be a double-quoted string")
                    })?;
                    parsed.registry_secret = Some(value.to_owned());
                }
                _ => {}
            },
            Section::Root if key == ROOT_BLOCK_KEY => {
                parsed.root_block = Some(parse_bool_value(
                    value.trim(),
                    ROOT_CONFIG_SECTION,
                    ROOT_BLOCK_KEY,
                )?);
            }
            _ => {}
        }
    }

    Ok(parsed)
}

fn parse_state_location_value(value: &str) -> Result<PathBuf> {
    let value = parse_double_quoted_string(value)
        .ok_or_else(|| anyhow!("[state].location must be a double-quoted absolute path"))?;

    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(anyhow!("[state].location must be an absolute path"));
    }

    Ok(path)
}

fn parse_task_rootfs_backend_value(value: &str) -> Result<TaskRootfsBackend> {
    let value = parse_double_quoted_string(value)
        .ok_or_else(|| anyhow!("[task-rootfs].backend must be a double-quoted string"))?;

    TaskRootfsBackend::parse_config_value(value).map_err(|err| anyhow!(err))
}

/// `true`/`false`, unquoted: a boolean key is not a string key, and anything
/// else is an error rather than a silently ignored line.
fn parse_bool_value(value: &str, section: &str, key: &str) -> Result<bool> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(anyhow!("[{section}].{key} must be true or false")),
    }
}

fn parse_u16_value(value: &str, section: &str, key: &str) -> Result<u16> {
    value
        .parse::<u16>()
        .map_err(|_| anyhow!("[{section}].{key} must be a number between 0 and 65535"))
}

fn parse_i64_value(value: &str, section: &str, key: &str) -> Result<i64> {
    value
        .parse::<i64>()
        .map_err(|_| anyhow!("[{section}].{key} must be a whole number"))
}

fn parse_double_quoted_string(value: &str) -> Option<&str> {
    if value.len() < 2 || !value.starts_with('"') || !value.ends_with('"') {
        return None;
    }

    Some(&value[1..value.len() - 1])
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::task_rootfs::TaskRootfsBackend;

    #[test]
    fn default_config_path_prefers_xdg_config_home() {
        let path = crate::config::state::default_config_path(
            Some(Path::new("/tmp/xdg-config")),
            Some(Path::new("/tmp/home")),
        )
        .expect("xdg config path should resolve");

        assert_eq!(path, Path::new("/tmp/xdg-config/cang/cang.toml"));
    }

    #[test]
    fn default_config_path_falls_back_to_home_config() {
        let path = crate::config::state::default_config_path(None, Some(Path::new("/tmp/home")))
            .expect("fallback should work");

        assert_eq!(path, Path::new("/tmp/home/.config/cang/cang.toml"));
    }

    #[test]
    fn read_config_reports_missing_file_diagnostics() {
        let dir = tempfile::tempdir().expect("tempdir should exist");
        let config = crate::config::state::read_config(Some(dir.path()), None)
            .expect("missing config should still resolve");

        assert_eq!(config.path(), &dir.path().join("cang").join("cang.toml"));
        assert!(!config.loaded());
        assert_eq!(config.state_location_override(), None);
        assert_eq!(config.task_rootfs_backend(), None);
        assert_eq!(config.root_block(), None);
    }

    #[test]
    fn parse_config_accepts_the_root_block_key() {
        let off = crate::config::state::parse_config("[root]\nblock = false\n")
            .expect("config should parse");
        let on = crate::config::state::parse_config("[root]\nblock = true\n")
            .expect("config should parse");

        assert_eq!(off.root_block, Some(false));
        assert_eq!(on.root_block, Some(true));
    }

    #[test]
    fn parse_config_rejects_a_root_block_that_is_not_a_boolean() {
        let err = crate::config::state::parse_config("[root]\nblock = \"false\"\n")
            .expect_err("a quoted boolean should fail");

        assert!(err.to_string().contains("must be true or false"));
    }

    #[test]
    fn parse_config_accepts_state_location_and_task_rootfs_backend() {
        let config = crate::config::state::parse_config(
            "[state]\nlocation = \"/tmp/custom/\"\n\n[task-rootfs]\nbackend = \"fuse-overlay\"\n",
        )
        .expect("config should parse");

        assert_eq!(
            config.state_location_override.as_deref(),
            Some(Path::new("/tmp/custom/"))
        );
        assert_eq!(
            config.task_rootfs_backend,
            Some(TaskRootfsBackend::FuseOverlay)
        );
    }

    #[test]
    fn parse_config_rejects_relative_state_location() {
        let err = crate::config::state::parse_config("[state]\nlocation = \"relative/path\"\n")
            .expect_err("relative path should fail");

        assert!(err.to_string().contains("absolute path"));
    }

    #[test]
    fn parse_config_rejects_invalid_task_rootfs_backend() {
        let err = crate::config::state::parse_config("[task-rootfs]\nbackend = \"auto\"\n")
            .expect_err("auto backend should fail");

        assert!(err.to_string().contains("task rootfs backend"));
    }

    #[test]
    fn parse_config_rejects_malformed_known_key_values() {
        let state_err = crate::config::state::parse_config("[state]\nlocation = /tmp/custom\n")
            .expect_err("unquoted state path should fail");
        let backend_err =
            crate::config::state::parse_config("[task-rootfs]\nbackend = fuse-overlay\n")
                .expect_err("unquoted backend should fail");

        assert!(state_err.to_string().contains("double-quoted"));
        assert!(backend_err.to_string().contains("double-quoted"));
    }

    #[test]
    fn parser_ignores_unknown_sections_and_keys() {
        let config = crate::config::state::parse_config(
            "[unknown-section]\nlocation = \"/tmp/wrong\"\n[task-rootfs]\nunknown = \"auto\"\n",
        )
        .expect("unknown config should be ignored");

        assert_eq!(config.state_location_override, None);
        assert_eq!(config.task_rootfs_backend, None);
        assert_eq!(config.root_block, None);
    }
}
