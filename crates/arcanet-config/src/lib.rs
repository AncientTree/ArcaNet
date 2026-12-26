//! Shared configuration for the ArcaNet CLI, node daemon and (future) WebUI.
//!
//! CLI flags override only the current invocation; WebUI settings and CLI
//! `config set` read/write the same `config.toml` file through this crate.

use std::{
    fmt, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    str::FromStr,
};

use serde::{Deserialize, Serialize};

pub const CONFIG_VERSION: u32 = 1;
pub const DEFAULT_QUOTA_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// Minimum allowed storage quota (relay nodes store no book data; disk cap
/// may be as small as 1 GiB on small VPS instances).
pub const MIN_QUOTA_BYTES: u64 = 1024 * 1024 * 1024;
pub const DEFAULT_PORT: u16 = 61216;
pub const DEFAULT_DATA_DIR: &str = "./arcanet-data";
pub const DEFAULT_MANIFEST_DIR: &str = "manifests";
pub const DEFAULT_API_BIND: &str = "127.0.0.1:17420";
pub const DEFAULT_UI_LANGUAGE: &str = "zh-CN";
pub const DEFAULT_UI_THEME: &str = "light";
pub const DEFAULT_LOG_LEVEL: &str = "info";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml parse error: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("toml serialize error: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("invalid config: {0}")]
    Invalid(String),
    #[error("unknown config key: {0}")]
    UnknownKey(String),
    #[error("invalid value for {key}: {reason}")]
    InvalidValue { key: String, reason: String },
}

pub type Result<T> = std::result::Result<T, ConfigError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NodeMode {
    #[default]
    Peer,
    Relay,
}

impl fmt::Display for NodeMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeMode::Peer => write!(f, "peer"),
            NodeMode::Relay => write!(f, "relay"),
        }
    }
}

impl FromStr for NodeMode {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "peer" => Ok(NodeMode::Peer),
            "relay" => Ok(NodeMode::Relay),
            other => Err(format!("expected 'peer' or 'relay', got '{other}'")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub identity: IdentityConfig,
    pub network: NetworkConfig,
    pub tasks: TasksConfig,
    pub api: ApiConfig,
    pub ui: UiConfig,
    pub log: LogConfig,
    pub volunteer: VolunteerConfig,
    pub system: SystemConfig,
    pub ledger: LedgerConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            identity: IdentityConfig::default(),
            network: NetworkConfig::default(),
            tasks: TasksConfig::default(),
            api: ApiConfig::default(),
            ui: UiConfig::default(),
            log: LogConfig::default(),
            volunteer: VolunteerConfig::default(),
            system: SystemConfig::default(),
            ledger: LedgerConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IdentityConfig {
    pub data_dir: PathBuf,
}

impl Default for IdentityConfig {
    fn default() -> Self {
        Self {
            data_dir: default_data_dir(),
        }
    }
}

/// Default data directory.
///
/// macOS uses an absolute path under `~/Library/Application Support/ArcaNet/`
/// because a GUI launched from Finder does not have a stable working directory.
/// Windows and Linux keep the historical relative `./arcanet-data`.
pub fn default_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("ArcaNet")
                    .join("arcanet-data");
            }
        }
    }
    PathBuf::from(DEFAULT_DATA_DIR)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    pub mode: NodeMode,
    pub port: u16,
    pub quota_bytes: u64,
    /// relay mode: public IPv4/IPv6 or domain name; empty means unset.
    pub public_ip: String,
    /// peer mode: bootstrap/relay multiaddrs (IP or /dns4/...).
    pub bootstraps: Vec<String>,
    /// peer mode: optional target PeerId to dial through the first relay.
    pub dial_peer: String,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            mode: NodeMode::Peer,
            port: DEFAULT_PORT,
            quota_bytes: DEFAULT_QUOTA_BYTES,
            public_ip: String::new(),
            bootstraps: Vec::new(),
            dial_peer: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TasksConfig {
    /// Default storage-node targets for `upload`.
    pub upload_targets: Vec<String>,
    /// Directory (relative to data_dir unless absolute) for canonical manifests.
    pub manifest_dir: PathBuf,
    /// GUI/desktop per-file size limit in MiB. `0` means unlimited.
    pub max_file_size_mb: u64,
}

