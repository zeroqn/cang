//! Container registry auth and configuration parity for kiri-image pulls.
//!
//! Reads the same user configuration Buildah/Podman read where kiri-image
//! has a matching hook:
//!
//! - `$REGISTRY_AUTH_FILE`, else `$XDG_CONFIG_HOME/containers/auth.json`
//!   (falling back to `$HOME/.config/containers/auth.json`): `auths` entries
//!   with `auth`, `username`/`password`, `identitytoken` or `registrytoken`.
//!   Docker Hub aliases (`index.docker.io`, `registry-1.docker.io`) match
//!   `docker.io`; scheme and `/v1/` suffixes are normalized.
//! - `$CONTAINERS_REGISTRIES_CONF`, else `/etc/containers/registries.conf`,
//!   its `registries.conf.d/*.conf` drop-ins, and the user
//!   `$XDG_CONFIG_HOME/containers/registries.conf` + drop-ins:
//!   `insecure = true` entries become kiri's insecure host list, Docker Hub
//!   mirrors become kiri's `RegistryConfig.mirrors`, and non-Docker-Hub
//!   mirrors are tried by cang before the registry itself.
//!
//! Unsupported items are reported as warnings rather than silently dropped:
//! credential helpers (`credsStore`/`credHelpers`), per-registry CA bundles in
//! `containers/certs.d` (use `SSL_CERT_FILE`, `SSL_CERT_DIR` or the system
//! trust store, which kiri-image already honours), `blocked` registries,
//! v1 search registries, and malformed config entries. Proxy environment
//! variables (`HTTPS_PROXY`, `NO_PROXY`) and `SSL_CERT_FILE`/`SSL_CERT_DIR`
//! keep kiri-image's native behaviour.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use kiri_image::{Credentials, Insecure, Mirror, RegistryConfig};

#[derive(Debug, Default)]
pub(crate) struct ContainerRegistrySettings {
    credentials: BTreeMap<String, Credentials>,
    pub(crate) config: RegistryConfig,
    non_hub_mirrors: BTreeMap<String, Vec<Mirror>>,
    blocked_registries: Vec<String>,
    pub(crate) warnings: Vec<String>,
}

impl ContainerRegistrySettings {
    pub(crate) fn credentials_for(&self, registry: &str) -> Option<Credentials> {
        self.credentials
            .get(&normalize_registry_key(registry))
            .cloned()
    }

    pub(crate) fn mirrors_for(&self, registry: &str) -> Vec<Mirror> {
        self.non_hub_mirrors
            .get(&normalize_registry_key(registry))
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn blocked_registry_for(&self, registry: &str) -> Option<String> {
        let host = normalize_registry_key(registry);
        self.blocked_registries.iter().find_map(|blocked| {
            let blocked = normalize_registry_key(blocked);
            if blocked == host {
                return Some(blocked);
            }
            if let Some(suffix) = blocked.strip_prefix("*.") {
                return host
                    .strip_suffix(suffix)
                    .filter(|prefix| prefix.ends_with('.'))
                    .map(|_| blocked.clone());
            }
            None
        })
    }
}

/// Loads user container auth and registry configuration from the environment.
pub(crate) fn load_settings() -> ContainerRegistrySettings {
    let env = |key: &str| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let home = env("HOME").map(PathBuf::from);
    let xdg = env("XDG_CONFIG_HOME").map(PathBuf::from);
    let user_config = xdg.or_else(|| home.as_ref().map(|home| home.join(".config")));
    let home_config = home.as_ref().map(|home| home.join(".config"));
    let auth_path = env("REGISTRY_AUTH_FILE").map(PathBuf::from).or_else(|| {
        let primary = user_config
            .as_ref()
            .map(|config| config.join("containers/auth.json"));
        let fallback = home_config
            .as_ref()
            .map(|config| config.join("containers/auth.json"));
        match primary {
            Some(path) if path.is_file() => Some(path),
            _ => fallback.or(primary),
        }
    });
    let registry_paths = if let Some(path) = env("CONTAINERS_REGISTRIES_CONF") {
        vec![PathBuf::from(path)]
    } else {
        let mut paths = vec![PathBuf::from("/etc/containers/registries.conf")];
        push_conf_d(&mut paths, Path::new("/etc/containers/registries.conf.d"));
        if let Some(config) = &user_config {
            paths.push(config.join("containers/registries.conf"));
            push_conf_d(&mut paths, &config.join("containers/registries.conf.d"));
        }
        paths
    };
    let certs_dirs: Vec<PathBuf> = [
        Some(PathBuf::from("/etc/containers/certs.d")),
        user_config.map(|config| config.join("containers/certs.d")),
    ]
    .into_iter()
    .flatten()
    .collect();
    load_settings_from(auth_path.as_deref(), &registry_paths, &certs_dirs)
}

fn push_conf_d(paths: &mut Vec<PathBuf>, dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "conf"))
        .collect();
    files.sort();
    paths.extend(files);
}

