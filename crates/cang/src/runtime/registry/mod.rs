//! The host-side service registry: `cang registry serve | status | stop`.
//!
//! Tickets 04-08 settled this module's contract. In one paragraph: a detached
//! daemon per state root, bound to loopback by default, holding a memory-only
//! lease table (30s TTL, renewed by re-registering), serving a DNS-SD-shaped
//! catalogue to guests that present a stateless HMAC token, and answering a
//! `pid`-identity status file that lets a second `cang` adopt it instead of
//! starting a rival.

pub(crate) mod auth;
pub(crate) mod guide;
pub(crate) mod server;
pub(crate) mod store;

use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::runtime::digest::sha256_hex;
use crate::runtime::registry::server::{
    AuthMode, DEFAULT_BIND, DEFAULT_PORT, RegistryConfig, serve_bound,
};
use crate::runtime::registry::store::TTL_DEFAULT_SECS;

/// The address every guest already carries in `/etc/hosts` for the host's
/// assigned address, and the constant a `0.0.0.0` bind makes reachable.
pub(crate) const GUEST_CONSTANT_ADDR: &str = "169.254.1.2";
const STATUS_VERSION: u32 = 1;
const SECRET_BYTES: usize = 32;

/// `[registry]` from `cang.toml`, resolved with defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegistrySettings {
    bind: IpAddr,
    port: u16,
    ttl_secs: i64,
    auth: AuthMode,
    register_secret: Option<String>,
}

impl Default for RegistrySettings {
    fn default() -> Self {
        Self {
            bind: DEFAULT_BIND
                .parse()
                .expect("the default bind is a literal IP"),
            port: DEFAULT_PORT,
            ttl_secs: TTL_DEFAULT_SECS,
            auth: AuthMode::Token,
            register_secret: None,
        }
    }
}

impl RegistrySettings {
    pub(crate) fn register_secret(&self) -> Option<&str> {
        self.register_secret.as_deref()
    }

    /// Built from the parsed `[registry]` table; an explicit `bind` beyond
    /// loopback is what makes `register` need a secret (ticket 07).
    pub(crate) fn new(
        bind: Option<IpAddr>,
        port: Option<u16>,
        ttl_secs: Option<i64>,
        auth: Option<AuthMode>,
        register_secret: Option<String>,
    ) -> Result<Self> {
        let mut settings = Self::default();
        if let Some(bind) = bind {
            settings.bind = bind;
        }
        if let Some(port) = port {
            settings.port = port;
        }
        if let Some(ttl_secs) = ttl_secs {
            if !(store::TTL_MIN_SECS..=store::TTL_MAX_SECS).contains(&ttl_secs) {
                bail!(
                    "[registry].ttl must be between {} and {} seconds",
                    store::TTL_MIN_SECS,
                    store::TTL_MAX_SECS
                );
            }
            settings.ttl_secs = ttl_secs;
        }
        if let Some(auth) = auth {
            settings.auth = auth;
        }
        settings.register_secret = register_secret;
        if !settings.bind.is_loopback() && settings.register_secret.is_none() {
            bail!(
                "[registry].bind is {} - a registry reachable from off-box must also set [registry].secret so register needs it",
                settings.bind
            );
        }
        Ok(settings)
    }
}

/// The `pid`-identity half of the status file: a reused pid must never be
/// mistaken for the daemon that wrote the record.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StatusRecord {
    pub(crate) version: u32,
    pub(crate) pid: u32,
    pub(crate) proc_start_time_ticks: u64,
    pub(crate) boot_id: String,
    pub(crate) bind: String,
    pub(crate) port: u16,
    /// The address a guest must dial, which is what `cang registry status`
    /// prints so the read-back and the guest's value are the same string.
    pub(crate) dial_addr: String,
    pub(crate) auth: String,
    pub(crate) started_at_unix_secs: i64,
}

impl StatusRecord {
    pub(crate) fn guest_url(&self) -> String {
        format!("http://{}:{}", self.dial_addr, self.port)
    }
}

/// `/tmp/cang-<uid>/registry`, 0700 - outside the state root because the daemon
/// does not survive a reboot and neither should its record (ticket 04).
pub(crate) fn status_dir_for_uid(uid: u32) -> PathBuf {
    std::env::temp_dir()
        .join(format!("cang-{uid}"))
        .join("registry")
}

pub(crate) fn status_dir() -> PathBuf {
    status_dir_for_uid(unsafe { libc::getuid() })
}

fn key_for(app_dir: &Path) -> String {
    sha256_hex(app_dir.to_string_lossy().as_bytes())
}