impl Default for TasksConfig {
    fn default() -> Self {
        Self {
            upload_targets: Vec::new(),
            manifest_dir: PathBuf::from(DEFAULT_MANIFEST_DIR),
            max_file_size_mb: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApiConfig {
    pub bind: String,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            bind: DEFAULT_API_BIND.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub language: String,
    pub theme: String,
    /// Hiding the main window to the tray when the close button is clicked.
    pub close_to_tray: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            language: DEFAULT_UI_LANGUAGE.to_string(),
            theme: DEFAULT_UI_THEME.to_string(),
            close_to_tray: true,
        }
    }
}

/// Desktop system-integration settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SystemConfig {
    /// Start the desktop app minimized to the system tray on login.
    pub auto_start: bool,
}

/// Arca Credit (ARC) testnet ledger settings. Disabled by default so existing
/// free-mode nodes remain unchanged until explicitly enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LedgerConfig {
    pub enabled: bool,
    pub network_id: String,
    pub allow_single_relay: bool,
    /// Relative to data_dir unless absolute. One MD5 per line or JSON array.
    pub catalog_path: String,
    /// Relative to data_dir unless absolute. JSON map manifest_id -> manifest.
    pub manifests_path: String,
    pub storage_challenge_interval_hours: u64,
    pub download_timeout_secs: u64,
    /// Online lottery interval range in seconds. Default 29..31 minutes.
    pub online_interval_min_secs: u64,
    pub online_interval_max_secs: u64,
    pub online_daily_expected_units: u64,
    pub online_daily_cap_units: u64,
    pub storage_daily_expected_per_1000mb_units: u64,
    pub storage_daily_cap_units: u64,
    pub faucet_amount_units: u64,
    /// Local UI hint: whether this machine has already claimed the testnet
    /// faucet. The relay ledger still enforces one claim per account.
    pub faucet_claimed: bool,
    pub transfer_tax_percent: u64,
    pub transfer_min_interval_slots: u64,
    pub transfer_daily_limit_units: u64,
    pub transfer_min_account_age_slots: u64,
    /// Optional primary ledger relay PeerId. Empty (default) runs in standalone/primary
    /// mode on a relay or auto-selects connected relays on a peer. Setting this to a
    /// different relay PeerId turns a relay into a read-only snapshot mirror and pins
    /// peers to that primary relay for mutations.
    pub primary_relay: String,
    /// Optional multiaddrs for a mirror relay to dial its primary ledger relay.
    pub primary_relay_addrs: Vec<String>,
}

impl Default for LedgerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            network_id: "arcanet-testnet-1".into(),
            allow_single_relay: true,
            catalog_path: String::new(),
            manifests_path: String::new(),
            storage_challenge_interval_hours: 4,
            download_timeout_secs: 600,
            online_interval_min_secs: 29 * 60,
            online_interval_max_secs: 31 * 60,
            online_daily_expected_units: 30_000_000,
            online_daily_cap_units: 5_000_000_000,
            storage_daily_expected_per_1000mb_units: 30_000_000,
            storage_daily_cap_units: 10_000_000_000,
            faucet_amount_units: 100_000_000,
            faucet_claimed: false,
            transfer_tax_percent: 10,
            transfer_min_interval_slots: 1,
            transfer_daily_limit_units: 1_000_000_000,
            transfer_min_account_age_slots: 0,
            primary_relay: String::new(),
            primary_relay_addrs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogConfig {
    pub level: String,
    /// Rotate `node.log` once it reaches this size in MiB (`0` disables size rotation).
    pub max_file_size_mb: u64,
    /// Maximum number of rotated log backups to retain (`0` keeps all backups).
    pub max_backups: usize,
    /// Compress rotated log backups with zstd (`.zst`).
    pub compress: bool,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: DEFAULT_LOG_LEVEL.to_string(),
            max_file_size_mb: 300,
            max_backups: 10,
            compress: true,
        }
    }
}

/// Volunteer tester attribution settings (display name + consent).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VolunteerConfig {
    /// Display name used for attribution in the test history (may be a pseudonym).
    pub display_name: String,
    /// Consent to publish display_name + public PeerId in test history.
    pub consent_attribution: bool,
}