pub(crate) fn load_settings_from(
    auth_path: Option<&Path>,
    registry_paths: &[PathBuf],
    certs_dirs: &[PathBuf],
) -> ContainerRegistrySettings {
    let mut settings = ContainerRegistrySettings::default();
    if let Some(path) = auth_path
        && path.is_file()
    {
        match fs::read_to_string(path) {
            Ok(text) => match parse_auth_json(&text) {
                Ok(parsed) => {
                    settings.credentials = parsed.credentials;
                    settings.warnings.extend(parsed.warnings);
                }
                Err(err) => settings.warnings.push(format!(
                    "ignoring container auth file '{}': {err:#}",
                    path.display()
                )),
            },
            Err(err) => settings.warnings.push(format!(
                "failed to read container auth file '{}': {err}",
                path.display()
            )),
        }
    }
    let mut parsed_conf = ParsedRegistriesConf::default();
    for path in registry_paths {
        if !path.is_file() {
            continue;
        }
        match fs::read_to_string(path) {
            Ok(text) => match parse_registries_conf(&text) {
                Ok(parsed) => merge_registries_conf(&mut parsed_conf, parsed),
                Err(err) => settings.warnings.push(format!(
                    "ignoring registries config '{}': {err:#}",
                    path.display()
                )),
            },
            Err(err) => settings.warnings.push(format!(
                "failed to read registries config '{}': {err}",
                path.display()
            )),
        }
    }
    apply_registries_conf(&parsed_conf, &mut settings);
    for dir in certs_dirs {
        if has_certs_d_bundles(dir) {
            settings.warnings.push(format!(
                "per-registry CA bundles under '{}' are not supported by kiri-image; add the CA to SSL_CERT_FILE, SSL_CERT_DIR or the system trust store",
                dir.display()
            ));
        }
    }
    settings.warnings.sort();
    settings.warnings.dedup();
    settings
}

#[derive(Debug, Default)]
pub(crate) struct ParsedAuth {
    pub(crate) credentials: BTreeMap<String, Credentials>,
    pub(crate) warnings: Vec<String>,
}