pub(crate) fn status_file(app_dir: &Path) -> PathBuf {
    status_dir().join(format!("{}.json", key_for(app_dir)))
}

pub(crate) fn secret_file(app_dir: &Path) -> PathBuf {
    status_dir().join(format!("{}.secret", key_for(app_dir)))
}

fn ensure_status_dir() -> Result<()> {
    let dir = status_dir();
    fs::create_dir_all(&dir).with_context(|| format!("failed to create '{}'", dir.display()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to restrict '{}'", dir.display()))?;
    Ok(())
}

/// The daemon's HMAC secret, created on first use and reused afterwards so a
/// daemon restart does not invalidate living guests.
pub(crate) fn load_or_create_secret(app_dir: &Path) -> Result<Vec<u8>> {
    let path = secret_file(app_dir);
    if let Ok(bytes) = fs::read(&path) {
        let trimmed: Vec<u8> = bytes
            .into_iter()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }
    ensure_status_dir()?;
    let mut secret = vec![0u8; SECRET_BYTES];
    let mut urandom = fs::File::open("/dev/urandom")
        .context("failed to open /dev/urandom for the registry secret")?;
    urandom
        .read_exact(&mut secret)
        .context("failed to read the registry secret")?;
    let encoded = secret
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    // Written through a temporary name and renamed into place: a launch mints
    // its token from this file while the daemon may be reading it, and a reader
    // that catches a half-written file would mint from a secret the daemon is
    // not using (every token then 401s).
    let staging = path.with_extension("secret.partial");
    fs::write(&staging, &encoded)
        .with_context(|| format!("failed to write '{}'", staging.display()))?;
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to restrict '{}'", staging.display()))?;
    fs::rename(&staging, &path)
        .with_context(|| format!("failed to install '{}'", path.display()))?;
    // The **encoded** text is the key every reader will load, so it is what the
    // creator must use too. Returning the raw bytes here (while the file holds
    // their hex) gives the creating daemon a different key from every later
    // reader: it verifies with one value and every launch mints with the other,
    // so every token is 401 until the daemon is restarted - which is exactly what
    // `tools/registry-cang-smoke`'s `host-token-accepted` arm caught live.
    let key = encoded.into_bytes();
    // A hash prefix, not the secret: if a daemon and a launch ever disagree about
    // which secret is in force, this line says so without leaking the key.
    tracing::debug!(
        target: "cang::registry",
        secret_file = %path.display(),
        secret_fingerprint = %crate::runtime::digest::sha256_hex(&key)[..8],
        "registry secret created"
    );
    Ok(key)
}

pub(crate) fn mint_token(app_dir: &Path, label: &str) -> Result<String> {
    let secret = load_or_create_secret(app_dir)?;
    Ok(auth::mint(&secret, label))
}

/// The token `cang registry serve` mints for `label`, from a secret it creates if
/// needed - the launch path calls this before any daemon exists, so a later
/// `serve` reuses the same secret and the same tokens keep working.
pub(crate) fn read_status(app_dir: &Path) -> Result<Option<StatusRecord>> {
    let path = status_file(app_dir);
    match fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<StatusRecord>(&text) {
            Ok(record) => Ok(Some(record)),
            Err(err) => {
                tracing::warn!(
                    target: "cang::registry",
                    path = %path.display(),
                    error = %err,
                    "ignoring an unreadable registry status file"
                );
                Ok(None)
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("failed to read '{}'", path.display())),
    }
}

fn write_status(app_dir: &Path, record: &StatusRecord) -> Result<()> {
    ensure_status_dir()?;
    let path = status_file(app_dir);
    let text = serde_json::to_string_pretty(record)?;
    fs::write(&path, text).with_context(|| format!("failed to write '{}'", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to restrict '{}'", path.display()))?;
    Ok(())
}

fn remove_status(app_dir: &Path) -> Result<()> {
    match fs::remove_file(status_file(app_dir)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).context("failed to remove the registry status file"),
    }
}

/// The 22nd field of `/proc/<pid>/stat`: process start time in clock ticks.
pub(crate) fn process_start_time_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `comm` may contain spaces and parentheses, so split after its closing one.
    let tail = stat.rsplit_once(')').map(|(_, tail)| tail)?;
    tail.split_whitespace().nth(19)?.parse().ok()
}

pub(crate) fn boot_id() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|text| text.trim().to_owned())
}

/// Whether the process that wrote `record` is still the process we would signal.
pub(crate) fn record_is_live(record: &StatusRecord) -> bool {
    if let Some(current) = boot_id()
        && current != record.boot_id
    {
        return false;
    }
    match process_start_time_ticks(record.pid) {
        Some(ticks) => ticks == record.proc_start_time_ticks,
        None => false,
    }
}

