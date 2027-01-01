use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A string wrapper for sensitive values (e.g. Telegram bot tokens) that
/// never exposes its contents via `Debug` or `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    ReadFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse JSON config: {0}")]
    ParseJson(#[from] serde_json::Error),
    #[error("missing Telegram bot token: set TELEGRAM_BOT_TOKEN env var or telegram.bot_token_file")]
    MissingToken,
    #[error("failed to read bot_token_file {path}: {source}")]
    ReadTokenFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid Telegram bot token format")]
    InvalidTokenFormat,
    #[error("telegram.allowed_chat_ids must not be empty")]
    EmptyAllowedChats,
    #[error("failed to read {path}: {source}")]
    ReadSecretFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid {field}: {reason}")]
    Validation { field: &'static str, reason: String },
    #[error("failed to parse TELEGRAM_ALLOWED_CHAT_IDS: {0}")]
    InvalidEnvChatIds(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawConfig {
    pub telegram: RawTelegramConfig,
    #[serde(default)]
    pub monitor: MonitorConfig,
    #[serde(default)]
    pub alerts: AlertsConfig,
    /// Mode multi-server; bila tidak diisi, server berdiri sendiri.
    #[serde(default)]
    pub cluster: Option<RawClusterConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
pub enum RawClusterConfig {
    /// Satu-satunya server yang membaca command dari Telegram.
    Hub {
        listen: SocketAddr,
        /// JSON berisi `{"nama_server": "token_agent"}`.
        agents_file: PathBuf,
        /// Password panel web; panel mati bila tidak diisi.
        #[serde(default)]
        web_password_file: Option<PathBuf>,
    },
    /// Menerima command dari hub.
    Agent { hub_url: String, token_file: PathBuf },
}

#[derive(Debug, Clone)]
pub enum ClusterMode {
    Standalone,
    Hub {
        listen: SocketAddr,
        agents: BTreeMap<String, SecretString>,
        agents_file: PathBuf,
        web_password: Option<SecretString>,
    },
    Agent {
        hub_url: String,
        token: SecretString,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawTelegramConfig {
    /// Path to a file containing the Telegram bot token (recommended over inline config).
    #[serde(default)]
    pub bot_token_file: Option<PathBuf>,
    /// Allowlisted Telegram chat IDs permitted to receive alerts and send commands.
    #[serde(default)]
    pub allowed_chat_ids: Vec<i64>,
    /// Optional allowlisted Telegram user IDs (useful inside group chats).
    /// When empty, any user inside an allowed chat may run commands.
    #[serde(default)]
    pub allowed_user_ids: Vec<i64>,
    /// Long-polling timeout in seconds for `getUpdates`.
    #[serde(default = "default_poll_timeout_secs")]
    pub poll_timeout_secs: u64,
    /// HTTP request timeout in seconds (must exceed `poll_timeout_secs` for long polling).
    #[serde(default = "default_http_timeout_secs")]
    pub http_timeout_secs: u64,
    /// Skip old queued commands when the service starts.
    #[serde(default = "default_true")]
    pub skip_pending_on_start: bool,
    /// Send a startup message to allowed chats.
    #[serde(default = "default_true")]
    pub notify_on_startup: bool,
    /// Send a shutdown message to allowed chats on SIGINT/SIGTERM.
    #[serde(default = "default_true")]
    pub notify_on_shutdown: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorConfig {
    /// Optional custom server label; defaults to system hostname.
    #[serde(default)]
    pub server_name: Option<String>,
    /// Interval in seconds between metric checks for alerting.
    #[serde(default = "default_check_interval_secs")]
    pub check_interval_secs: u64,
    /// Optional periodic summary report interval in seconds (0 = disabled).
    #[serde(default)]
    pub report_interval_secs: u64,
    /// Absolute mount points to monitor for disk usage.
    #[serde(default = "default_mounts")]
    pub disk_mounts: Vec<String>,
    /// Number of top processes to show in `/top`.
    #[serde(default = "default_top_limit")]
    pub top_limit: usize,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            server_name: None,
            check_interval_secs: default_check_interval_secs(),
            report_interval_secs: 0,
            disk_mounts: default_mounts(),
            top_limit: default_top_limit(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertsConfig {
    /// CPU usage percentage threshold (0..=100).
    #[serde(default = "default_cpu_threshold")]
    pub cpu_threshold_percent: f64,
    /// Memory usage percentage threshold (0..=100).
    #[serde(default = "default_memory_threshold")]
    pub memory_threshold_percent: f64,
    /// Disk usage percentage threshold (0..=100).
    #[serde(default = "default_disk_threshold")]
    pub disk_threshold_percent: f64,
    /// Hysteresis percentage before sending a recovery notification.
    #[serde(default = "default_hysteresis")]
    pub recovery_hysteresis_percent: f64,
    /// Minimum seconds between repeated alerts for the same metric.
    #[serde(default = "default_cooldown_secs")]
    pub cooldown_secs: u64,
    /// Consecutive breaches required before firing an alert (reduces false positives).
    #[serde(default = "default_consecutive_breaches")]
    pub consecutive_breaches: u32,
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self {
            cpu_threshold_percent: default_cpu_threshold(),
            memory_threshold_percent: default_memory_threshold(),
            disk_threshold_percent: default_disk_threshold(),
            recovery_hysteresis_percent: default_hysteresis(),
            cooldown_secs: default_cooldown_secs(),
            consecutive_breaches: default_consecutive_breaches(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub telegram: TelegramConfig,
    pub monitor: MonitorConfig,
    pub alerts: AlertsConfig,
    pub cluster: ClusterMode,
}

#[derive(Debug, Clone)]
pub struct TelegramConfig {
    pub bot_token: SecretString,
    pub allowed_chat_ids: HashSet<i64>,
    pub allowed_user_ids: HashSet<i64>,
    pub poll_timeout_secs: u64,
    pub http_timeout_secs: u64,
    pub skip_pending_on_start: bool,
    pub notify_on_startup: bool,
    pub notify_on_shutdown: bool,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let content = fs::read_to_string(path).map_err(|source| ConfigError::ReadFile {
            path: path.to_path_buf(),
            source,
        })?;
        let raw: RawConfig = serde_json::from_str(&content)?;
        Self::from_raw(raw, true)
    }

    pub fn from_raw(raw: RawConfig, read_env: bool) -> Result<Self, ConfigError> {
        let env_token = if read_env {
            std::env::var("TELEGRAM_BOT_TOKEN").ok()
        } else {
            None
        };

        let token_str = if let Some(tok) = env_token.filter(|s| !s.trim().is_empty()) {
            tok.trim().to_string()
        } else if let Some(ref token_path) = raw.telegram.bot_token_file {
            warn_if_insecure_permissions(token_path);
            let content =
                fs::read_to_string(token_path).map_err(|source| ConfigError::ReadTokenFile {
                    path: token_path.clone(),
                    source,
                })?;
            content.trim().to_string()
        } else {
            return Err(ConfigError::MissingToken);
        };

        validate_bot_token(&token_str)?;

        let mut allowed_chat_ids: HashSet<i64> =
            raw.telegram.allowed_chat_ids.into_iter().collect();
        if read_env
            && let Ok(env_chats) = std::env::var("TELEGRAM_ALLOWED_CHAT_IDS")
            && !env_chats.trim().is_empty()
        {
            allowed_chat_ids = parse_i64_list(&env_chats)?;
        }

        if allowed_chat_ids.is_empty() {
            return Err(ConfigError::EmptyAllowedChats);
        }

        let allowed_user_ids: HashSet<i64> = raw.telegram.allowed_user_ids.into_iter().collect();

        if raw.telegram.poll_timeout_secs == 0 || raw.telegram.poll_timeout_secs > 60 {
            return Err(ConfigError::Validation {
                field: "telegram.poll_timeout_secs",
                reason: "must be between 1 and 60".to_string(),
            });
        }

        if raw.telegram.http_timeout_secs <= raw.telegram.poll_timeout_secs {
            return Err(ConfigError::Validation {
                field: "telegram.http_timeout_secs",
                reason: "must be greater than poll_timeout_secs".to_string(),
            });
        }

        if raw.monitor.check_interval_secs < 5 {
            return Err(ConfigError::Validation {
                field: "monitor.check_interval_secs",
                reason: "must be at least 5 seconds".to_string(),
            });
        }

        if raw.monitor.disk_mounts.is_empty() {
            return Err(ConfigError::Validation {
                field: "monitor.disk_mounts",
                reason: "must contain at least one mount path".to_string(),
            });
        }

        for mount in &raw.monitor.disk_mounts {
            if !mount.starts_with('/') || mount.contains('\0') {
                return Err(ConfigError::Validation {
                    field: "monitor.disk_mounts",
                    reason: format!("invalid absolute mount path: {mount:?}"),
                });
            }
        }

        if raw.monitor.top_limit == 0 || raw.monitor.top_limit > 25 {
            return Err(ConfigError::Validation {
                field: "monitor.top_limit",
                reason: "must be between 1 and 25".to_string(),
            });
        }

        validate_percent("alerts.cpu_threshold_percent", raw.alerts.cpu_threshold_percent)?;
        validate_percent(
            "alerts.memory_threshold_percent",
            raw.alerts.memory_threshold_percent,
        )?;
        validate_percent(
            "alerts.disk_threshold_percent",
            raw.alerts.disk_threshold_percent,
        )?;
        validate_percent(
            "alerts.recovery_hysteresis_percent",
            raw.alerts.recovery_hysteresis_percent,
        )?;

        if raw.alerts.consecutive_breaches == 0 {
            return Err(ConfigError::Validation {
                field: "alerts.consecutive_breaches",
                reason: "must be at least 1".to_string(),
            });
        }

        Ok(Self {
            telegram: TelegramConfig {
                bot_token: SecretString::new(token_str),
                allowed_chat_ids,
                allowed_user_ids,
                poll_timeout_secs: raw.telegram.poll_timeout_secs,
                http_timeout_secs: raw.telegram.http_timeout_secs,
                skip_pending_on_start: raw.telegram.skip_pending_on_start,
                notify_on_startup: raw.telegram.notify_on_startup,
                notify_on_shutdown: raw.telegram.notify_on_shutdown,
            },
            monitor: raw.monitor,
            alerts: raw.alerts,
            cluster: raw
                .cluster
                .map_or(Ok(ClusterMode::Standalone), load_cluster)?,
        })
    }

    pub fn is_authorized(&self, chat_id: i64, user_id: Option<i64>) -> bool {
        if !self.telegram.allowed_chat_ids.contains(&chat_id) {
            return false;
        }
        if self.telegram.allowed_user_ids.is_empty() {
            return true;
        }
        match user_id {
            Some(uid) => self.telegram.allowed_user_ids.contains(&uid),
            None => false,
        }
    }
}

fn load_cluster(raw: RawClusterConfig) -> Result<ClusterMode, ConfigError> {
    match raw {
        RawClusterConfig::Hub {
            listen,
            agents_file,
            web_password_file,
        } => {
            if listen.ip().is_unspecified() {
                tracing::warn!(
                    %listen,
                    "hub listens on all interfaces without TLS; restrict the port with a firewall"
                );
            } else if !is_private_ip(listen.ip()) {
                return Err(ConfigError::Validation {
                    field: "cluster.listen",
                    reason: "must not be a public IP; use a VPN/private IP, or 127.0.0.1 behind an HTTPS reverse proxy".to_string(),
                });
            }
            let web_password = match web_password_file {
                Some(path) => {
                    let password = read_secret_file(&path)?.trim().to_string();
                    if password.len() < 16 {
                        return Err(ConfigError::Validation {
                            field: "cluster.web_password_file",
                            reason: "password must be at least 16 characters (try: openssl rand -hex 16)".to_string(),
                        });
                    }
                    Some(SecretString::new(password))
                }
                None => None,
            };
            // Dengan panel web, berkas ini dibuat saat agent pertama ditambahkan.
            let agents: BTreeMap<String, String> =
                if web_password.is_some() && !agents_file.exists() {
                    BTreeMap::new()
                } else {
                    serde_json::from_str(&read_secret_file(&agents_file)?)?
                };
            Ok(ClusterMode::Hub {
                listen,
                agents: validate_agents(agents)?,
                agents_file,
                web_password,
            })
        }
        RawClusterConfig::Agent {
            hub_url,
            token_file,
        } => {
            let hub_url = validate_hub_url(&hub_url)?;
            let token = read_secret_file(&token_file)?.trim().to_string();
            validate_agent_token("cluster.token_file", &token)?;
            Ok(ClusterMode::Agent {
                hub_url,
                token: SecretString::new(token),
            })
        }
    }
}

fn read_secret_file(path: &Path) -> Result<String, ConfigError> {
    warn_if_insecure_permissions(path);
    fs::read_to_string(path).map_err(|source| ConfigError::ReadSecretFile {
        path: path.to_path_buf(),
        source,
    })
}

fn validate_agents(
    agents: BTreeMap<String, String>,
) -> Result<BTreeMap<String, SecretString>, ConfigError> {
    let mut names = HashSet::new();
    let mut tokens = HashSet::new();
    for (name, token) in &agents {
        validate_server_name("cluster.agents_file", name)?;
        validate_agent_token("cluster.agents_file", token)?;
        if !names.insert(name.to_ascii_lowercase()) || !tokens.insert(token.as_str()) {
            return Err(ConfigError::Validation {
                field: "cluster.agents_file",
                reason: format!("agent {name:?} reuses another agent's name or token"),
            });
        }
    }
    Ok(agents
        .into_iter()
        .map(|(name, token)| (name, SecretString::new(token)))
        .collect())
}

/// Nama server dipakai sebagai argumen command, jadi tidak boleh mengandung spasi.
pub fn validate_server_name(field: &'static str, name: &str) -> Result<(), ConfigError> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && !name.eq_ignore_ascii_case("all")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if valid {
        return Ok(());
    }
    Err(ConfigError::Validation {
        field,
        reason: format!(
            "server name {name:?} must be 1-64 characters of A-Z a-z 0-9 . _ - and not \"all\""
        ),
    })
}

fn validate_agent_token(field: &'static str, token: &str) -> Result<(), ConfigError> {
    if (32..=256).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Ok(());
    }
    Err(ConfigError::Validation {
        field,
        reason: "agent token must be 32-256 characters of A-Z a-z 0-9 _ - (try: openssl rand -hex 32)"
            .to_string(),
    })
}

/// HTTPS boleh ke mana saja; HTTP polos hanya ke IP privat/VPN karena command
/// `/stop` dan token agent melewatinya.
pub fn validate_hub_url(url: &str) -> Result<String, ConfigError> {
    let invalid = |reason: &str| ConfigError::Validation {
        field: "cluster.hub_url",
        reason: reason.to_string(),
    };
    let url = url.trim().trim_end_matches('/');
    if !url
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._~:/[]%".contains(&b))
    {
        return Err(invalid("contains unsupported characters"));
    }
    if let Some(rest) = url.strip_prefix("https://") {
        if rest.is_empty() || rest.starts_with(['/', ':']) {
            return Err(invalid("missing host"));
        }
        return Ok(url.to_string());
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return Err(invalid("must start with https:// or http://"));
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let ip = authority
        .parse::<SocketAddr>()
        .map(|a| a.ip())
        .or_else(|_| authority.trim_matches(['[', ']']).parse::<IpAddr>());
    match ip {
        Ok(ip) if is_private_ip(ip) => Ok(url.to_string()),
        _ => Err(invalid(
            "plain http:// is only allowed to a private/VPN IP address; use https://",
        )),
    }
}

/// Loopback, LAN, dan CGNAT 100.64.0.0/10 (dipakai Tailscale).
fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback() || v4.is_private() || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local(),
    }
}

fn validate_bot_token(token: &str) -> Result<(), ConfigError> {
    if token.is_empty() || token.len() > 256 {
        return Err(ConfigError::InvalidTokenFormat);
    }
    let Some((bot_id, secret)) = token.split_once(':') else {
        return Err(ConfigError::InvalidTokenFormat);
    };
    if bot_id.is_empty() || !bot_id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ConfigError::InvalidTokenFormat);
    }
    if secret.len() < 20
        || !secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ConfigError::InvalidTokenFormat);
    }
    Ok(())
}

fn validate_percent(field: &'static str, value: f64) -> Result<(), ConfigError> {
    if !value.is_finite() || !(0.0..=100.0).contains(&value) {
        return Err(ConfigError::Validation {
            field,
            reason: "must be a finite number between 0 and 100".to_string(),
        });
    }
    Ok(())
}

fn parse_i64_list(raw: &str) -> Result<HashSet<i64>, ConfigError> {
    let mut set = HashSet::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let id = trimmed
            .parse::<i64>()
            .map_err(|_| ConfigError::InvalidEnvChatIds(trimmed.to_string()))?;
        set.insert(id);
    }
    Ok(set)
}

fn warn_if_insecure_permissions(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let mode = meta.permissions().mode();
        if mode & 0o037 != 0 {
            tracing::warn!(
                path = %path.display(),
                mode = format!("{:o}", mode & 0o777),
                "secret file is too permissive; recommend chmod 640 or 600"
            );
        }
    }
}

fn default_poll_timeout_secs() -> u64 {
    25
}
fn default_http_timeout_secs() -> u64 {
    35
}
fn default_true() -> bool {
    true
}
fn default_check_interval_secs() -> u64 {
    30
}
fn default_mounts() -> Vec<String> {
    vec!["/".to_string()]
}
fn default_top_limit() -> usize {
    5
}
fn default_cpu_threshold() -> f64 {
    85.0
}
fn default_memory_threshold() -> f64 {
    85.0
}
fn default_disk_threshold() -> f64 {
    85.0
}
fn default_hysteresis() -> f64 {
    5.0
}
fn default_cooldown_secs() -> u64 {
    300
}
fn default_consecutive_breaches() -> u32 {
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_is_redacted() {
        let secret = SecretString::new("123456:ABCDEF_secret_token_value_12345".to_string());
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert_eq!(
            secret.expose_secret(),
            "123456:ABCDEF_secret_token_value_12345"
        );
    }

    #[test]
    fn token_validation_accepts_valid_and_rejects_bad() {
        assert!(validate_bot_token("123456789:AAH_abcdefghijklmnopqrstuvwxyz12345").is_ok());
        assert!(validate_bot_token("badtoken").is_err());
        assert!(validate_bot_token("abc:AAH_abcdefghijklmnopqrstuvwxyz12345").is_err());
        assert!(validate_bot_token("123:short").is_err());
        assert!(validate_bot_token("123:AAH_abc\ndefghijklmnopqrstuvwxyz12345").is_err());
    }

    #[test]
    fn hub_url_requires_https_outside_private_network() {
        for ok in [
            "https://hub.example.com/",
            "https://hub.example.com/monitor",
            "http://10.8.0.1:8787",
            "http://100.100.1.2:8787",
            "http://[fd00::1]:8787",
        ] {
            assert!(validate_hub_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://8.8.8.8:8787",
            "http://hub.example.com",
            "http://10.0.0.1@evil.com",
            "ftp://10.0.0.1",
            "https://",
            "https://a b",
        ] {
            assert!(validate_hub_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn agents_must_have_unique_valid_names_and_tokens() {
        let (a, b) = ("a".repeat(32), "b".repeat(32));
        let check = |list: &[(&str, &str)]| {
            validate_agents(
                list.iter()
                    .map(|(n, t)| (n.to_string(), t.to_string()))
                    .collect(),
            )
            .is_ok()
        };
        assert!(check(&[("web1", &a), ("db1", &b)]));
        assert!(!check(&[("web1", &a), ("db1", &a)]));
        assert!(!check(&[("web1", &a), ("WEB1", &b)]));
        assert!(!check(&[("web 1", &a)]));
        assert!(!check(&[("all", &a)]));
        assert!(!check(&[("web1", "pendek")]));
    }

    #[test]
    fn parses_cluster_section() {
        let parse = |s: &str| serde_json::from_str::<RawClusterConfig>(s);
        assert!(
            parse(r#"{"mode":"hub","listen":"10.8.0.1:8787","agents_file":"/a.json"}"#).is_ok()
        );
        assert!(
            parse(r#"{"mode":"agent","hub_url":"https://h","token_file":"/a.token"}"#).is_ok()
        );
        assert!(parse(r#"{"mode":"agent","hub_url":"https://h"}"#).is_err());
        assert!(
            parse(r#"{"mode":"agent","hub_url":"https://h","token_file":"/a","typo":1}"#).is_err()
        );
    }

    #[test]
    fn authorization_checks_chat_and_optional_user() {
        let mut allowed_chat_ids = HashSet::new();
        allowed_chat_ids.insert(-100123);
        let mut allowed_user_ids = HashSet::new();
        allowed_user_ids.insert(42);

        let cfg = Config {
            telegram: TelegramConfig {
                bot_token: SecretString::new("123:AAH_abcdefghijklmnopqrstuvwxyz12345".into()),
                allowed_chat_ids,
                allowed_user_ids,
                poll_timeout_secs: 25,
                http_timeout_secs: 35,
                skip_pending_on_start: true,
                notify_on_startup: true,
                notify_on_shutdown: true,
            },
            monitor: MonitorConfig::default(),
            alerts: AlertsConfig::default(),
            cluster: ClusterMode::Standalone,
        };

        assert!(cfg.is_authorized(-100123, Some(42)));
        assert!(!cfg.is_authorized(-100123, Some(99)));
        assert!(!cfg.is_authorized(-100123, None));
        assert!(!cfg.is_authorized(999, Some(42)));
    }
}