pub(crate) fn parse_auth_json(text: &str) -> anyhow::Result<ParsedAuth> {
    let value: serde_json::Value = serde_json::from_str(text)?;
    let mut parsed = ParsedAuth::default();
    if let Some(auths) = value.get("auths").and_then(serde_json::Value::as_object) {
        for (key, entry) in auths {
            let Some(object) = entry.as_object() else {
                continue;
            };
            let field = |name: &str| {
                object
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .and_then(|(_, value)| value.as_str())
                    .map(str::to_owned)
            };
            let mut credentials = Credentials {
                server_address: key.clone(),
                ..Default::default()
            };
            if let Some(auth) = field("auth")
                && let Some(bytes) = kiri_image::b64::decode(&auth)
                && let Ok(decoded) = String::from_utf8(bytes)
                && let Some((username, password)) = decoded.split_once(':')
            {
                credentials.username = username.to_owned();
                credentials.password = password.to_owned();
            }
            if let Some(username) = field("username") {
                credentials.username = username;
            }
            if let Some(password) = field("password") {
                credentials.password = password;
            }
            if let Some(token) = field("identitytoken") {
                credentials.identity_token = token;
            }
            if let Some(token) = field("registrytoken") {
                credentials.registry_token = token;
            }
            if credentials.username.is_empty()
                && credentials.password.is_empty()
                && credentials.identity_token.is_empty()
                && credentials.registry_token.is_empty()
            {
                continue;
            }
            parsed
                .credentials
                .insert(normalize_registry_key(key), credentials);
        }
    }
    if let Some(helpers) = value
        .get("credHelpers")
        .and_then(serde_json::Value::as_object)
    {
        for key in helpers.keys() {
            parsed.warnings.push(format!(
                "credential helper for '{key}' is not supported; use auth.json credentials"
            ));
        }
    }
    if let Some(store) = value
        .get("credsStore")
        .and_then(serde_json::Value::as_str)
        .filter(|store| !store.is_empty())
    {
        parsed.warnings.push(format!(
            "credential store '{store}' is not supported; use auth.json credentials"
        ));
    }
    Ok(parsed)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ParsedRegistriesConf {
    pub(crate) v1_insecure: Vec<String>,
    pub(crate) v1_blocked: Vec<String>,
    pub(crate) registries: Vec<RegistryEntry>,
    pub(crate) warnings: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RegistryEntry {
    pub(crate) location: String,
    pub(crate) insecure: bool,
    pub(crate) blocked: bool,
    pub(crate) mirrors: Vec<MirrorEntry>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct MirrorEntry {
    pub(crate) location: String,
    pub(crate) insecure: bool,
}

fn merge_registries_conf(into: &mut ParsedRegistriesConf, other: ParsedRegistriesConf) {
    into.v1_insecure.extend(other.v1_insecure);
    into.v1_blocked.extend(other.v1_blocked);
    into.registries.extend(other.registries);
    into.warnings.extend(other.warnings);
}

pub(crate) fn parse_registries_conf(text: &str) -> anyhow::Result<ParsedRegistriesConf> {
    #[derive(Clone, Copy)]
    enum Mode {
        None,
        Insecure,
        Search,
        Block,
        Registry,
        Mirror,
    }
    let mut parsed = ParsedRegistriesConf::default();
    let mut mode = Mode::None;
    let mut current_registry: Option<usize> = None;
    for raw_line in text.lines() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[registry]]" {
            parsed.registries.push(RegistryEntry::default());
            current_registry = Some(parsed.registries.len() - 1);
            mode = Mode::Registry;
            continue;
        }
        if line == "[[registry.mirror]]" {
            if let Some(index) = current_registry {
                parsed.registries[index]
                    .mirrors
                    .push(MirrorEntry::default());
                mode = Mode::Mirror;
            } else {
                parsed.warnings.push(
                    "ignoring [[registry.mirror]] without a preceding [[registry]]".to_owned(),
                );
                mode = Mode::None;
            }
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            mode = match line {
                "[registries.insecure]" => Mode::Insecure,
                "[registries.search]" => Mode::Search,
                "[registries.block]" => Mode::Block,
                _ => Mode::None,
            };
            current_registry = None;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match mode {
            Mode::Insecure if key == "registries" => {
                parsed.v1_insecure.extend(parse_string_array(value)?);
            }
            Mode::Search if key == "registries" => {
                let search = parse_string_array(value)?;
                if !search.is_empty() {
                    parsed.warnings.push(format!(
                        "unqualified-search-registries are not supported; image references need an explicit registry (found {})",
                        search.join(", ")
                    ));
                }
            }
            Mode::Block if key == "registries" => {
                parsed.v1_blocked.extend(parse_string_array(value)?);
            }
            Mode::Registry => {
                if let Some(index) = current_registry
                    && let Some(entry) = parsed.registries.get_mut(index)
                {
                    match key {
                        "location" | "prefix" => {
                            if entry.location.is_empty() || key == "location" {
                                entry.location = parse_toml_string(value)?;
                            }
                        }
                        "insecure" => entry.insecure = parse_toml_bool(value)?,
                        "blocked" => entry.blocked = parse_toml_bool(value)?,
                        _ => {}
                    }
                }
            }
            Mode::Mirror => {
                if let Some(index) = current_registry
                    && let Some(entry) = parsed.registries.get_mut(index)
                    && let Some(mirror) = entry.mirrors.last_mut()
                {
                    match key {
                        "location" => mirror.location = parse_toml_string(value)?,
                        "insecure" => mirror.insecure = parse_toml_bool(value)?,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(parsed)
}

fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    for (index, character) in line.char_indices() {
        match character {
            '"' | '\'' => {
                if quote == Some(character) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(character);
                }
            }
            '#' if quote.is_none() => return &line[..index],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(value: &str) -> anyhow::Result<String> {
    let value = value.trim();
    let quote = value
        .chars()
        .next()
        .filter(|character| *character == '"' || *character == '\'')
        .ok_or_else(|| anyhow::anyhow!("expected a quoted string, got '{value}'"))?;
    let inner = value
        .strip_prefix(quote)
        .and_then(|rest| rest.strip_suffix(quote))
        .ok_or_else(|| anyhow::anyhow!("unterminated string '{value}'"))?;
    if quote == '"' {
        Ok(inner.replace("\\\"", "\"").replace("\\\\", "\\"))
    } else {
        Ok(inner.to_owned())
    }
}

fn parse_toml_bool(value: &str) -> anyhow::Result<bool> {
    match value.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => anyhow::bail!("expected true or false, got '{other}'"),
    }
}

fn parse_string_array(value: &str) -> anyhow::Result<Vec<String>> {
    let value = value.trim();
    let inner = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .ok_or_else(|| anyhow::anyhow!("expected an array, got '{value}'"))?;
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for character in inner.chars() {
        match character {
            '"' | '\'' => {
                if quote == Some(character) {
                    items.push(std::mem::take(&mut current));
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(character);
                } else {
                    current.push(character);
                }
            }
            ',' if quote.is_none() => {
                current.clear();
            }
            c if quote.is_some() => current.push(c),
            _ => {}
        }
    }
    if quote.is_some() {
        anyhow::bail!("unterminated array string in '{value}'");
    }
    Ok(items)
}

fn apply_registries_conf(parsed: &ParsedRegistriesConf, settings: &mut ContainerRegistrySettings) {
    settings.warnings.extend(parsed.warnings.iter().cloned());
    for entry in &parsed.v1_insecure {
        add_insecure(&mut settings.config, entry, &mut settings.warnings);
    }
    settings
        .blocked_registries
        .extend(parsed.v1_blocked.iter().cloned());
    for registry in &parsed.registries {
        if registry.location.is_empty() {
            settings
                .warnings
                .push("ignoring [[registry]] without a location".to_owned());
            continue;
        }
        let host = registry_host(&registry.location);
        if registry.insecure {
            add_insecure(&mut settings.config, &host, &mut settings.warnings);
        }
        if registry.blocked {
            settings.blocked_registries.push(registry.location.clone());
        }
        let is_hub = normalize_registry_key(&host) == "docker.io";
        for mirror in &registry.mirrors {
            if mirror.location.is_empty() {
                settings.warnings.push(format!(
                    "ignoring mirror without a location for '{}'",
                    registry.location
                ));
                continue;
            }
            let mirror_host = registry_host(&mirror.location);
            if mirror.insecure {
                add_insecure(&mut settings.config, &mirror_host, &mut settings.warnings);
            }
            let address = if mirror.location.contains("://") {
                mirror.location.clone()
            } else if mirror.insecure {
                format!("http://{}", mirror.location)
            } else {
                mirror.location.clone()
            };
            match Mirror::parse(&address) {
                Ok(mirror) => {
                    if is_hub {
                        if !settings.config.mirrors.contains(&mirror) {
                            settings.config.mirrors.push(mirror);
                        }
                    } else {
                        let list = settings
                            .non_hub_mirrors
                            .entry(normalize_registry_key(&host))
                            .or_default();
                        if !list.contains(&mirror) {
                            list.push(mirror);
                        }
                    }
                }
                Err(err) => settings
                    .warnings
                    .push(format!("ignoring mirror '{}': {err}", mirror.location)),
            }
        }
    }
}

fn add_insecure(config: &mut RegistryConfig, entry: &str, warnings: &mut Vec<String>) {
    let host = registry_host(entry);
    match Insecure::parse(&host) {
        Ok(insecure) => {
            if !config.insecure.contains(&insecure) {
                config.insecure.push(insecure);
            }
        }
        Err(err) => warnings.push(format!("ignoring insecure registry '{entry}': {err}")),
    }
}

fn has_certs_d_bundles(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            if has_certs_d_bundles(&path) {
                return true;
            }
        } else if path
            .extension()
            .is_some_and(|ext| ext == "crt" || ext == "cert")
        {
            return true;
        }
    }
    false
}

fn registry_host(location: &str) -> String {
    let trimmed = location.trim();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    without_scheme
        .split('/')
        .next()
        .unwrap_or(without_scheme)
        .trim()
        .to_owned()
}

pub(crate) fn normalize_registry_key(raw: &str) -> String {
    let authority = registry_host(raw).to_ascii_lowercase();
    match authority.as_str() {
        "index.docker.io" | "registry-1.docker.io" | "registry.hub.docker.com" | "docker.io" => {
            "docker.io".to_owned()
        }
        _ => authority,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_auth_json_entries_and_normalizes_docker_hub_aliases() {
        let parsed = parse_auth_json(
            r#"{
              "auths": {
                "https://index.docker.io/v1/": {"auth": "ZG9ja2VyOnNlY3JldA=="},
                "127.0.0.1:43409": {"username": "probeuser", "password": "pw"},
                "ghcr.io": {"identitytoken": "refresh"}
              },
              "credHelpers": {"registry.example": "pass"}
            }"#,
        )
        .unwrap();
        assert_eq!(parsed.warnings.len(), 1);
        assert!(parsed.warnings[0].contains("credential helper"));
        let hub = parsed.credentials.get("docker.io").unwrap();
        assert_eq!(
            (hub.username.as_str(), hub.password.as_str()),
            ("docker", "secret")
        );
        let local = parsed.credentials.get("127.0.0.1:43409").unwrap();
        assert_eq!(
            (local.username.as_str(), local.password.as_str()),
            ("probeuser", "pw")
        );
        assert_eq!(
            parsed.credentials.get("ghcr.io").unwrap().identity_token,
            "refresh"
        );
    }

    #[test]
    fn credentials_match_scheme_and_path_spellings_of_the_same_registry() {
        let parsed = parse_auth_json(
            r#"{"auths": {"https://registry.example:5000/v2/": {"username": "u", "password": "p"}}}"#,
        )
        .unwrap();
        let settings = ContainerRegistrySettings {
            credentials: parsed.credentials,
            ..Default::default()
        };
        assert!(settings.credentials_for("registry.example:5000").is_some());
        assert!(settings.credentials_for("REGISTRY.EXAMPLE:5000").is_some());
        assert!(settings.credentials_for("other.example").is_none());
    }

    #[test]
    fn parses_v2_registries_conf_insecure_and_mirrors() {
        let parsed = parse_registries_conf(
            r#"
              [[registry]]
              location = "registry.lan:5000"
              insecure = true
              [[registry.mirror]]
              location = "mirror.lan:5000"
              insecure = true
              [[registry]]
              location = "docker.io"
              [[registry.mirror]]
              location = "https://mirror.example.com/docker.io"
            "#,
        )
        .unwrap();
        let mut settings = ContainerRegistrySettings::default();
        apply_registries_conf(&parsed, &mut settings);
        assert!(settings.config.is_insecure("registry.lan:5000"));
        assert_eq!(settings.mirrors_for("registry.lan:5000").len(), 1);
        assert_eq!(
            settings.mirrors_for("registry.lan:5000")[0].host,
            "mirror.lan:5000"
        );
        assert_eq!(settings.config.mirrors.len(), 1);
        assert_eq!(settings.config.mirrors[0].host, "mirror.example.com");
        assert_eq!(
            settings.config.mirrors[0].prefix.as_deref(),
            Some("docker.io")
        );
    }

    #[test]
    fn parses_v1_insecure_list_and_warns_on_search_and_block() {
        let parsed = parse_registries_conf(
            r#"
              [registries.search]
              registries = ['docker.io']
              [registries.insecure]
              registries = ['myregistry.local:5000']
              [registries.block]
              registries = ['blocked.local']
            "#,
        )
        .unwrap();
        let mut settings = ContainerRegistrySettings::default();
        apply_registries_conf(&parsed, &mut settings);
        assert!(settings.config.is_insecure("myregistry.local:5000"));
        assert!(
            settings
                .warnings
                .iter()
                .any(|w| w.contains("unqualified-search"))
        );
        assert_eq!(
            settings.blocked_registry_for("blocked.local"),
            Some("blocked.local".to_owned())
        );
    }
}