/// The host's default-route gateway - the address a guest dials to reach a
/// loopback-bound daemon (`--map-host-loopback`, measured in ticket 03).
pub(crate) fn default_gateway_ipv4() -> Option<Ipv4Addr> {
    let routes = fs::read_to_string("/proc/net/route").ok()?;
    for line in routes.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 3 {
            continue;
        }
        let destination = fields[1];
        let gateway = fields[2];
        if destination != "00000000" {
            continue;
        }
        let raw = u32::from_str_radix(gateway, 16).ok()?;
        // `/proc/net/route` prints the address in host byte order.
        let address = Ipv4Addr::from(raw.swap_bytes());
        if !address.is_unspecified() {
            return Some(address);
        }
    }
    None
}

fn dial_addr_string(bind: IpAddr) -> String {
    match bind.is_loopback() {
        true => default_gateway_ipv4()
            .map(|gateway| gateway.to_string())
            .unwrap_or_else(|| GUEST_CONSTANT_ADDR.to_owned()),
        false => GUEST_CONSTANT_ADDR.to_owned(),
    }
}

pub(crate) fn registry_config(
    settings: &RegistrySettings,
    app_dir: &Path,
) -> Result<RegistryConfig> {
    Ok(RegistryConfig {
        bind: settings.bind,
        port: settings.port,
        ttl_secs: settings.ttl_secs,
        auth: settings.auth,
        secret: load_or_create_secret(app_dir)?,
        register_secret: settings.register_secret.clone(),
        dial_addr: dial_addr_string(settings.bind),
    })
}

/// Start the daemon in this process. Adopts an already-running registry rather
/// than starting a rival (ticket 04).
pub(crate) fn serve(settings: &RegistrySettings, app_dir: &Path) -> Result<()> {
    if let Some(record) = read_status(app_dir)? {
        if record_is_live(&record) {
            println!(
                "registry already running (pid {}, guests use {})",
                record.pid,
                record.guest_url()
            );
            return Ok(());
        }
        tracing::info!(
            target: "cang::registry",
            pid = record.pid,
            "reclaiming a status file whose process is gone"
        );
        remove_status(app_dir)?;
    }

    let config = registry_config(settings, app_dir)?;
    let address = SocketAddr::new(config.bind, config.port);
    let listener = TcpListener::bind(address).with_context(|| {
        format!("failed to bind the registry to {address}; is another process holding that port?")
    })?;
    let port = listener
        .local_addr()
        .map(|local| local.port())
        .unwrap_or(config.port);
    let record = StatusRecord {
        version: STATUS_VERSION,
        pid: std::process::id(),
        proc_start_time_ticks: process_start_time_ticks(std::process::id()).unwrap_or_default(),
        boot_id: boot_id().unwrap_or_default(),
        bind: config.bind.to_string(),
        port,
        dial_addr: config.dial_addr.clone(),
        auth: config.auth.as_str().to_owned(),
        started_at_unix_secs: store::now_unix_secs(),
    };
    write_status(app_dir, &record)?;
    println!(
        "registry listening on {}:{port} (auth={}, guests use {})",
        config.bind,
        config.auth.as_str(),
        record.guest_url()
    );

    // Confinement is applied here, after the status file exists and before the
    // first client is answered, so the ruleset never has to allow writing it.
    // The seccomp policy lives in `/nix/store`, which the registry ruleset does
    // not grant, so it is read and compiled first and installed second.
    let seccomp = crate::runtime::seccomp::compile_registry_policy()?;
    crate::runtime::landlock::apply_registry_rules(config.port, &status_dir())?;
    crate::runtime::seccomp::apply_registry_policy(&seccomp)?;

    let result = serve_bound(listener, config);
    let _ = remove_status(app_dir);
    result
}

/// `--registry auto|on|off|<url>`: what this launch may do about the registry
/// (ticket 04's flag, ticket 06's address plumbing).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum RegistryMode {
    /// Start a daemon if none runs, best effort: if that fails the launch
    /// continues without a registry and says so once.
    #[default]
    Auto,
    /// Start one if needed and verify it answers before the guest boots;
    /// fail the launch otherwise.
    On,
    /// Never hand over an address.
    Off,
    /// Hand over this address instead of the daemon's own.
    Url(String),
}