impl Default for VolunteerConfig {
    fn default() -> Self {
        Self {
            display_name: String::new(),
            consent_attribution: true,
        }
    }
}

/// Default config file path:
/// - Windows: `%APPDATA%\ArcaNet\config.toml`
/// - macOS: `~/Library/Application Support/ArcaNet/config.toml`
/// - Linux/other: `$XDG_CONFIG_HOME/arcanet/config.toml` or `~/.config/arcanet/config.toml`
pub fn default_config_path() -> PathBuf {
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("ArcaNet").join("config.toml");
        }
    } else if cfg!(target_os = "macos") {
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("ArcaNet")
                    .join("config.toml");
            }
        }
    } else {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("arcanet").join("config.toml");
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join(".config")
                    .join("arcanet")
                    .join("config.toml");
            }
        }
    }
    PathBuf::from("arcanet-config.toml")
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        if self.version != CONFIG_VERSION {
            return Err(ConfigError::Invalid(format!(
                "unsupported config version {}, expected {CONFIG_VERSION}",
                self.version
            )));
        }
        if self.network.port == 0 {
            return Err(ConfigError::Invalid("network.port must be non-zero".into()));
        }
        if self.network.quota_bytes < MIN_QUOTA_BYTES {
            return Err(ConfigError::Invalid(format!(
                "network.quota_bytes must be at least 1 GiB ({MIN_QUOTA_BYTES} bytes)"
            )));
        }
        if self.api.bind.parse::<SocketAddr>().is_err() {
            return Err(ConfigError::Invalid(format!(
                "network.api.bind '{}' is not a valid socket address",
                self.api.bind
            )));
        }
        if self.identity.data_dir.as_os_str().is_empty() {
            return Err(ConfigError::Invalid(
                "identity.data_dir must not be empty".into(),
            ));
        }
        if self.tasks.manifest_dir.as_os_str().is_empty() {
            return Err(ConfigError::Invalid(
                "tasks.manifest_dir must not be empty".into(),
            ));
        }
        if self.ledger.enabled && !(1..=4).contains(&self.ledger.storage_challenge_interval_hours) {
            return Err(ConfigError::Invalid(
                "ledger.storage_challenge_interval_hours must be 1..=4".into(),
            ));
        }
        if self.ledger.enabled
            && (self.ledger.download_timeout_secs == 0 || self.ledger.faucet_amount_units == 0)
        {
            return Err(ConfigError::Invalid(
                "ledger.download_timeout_secs and ledger.faucet_amount_units must be non-zero"
                    .into(),
            ));
        }
        if self.ledger.enabled
            && (self.ledger.online_interval_min_secs == 0
                || self.ledger.online_interval_max_secs < self.ledger.online_interval_min_secs)
        {
            return Err(ConfigError::Invalid(
                "ledger.online_interval_min_secs must be non-zero and <= max".into(),
            ));
        }
        if self.ledger.enabled && self.ledger.transfer_tax_percent > 100 {
            return Err(ConfigError::Invalid(
                "ledger.transfer_tax_percent must be 0..=100".into(),
            ));
        }
        Ok(())
    }

    /// Loads config from `path` or the default location. Returns defaults when
    /// the file does not exist yet.
    pub fn load(path: Option<&Path>) -> Result<(Self, PathBuf)> {
        let config_path = path
            .map(Path::to_path_buf)
            .unwrap_or_else(default_config_path);
        if !config_path.exists() {
            return Ok((Config::default(), config_path));
        }
        let text = fs::read_to_string(&config_path)?;
        let config: Config = toml::from_str(&text)?;
        config.validate()?;
        Ok((config, config_path))
    }

    /// Atomically writes the config file (create parent dirs, write tmp, rename).
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let text = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, text)?;
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    /// First-launch desktop helper: if the config file has no `[ledger]` table
    /// at all, append one with `enabled = true` while leaving existing content
    /// untouched. An explicit `[ledger] enabled = false` is never overridden.
    /// Creates the config file when it does not exist yet.
    pub fn ensure_ledger_section(&mut self, path: &Path) -> Result<bool> {
        if path.exists() {
            let text = fs::read_to_string(path)?;
            let value: toml::Value = toml::from_str(&text)?;
            if value.get("ledger").is_some() {
                return Ok(false);
            }
            let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
            let mut updated = text;
            if !updated.ends_with('\n') {
                updated.push_str(newline);
            }
            updated.push_str(newline);
            updated.push_str("[ledger]");
            updated.push_str(newline);
            updated.push_str("enabled = true");
            updated.push_str(newline);
            let parsed: Config = toml::from_str(&updated)?;
            parsed.validate()?;
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let tmp = path.with_extension("toml.tmp");
            fs::write(&tmp, updated)?;
            if path.exists() {
                let _ = fs::remove_file(path);
            }
            fs::rename(&tmp, path)?;
            self.ledger = parsed.ledger;
            Ok(true)
        } else {
            let previous = self.ledger.enabled;
            self.ledger.enabled = true;
            if let Err(e) = self.save(path) {
                self.ledger.enabled = previous;
                return Err(e);
            }
            Ok(true)
        }
    }

    /// Resolve the canonical manifest directory relative to `data_dir`.
    pub fn manifest_dir(&self) -> PathBuf {
        if self.tasks.manifest_dir.is_absolute() {
            self.tasks.manifest_dir.clone()
        } else {
            self.identity.data_dir.join(&self.tasks.manifest_dir)
        }
    }

    /// Set a dotted config key from a CLI string value.
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        match key {
            "identity.data_dir" => self.identity.data_dir = PathBuf::from(value),
            "network.mode" => {
                self.network.mode =
                    value
                        .parse::<NodeMode>()
                        .map_err(|reason| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason,
                        })?;
            }
            "network.port" => {
                self.network.port =
                    value
                        .parse::<u16>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "network.quota_bytes" => {
                self.network.quota_bytes =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "network.public_ip" => self.network.public_ip = value.to_string(),
            "network.bootstraps" => self.network.bootstraps = parse_string_list(key, value)?,
            "network.dial_peer" => self.network.dial_peer = value.to_string(),
            "tasks.upload_targets" => self.tasks.upload_targets = parse_string_list(key, value)?,
            "tasks.manifest_dir" => self.tasks.manifest_dir = PathBuf::from(value),
            "tasks.max_file_size_mb" => {
                self.tasks.max_file_size_mb =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "api.bind" => self.api.bind = value.to_string(),
            "ui.language" => self.ui.language = value.to_string(),
            "ui.theme" => self.ui.theme = value.to_string(),
            "ui.close_to_tray" => {
                self.ui.close_to_tray =
                    value
                        .parse::<bool>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "system.auto_start" => {
                self.system.auto_start =
                    value
                        .parse::<bool>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.enabled" => {
                self.ledger.enabled =
                    value
                        .parse::<bool>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.network_id" => self.ledger.network_id = value.to_string(),
            "ledger.allow_single_relay" => {
                self.ledger.allow_single_relay =
                    value
                        .parse::<bool>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.catalog_path" => self.ledger.catalog_path = value.to_string(),
            "ledger.manifests_path" => self.ledger.manifests_path = value.to_string(),
            "ledger.storage_challenge_interval_hours" => {
                self.ledger.storage_challenge_interval_hours =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.download_timeout_secs" => {
                self.ledger.download_timeout_secs =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.online_interval_min_secs" => {
                self.ledger.online_interval_min_secs =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.online_interval_max_secs" => {
                self.ledger.online_interval_max_secs =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.faucet_amount_units" => {
                self.ledger.faucet_amount_units =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.faucet_claimed" => {
                self.ledger.faucet_claimed =
                    value
                        .parse::<bool>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.transfer_tax_percent" => {
                self.ledger.transfer_tax_percent =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.transfer_min_interval_slots" => {
                self.ledger.transfer_min_interval_slots =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.transfer_daily_limit_units" => {
                self.ledger.transfer_daily_limit_units =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.transfer_min_account_age_slots" => {
                self.ledger.transfer_min_account_age_slots =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "ledger.primary_relay" => self.ledger.primary_relay = value.trim().to_string(),
            "ledger.primary_relay_addrs" => {
                self.ledger.primary_relay_addrs = parse_string_list(key, value)?;
            }
            "log.level" => self.log.level = value.to_string(),
            "log.max_file_size_mb" => {
                self.log.max_file_size_mb =
                    value
                        .parse::<u64>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "log.max_backups" => {
                self.log.max_backups =
                    value
                        .parse::<usize>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "log.compress" => {
                self.log.compress =
                    value
                        .parse::<bool>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            "volunteer.display_name" => self.volunteer.display_name = value.to_string(),
            "volunteer.consent_attribution" => {
                self.volunteer.consent_attribution =
                    value
                        .parse::<bool>()
                        .map_err(|e| ConfigError::InvalidValue {
                            key: key.to_string(),
                            reason: e.to_string(),
                        })?;
            }
            other => return Err(ConfigError::UnknownKey(other.to_string())),
        }
        self.validate()
    }

    /// Get a dotted config key as a display string.
    pub fn get(&self, key: &str) -> Result<String> {
        let value = match key {
            "version" => self.version.to_string(),
            "identity.data_dir" => self.identity.data_dir.display().to_string(),
            "network.mode" => self.network.mode.to_string(),
            "network.port" => self.network.port.to_string(),
            "network.quota_bytes" => self.network.quota_bytes.to_string(),
            "network.public_ip" => self.network.public_ip.clone(),
            "network.bootstraps" => format_string_list(&self.network.bootstraps),
            "network.dial_peer" => self.network.dial_peer.clone(),
            "tasks.upload_targets" => format_string_list(&self.tasks.upload_targets),
            "tasks.manifest_dir" => self.tasks.manifest_dir.display().to_string(),
            "tasks.max_file_size_mb" => self.tasks.max_file_size_mb.to_string(),
            "api.bind" => self.api.bind.clone(),
            "ui.language" => self.ui.language.clone(),
            "ui.theme" => self.ui.theme.clone(),
            "ui.close_to_tray" => self.ui.close_to_tray.to_string(),
            "system.auto_start" => self.system.auto_start.to_string(),
            "ledger.enabled" => self.ledger.enabled.to_string(),
            "ledger.network_id" => self.ledger.network_id.clone(),
            "ledger.allow_single_relay" => self.ledger.allow_single_relay.to_string(),
            "ledger.catalog_path" => self.ledger.catalog_path.clone(),
            "ledger.manifests_path" => self.ledger.manifests_path.clone(),
            "ledger.storage_challenge_interval_hours" => {
                self.ledger.storage_challenge_interval_hours.to_string()
            }
            "ledger.download_timeout_secs" => self.ledger.download_timeout_secs.to_string(),
            "ledger.online_interval_min_secs" => self.ledger.online_interval_min_secs.to_string(),
            "ledger.online_interval_max_secs" => self.ledger.online_interval_max_secs.to_string(),
            "ledger.faucet_amount_units" => self.ledger.faucet_amount_units.to_string(),
            "ledger.faucet_claimed" => self.ledger.faucet_claimed.to_string(),
            "ledger.transfer_tax_percent" => self.ledger.transfer_tax_percent.to_string(),
            "ledger.transfer_min_interval_slots" => {
                self.ledger.transfer_min_interval_slots.to_string()
            }
            "ledger.transfer_daily_limit_units" => {
                self.ledger.transfer_daily_limit_units.to_string()
            }
            "ledger.transfer_min_account_age_slots" => {
                self.ledger.transfer_min_account_age_slots.to_string()
            }
            "ledger.primary_relay" => self.ledger.primary_relay.clone(),
            "ledger.primary_relay_addrs" => format_string_list(&self.ledger.primary_relay_addrs),
            "log.level" => self.log.level.clone(),
            "log.max_file_size_mb" => self.log.max_file_size_mb.to_string(),
            "log.max_backups" => self.log.max_backups.to_string(),
            "log.compress" => self.log.compress.to_string(),
            "volunteer.display_name" => self.volunteer.display_name.clone(),
            "volunteer.consent_attribution" => self.volunteer.consent_attribution.to_string(),
            other => return Err(ConfigError::UnknownKey(other.to_string())),
        };
        Ok(value)
    }
}

fn parse_string_list(key: &str, value: &str) -> Result<Vec<String>> {
    // Accept a TOML/JSON array such as ["a", "b"], or a single plain string.
    let trimmed = value.trim();
    if trimmed.starts_with('[') {
        let wrapped = format!("v = {trimmed}\n");
        let parsed: toml::Value =
            toml::from_str(&wrapped).map_err(|e| ConfigError::InvalidValue {
                key: key.to_string(),
                reason: e.to_string(),
            })?;
        let array = parsed.get("v").and_then(|v| v.as_array()).ok_or_else(|| {
            ConfigError::InvalidValue {
                key: key.to_string(),
                reason: "expected an array of strings".into(),
            }
        })?;
        let mut out = Vec::with_capacity(array.len());
        for item in array {
            let s = item.as_str().ok_or_else(|| ConfigError::InvalidValue {
                key: key.to_string(),
                reason: "array elements must be strings".into(),
            })?;
            out.push(s.to_string());
        }
        Ok(out)
    } else if trimmed.is_empty() {
        Ok(Vec::new())
    } else {
        Ok(vec![value.to_string()])
    }
}

fn format_string_list(values: &[String]) -> String {
    let mut out = String::from("[");
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push('"');
        for c in v.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                _ => out.push(c),
            }
        }
        out.push('"');
    }
    out.push(']');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid_and_roundtrips_toml() {
        let config = Config::default();
        config.validate().unwrap();
        let text = toml::to_string_pretty(&config).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed, config);
        assert_eq!(config.network.port, 61216);
        assert_eq!(config.network.quota_bytes, DEFAULT_QUOTA_BYTES);
        assert_eq!(config.api.bind, "127.0.0.1:17420");
    }

    #[test]
    fn set_and_get_dotted_keys() {
        let mut config = Config::default();
        config.set("identity.data_dir", "D:/arcanet-data").unwrap();
        config.set("network.mode", "relay").unwrap();
        config
            .set(
                "network.bootstraps",
                r#"["/ip4/127.0.0.1/udp/61216/quic-v1/p2p/abc"]"#,
            )
            .unwrap();
        config
            .set(
                "tasks.upload_targets",
                r#"["12D3KooWExample1", "12D3KooWExample2"]"#,
            )
            .unwrap();
        assert_eq!(config.get("identity.data_dir").unwrap(), "D:/arcanet-data");
        assert_eq!(config.get("network.mode").unwrap(), "relay");
        assert_eq!(
            config.get("network.bootstraps").unwrap(),
            r#"["/ip4/127.0.0.1/udp/61216/quic-v1/p2p/abc"]"#
        );
        assert_eq!(config.tasks.upload_targets.len(), 2);
        config.set("volunteer.display_name", "测试员甲").unwrap();
        config.set("volunteer.consent_attribution", "true").unwrap();
        assert_eq!(config.get("volunteer.display_name").unwrap(), "测试员甲");
        assert!(config.volunteer.consent_attribution);
        assert!(config
            .set("volunteer.consent_attribution", "maybe")
            .is_err());
        assert_eq!(config.get("system.auto_start").unwrap(), "false");
        assert_eq!(config.get("ui.close_to_tray").unwrap(), "true");
        config.set("system.auto_start", "true").unwrap();
        config.set("ui.close_to_tray", "false").unwrap();
        assert!(config.system.auto_start);
        assert!(!config.ui.close_to_tray);
        assert_eq!(config.get("tasks.max_file_size_mb").unwrap(), "0");
        config.set("tasks.max_file_size_mb", "1024").unwrap();
        assert_eq!(config.tasks.max_file_size_mb, 1024);
    }

    #[test]
    fn desktop_system_defaults_and_toml_compat() {
        let config = Config::default();
        assert!(!config.system.auto_start);
        assert!(config.ui.close_to_tray);
        let old = r#"
version = 1
[ui]
language = "zh-CN"
theme = "dark"
"#;
        let parsed: Config = toml::from_str(old).unwrap();
        assert!(!parsed.system.auto_start);
        assert!(parsed.ui.close_to_tray);
    }

    #[test]
    fn rejects_unknown_keys_and_invalid_values() {
        let mut config = Config::default();
        assert!(matches!(
            config.set("nope.key", "x"),
            Err(ConfigError::UnknownKey(_))
        ));
        assert!(matches!(
            config.set("network.port", "not-a-port"),
            Err(ConfigError::InvalidValue { .. })
        ));
        assert!(matches!(
            config.set("network.mode", "bogus"),
            Err(ConfigError::InvalidValue { .. })
        ));
        assert!(matches!(
            config.set("api.bind", "nonsense"),
            Err(ConfigError::Invalid(_))
        ));
    }

    #[test]
    fn save_and_load_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let mut config = Config::default();
        config.identity.data_dir = dir.path().join("data");
        config.network.port = 4101;
        config.save(&path).unwrap();

        let (loaded, loaded_path) = Config::load(Some(&path)).unwrap();
        assert_eq!(loaded, config);
        assert_eq!(loaded_path, path);
    }

    #[test]
    fn default_data_dir_is_non_empty() {
        let dir = default_data_dir();
        assert!(!dir.as_os_str().is_empty());
        #[cfg(not(target_os = "macos"))]
        assert_eq!(dir, PathBuf::from(DEFAULT_DATA_DIR));
    }

    #[test]
    fn missing_file_returns_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist.toml");
        let (config, _) = Config::load(Some(&path)).unwrap();
        assert_eq!(config, Config::default());
    }

    #[test]
    fn ensure_ledger_section_appends_without_overriding_explicit_config() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("legacy.toml");
        std::fs::write(&legacy_path, "version = 1\r\n# keep me\r\n").unwrap();
        let mut config = Config::default();
        assert!(config.ensure_ledger_section(&legacy_path).unwrap());
        assert!(config.ledger.enabled);
        let text = std::fs::read_to_string(&legacy_path).unwrap();
        assert!(text.contains("# keep me"));
        assert!(text.contains("[ledger]\r\nenabled = true\r\n"));
        let (loaded, _) = Config::load(Some(&legacy_path)).unwrap();
        assert!(loaded.ledger.enabled);
        // Second call is a no-op and keeps an explicit disabled setting.
        assert!(!config.ensure_ledger_section(&legacy_path).unwrap());

        let disabled_path = dir.path().join("disabled.toml");
        std::fs::write(&disabled_path, "[ledger]\nenabled = false\n").unwrap();
        let mut disabled = Config::default();
        assert!(!disabled.ensure_ledger_section(&disabled_path).unwrap());
        let text = std::fs::read_to_string(&disabled_path).unwrap();
        assert_eq!(text, "[ledger]\nenabled = false\n");

        // A new config file is created with ledger enabled.
        let new_path = dir.path().join("nested").join("new.toml");
        let mut fresh = Config::default();
        assert!(fresh.ensure_ledger_section(&new_path).unwrap());
        let (loaded, _) = Config::load(Some(&new_path)).unwrap();
        assert!(loaded.ledger.enabled);
    }

    #[test]
    fn ledger_primary_relay_keys_roundtrip() {
        let mut config = Config::default();
        config
            .set("ledger.primary_relay", "12D3KooWPrimaryRelay")
            .unwrap();
        config
            .set(
                "ledger.primary_relay_addrs",
                r#"["/ip4/1.2.3.4/udp/61216/quic-v1/p2p/12D3KooWPrimaryRelay"]"#,
            )
            .unwrap();
        assert_eq!(config.get("ledger.primary_relay").unwrap(), "12D3KooWPrimaryRelay");
        assert!(config
            .get("ledger.primary_relay_addrs")
            .unwrap()
            .contains("/ip4/1.2.3.4/udp/61216/quic-v1"));
    }

    #[test]
    fn log_rotation_keys_default_and_roundtrip() {
        let mut config = Config::default();
        assert_eq!(config.log.max_file_size_mb, 300);
        assert_eq!(config.log.max_backups, 10);
        assert!(config.log.compress);

        config.set("log.max_file_size_mb", "128").unwrap();
        config.set("log.max_backups", "5").unwrap();
        config.set("log.compress", "false").unwrap();
        assert_eq!(config.get("log.max_file_size_mb").unwrap(), "128");
        assert_eq!(config.get("log.max_backups").unwrap(), "5");
        assert_eq!(config.get("log.compress").unwrap(), "false");
    }
}