impl RegistryMode {
    pub(crate) fn parse(value: Option<&str>) -> Result<Self> {
        match value.map(str::trim) {
            None | Some("") | Some("auto") => Ok(Self::Auto),
            Some("on") => Ok(Self::On),
            Some("off") => Ok(Self::Off),
            Some(url) if url.starts_with("http://") || url.starts_with("https://") => {
                Ok(Self::Url(url.to_owned()))
            }
            Some(other) => bail!(
                "--registry takes auto, on, off or a URL starting with http:// - not '{other}'"
            ),
        }
    }
}

/// The two values a guest needs, or `None` when this launch has no registry.
///
/// `label` is the guest's own hostname: that is the identity the token proves and
/// the label `foo` registers against (ticket 07).
pub(crate) fn resolve_for_launch(
    mode: &RegistryMode,
    settings: &RegistrySettings,
    app_dir: &Path,
    label: &str,
) -> Result<Option<(String, String)>> {
    let url = match mode {
        RegistryMode::Off => return Ok(None),
        RegistryMode::Url(url) => url.clone(),
        RegistryMode::Auto | RegistryMode::On => match running_url(app_dir)? {
            Some(url) => url,
            None => match start_detached(settings, app_dir) {
                Ok(url) => url,
                Err(err) if matches!(mode, RegistryMode::Auto) => {
                    tracing::info!(
                        target: "cang::registry",
                        error = %err,
                        "no registry for this launch (auto mode continues without one)"
                    );
                    eprintln!("cang: no registry for this launch: {err}");
                    return Ok(None);
                }
                Err(err) => return Err(err),
            },
        },
    };
    let token = mint_token(app_dir, label)?;
    Ok(Some((url, token)))
}

fn running_url(app_dir: &Path) -> Result<Option<String>> {
    match read_status(app_dir)? {
        Some(record) if record_is_live(&record) => Ok(Some(record.guest_url())),
        _ => Ok(None),
    }
}

/// Start `cang registry serve` in its own session and wait for it to answer.
fn start_detached(settings: &RegistrySettings, app_dir: &Path) -> Result<String> {
    let exe = std::env::current_exe().context("cannot resolve cang's own executable")?;
    let mut command = std::process::Command::new(exe);
    command
        .arg("registry")
        .arg("serve")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if settings.register_secret().is_some() {
        // Nothing to pass: the daemon reads `[registry]` itself.
    }
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            // A new session, so the daemon outlives the launching terminal (and
            // its Ctrl-C) rather than dying with it.
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
        .spawn()
        .context("failed to start 'cang registry serve'")?;

    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(50));
        if let Some(record) = read_status(app_dir)?
            && record_is_live(&record)
            && answers(&record)
        {
            return Ok(record.guest_url());
        }
    }
    bail!(
        "started 'cang registry serve' but it did not answer within 2s; check its output with 'cang registry status'"
    )
}

/// Print what a guest would see, and whether the daemon is alive.
pub(crate) fn status(app_dir: &Path) -> Result<()> {
    match read_status(app_dir)? {
        Some(record) if record_is_live(&record) => {
            println!(
                "registry: running\n  pid: {}\n  bind: {}:{}\n  guests use: {}\n  auth: {}\n  started: {}",
                record.pid,
                record.bind,
                record.port,
                record.guest_url(),
                record.auth,
                record.started_at_unix_secs
            );
            Ok(())
        }
        Some(record) => {
            println!(
                "registry: not running (stale status file for pid {})",
                record.pid
            );
            Ok(())
        }
        None => {
            println!("registry: not running");
            Ok(())
        }
    }
}

/// Stop the daemon if one is running. Unconditional, and it logs what it was
/// serving as it goes (ticket 04 Q7).
pub(crate) fn stop(app_dir: &Path) -> Result<()> {
    let Some(record) = read_status(app_dir)? else {
        println!("registry: not running");
        return Ok(());
    };
    if !record_is_live(&record) {
        println!("registry: not running (reclaiming a stale status file)");
        remove_status(app_dir)?;
        return Ok(());
    }

    let pid = record.pid as libc::pid_t;
    let sent = unsafe { libc::kill(pid, libc::SIGTERM) };
    if sent != 0 {
        let err = std::io::Error::last_os_error();
        bail!("failed to stop registry pid {pid}: {err}");
    }
    for _ in 0..50 {
        if !record_is_live(&record) {
            remove_status(app_dir)?;
            println!("registry: stopped (pid {pid})");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("registry pid {pid} did not exit after SIGTERM")
}

/// Whether the daemon answers, used by `--registry on` before the guest boots.
pub(crate) fn answers(record: &StatusRecord) -> bool {
    let bind = record
        .bind
        .parse::<IpAddr>()
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let address = SocketAddr::new(bind, record.port);
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    if stream
        .write_all(b"GET /v1/health HTTP/1.1\r\nHost: cang\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut response = Vec::new();
    let _ = stream.take(64).read_to_end(&mut response);
    String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_record_round_trips_through_json() {
        let record = StatusRecord {
            version: STATUS_VERSION,
            pid: 42,
            proc_start_time_ticks: 7,
            boot_id: "boot".to_owned(),
            bind: "127.0.0.1".to_owned(),
            port: 47311,
            dial_addr: "10.0.0.1".to_owned(),
            auth: "token".to_owned(),
            started_at_unix_secs: 1_000,
        };
        let text = serde_json::to_string(&record).expect("serialize");
        assert_eq!(
            serde_json::from_str::<StatusRecord>(&text).expect("parse"),
            record
        );
        assert_eq!(record.guest_url(), "http://10.0.0.1:47311");
    }

    #[test]
    fn a_record_for_a_gone_process_is_not_live() {
        let mut record = StatusRecord {
            version: STATUS_VERSION,
            pid: std::process::id(),
            proc_start_time_ticks: 0,
            boot_id: boot_id().unwrap_or_default(),
            bind: "127.0.0.1".to_owned(),
            port: 1,
            dial_addr: "127.0.0.1".to_owned(),
            auth: "token".to_owned(),
            started_at_unix_secs: 0,
        };
        assert!(
            !record_is_live(&record),
            "a wrong start time must not be adopted"
        );
        record.proc_start_time_ticks = process_start_time_ticks(std::process::id()).unwrap_or(1);
        assert!(record_is_live(&record), "this process is live");
        record.pid = u32::MAX;
        assert!(!record_is_live(&record), "a dead pid is not live");
    }

    #[test]
    fn the_route_parser_reads_the_default_gateway() {
        // The real table on this host, parsed the way the daemon parses it.
        if let Some(gateway) = default_gateway_ipv4() {
            assert!(
                !gateway.is_loopback(),
                "a guest cannot dial the host's loopback as its gateway"
            );
        }
    }

    #[test]
    fn a_loopback_bind_dials_the_gateway_and_a_wildcard_bind_dials_the_constant() {
        let loopback = dial_addr_string(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let wildcard = dial_addr_string(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(wildcard, GUEST_CONSTANT_ADDR);
        match default_gateway_ipv4() {
            Some(gateway) => assert_eq!(loopback, gateway.to_string()),
            None => assert_eq!(loopback, GUEST_CONSTANT_ADDR),
        }
    }

    /// The process that *creates* the secret and every process that later
    /// *reads* it must end up with the same key. They did not: the creator kept
    /// the raw bytes while the file held their hex, so the daemon verified with
    /// one value and every launch minted with the other, and every token was 401
    /// until a restart. `tools/registry-cang-smoke` caught it live; this is the
    /// unit-level guard against re-introducing it.
    #[test]
    fn the_creating_process_and_a_later_reader_share_one_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_dir = dir.path().join("app");
        let created = load_or_create_secret(&app_dir).expect("create");
        let read_back = load_or_create_secret(&app_dir).expect("read back");
        assert_eq!(
            created, read_back,
            "a daemon that created the secret and a launch that read it must agree"
        );
        assert_eq!(
            crate::runtime::registry::auth::mint(&created, "cang-ws"),
            crate::runtime::registry::auth::mint(&read_back, "cang-ws"),
            "the same key must mint the same token"
        );
    }

    #[test]
    fn a_non_loopback_bind_without_a_register_secret_is_refused() {
        let error = RegistrySettings::new(
            Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
            None,
            None,
            None,
            None,
        )
        .expect_err("a LAN-reachable registry needs its register secret");
        assert!(error.to_string().contains("[registry].secret"));
        assert!(
            RegistrySettings::new(
                Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
                None,
                None,
                None,
                Some("letmein".to_owned())
            )
            .is_ok()
        );
    }

    #[test]
    fn settings_default_to_loopback_and_the_settled_port() {
        let settings = RegistrySettings::default();
        assert_eq!(settings.bind, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(settings.port, 47311);
        assert_eq!(settings.ttl_secs, 30);
        assert_eq!(settings.auth, AuthMode::Token);
    }

    #[test]
    fn the_status_paths_are_keyed_per_state_root_and_live_under_tmp() {
        let one = status_file(Path::new("/home/dev/.local/state/cang"));
        let two = status_file(Path::new("/home/other/.local/state/cang"));
        assert_ne!(one, two);
        assert!(one.starts_with(status_dir()));
        assert_eq!(
            status_dir(),
            std::env::temp_dir()
                .join(format!("cang-{}", unsafe { libc::getuid() }))
                .join("registry")
        );
    }
}
