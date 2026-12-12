//! Application and hardware configuration structs and serialization logic.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

use crate::enums::{
    AudioChannelMode, ConnectionMode, ExclusionMode, FeederMode, LockoutMethod, PriorityMode,
    ScannerModel, ALLOWED_SAMPLE_RATES,
};
use crate::error::ConfigError;

/// Configuration for an individual physical scanner channel (Scanner A or B).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScannerConfig {
    pub id: String,
    pub name: String,
    #[serde(default = "default_scanner_model")]
    pub model: ScannerModel,
    #[serde(default)]
    pub connection_mode: ConnectionMode,
    #[serde(default = "default_com_port")]
    pub port: String,
    #[serde(default = "default_baud_rate")]
    pub baud_rate: u32,
    #[serde(default = "default_ip_host")]
    pub ip_host: String,
    #[serde(default = "default_ip_port")]
    pub ip_port: u16,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_poll_interval_ms")]
    pub poll_interval_ms: u64,
    #[serde(default)]
    pub lockout_method: LockoutMethod,
    #[serde(default)]
    pub audio_device_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_device_name: Option<String>,
    #[serde(default)]
    pub audio_channel: AudioChannelMode,
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    #[serde(default)]
    pub filename_template: Option<String>,
    #[serde(default)]
    pub tit2_template: Option<String>,
}

fn default_com_port() -> String {
    "COM5".to_string()
}

const fn default_scanner_model() -> ScannerModel {
    ScannerModel::BCD436HP
}

const fn default_baud_rate() -> u32 {
    115_200
}

fn default_ip_host() -> String {
    "127.0.0.1".to_string()
}

const fn default_ip_port() -> u16 {
    5000
}

const fn default_true() -> bool {
    true
}

const fn default_poll_interval_ms() -> u64 {
    150
}

impl ScannerConfig {
    /// Creates a new radio configuration slot with `ScanScribe` Radio-Sync defaults.
    #[must_use]
    pub fn new_radio(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            model: default_scanner_model(),
            connection_mode: ConnectionMode::Serial,
            port: "NONE".to_string(),
            baud_rate: default_baud_rate(),
            ip_host: default_ip_host(),
            ip_port: default_ip_port(),
            enabled: true,
            poll_interval_ms: default_poll_interval_ms(),
            lockout_method: LockoutMethod::Keypress,
            audio_device_index: None,
            audio_device_name: None,
            audio_channel: AudioChannelMode::Mono,
            audio_enabled: true,
            filename_template: Some("%TT %D %C".to_string()),
            tit2_template: Some("%G - %C".to_string()),
        }
    }

    /// Validates scanner configuration parameters (e.g. allowed baud rate for model).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidBaudRate`] if `baud_rate` is not supported by `model`.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !self.model.is_baud_rate_allowed(self.baud_rate) {
            return Err(ConfigError::InvalidBaudRate {
                model: format!("{:?}", self.model),
                baud_rate: self.baud_rate,
                allowed: self.model.allowed_baud_rates().to_vec(),
            });
        }
        Ok(())
    }
}

/// Configuration for the `ScanScribe` AI transcription dispatcher.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanScribeFeederConfig {
    #[serde(default = "default_true")]
    pub enable_feeder: bool,
    #[serde(default)]
    pub feeder_mode: FeederMode,
    #[serde(default = "default_inbox_directory", alias = "output_directory")]
    pub inbox_directory: String,
    #[serde(default = "default_filename_template")]
    pub filename_template: String,
    #[serde(default = "default_tit2_template")]
    pub tit2_template: String,
    #[serde(default = "default_webhook_url")]
    pub webhook_url: String,
    #[serde(default = "default_audio_format")]
    pub audio_format: String,
    #[serde(default)]
    pub audio_device_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_device_name: Option<String>,
    #[serde(default = "default_sample_rate")]
    pub sample_rate: u32,
    #[serde(default = "default_true")]
    pub enable_sidecar_json: bool,
    #[serde(default = "default_true")]
    pub enable_proscan_tags: bool,
}

fn default_inbox_directory() -> String {
    "A:\\Scanscribe_Projects\\scanscribe\\inbox".to_string()
}

fn default_filename_template() -> String {
    "%DT - %S - %C (%TG)".to_string()
}

fn default_tit2_template() -> String {
    "%C (%TG)".to_string()
}

fn default_webhook_url() -> String {
    "http://127.0.0.1:5000/api/ingest".to_string()
}

fn default_audio_format() -> String {
    "WAV".to_string()
}

const fn default_sample_rate() -> u32 {
    16000
}

impl Default for ScanScribeFeederConfig {
    fn default() -> Self {
        Self {
            enable_feeder: true,
            feeder_mode: FeederMode::DirectoryDrop,
            inbox_directory: default_inbox_directory(),
            filename_template: default_filename_template(),
            tit2_template: default_tit2_template(),
            webhook_url: default_webhook_url(),
            audio_format: default_audio_format(),
            audio_device_index: None,
            audio_device_name: None,
            sample_rate: default_sample_rate(),
            enable_sidecar_json: true,
            enable_proscan_tags: true,
        }
    }
}

impl ScanScribeFeederConfig {
    /// Validates sample rate and audio container formats.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidSampleRate`] if `sample_rate` is not in [`ALLOWED_SAMPLE_RATES`].
    /// Returns [`ConfigError::InvalidAudioFormat`] if `audio_format` is neither "WAV" nor "MP3".
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !ALLOWED_SAMPLE_RATES.contains(&self.sample_rate) {
            return Err(ConfigError::InvalidSampleRate(self.sample_rate));
        }
        let fmt = self.audio_format.to_uppercase();
        if fmt != "WAV" && fmt != "MP3" {
            return Err(ConfigError::InvalidAudioFormat(self.audio_format.clone()));
        }
        Ok(())
    }
}

/// Synchronization and mutual exclusion configuration between dual scanners.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncConfig {
    #[serde(default = "default_true")]
    pub enable_sync: bool,
    #[serde(default)]
    pub exclusion_mode: ExclusionMode,
    #[serde(default)]
    pub priority_mode: PriorityMode,
    #[serde(default = "default_primary_id")]
    pub primary_scanner_id: String,
    #[serde(default = "default_hang_time")]
    pub hang_time_seconds: f64,
    #[serde(default = "default_auto_release")]
    pub auto_release_seconds: f64,
}

fn default_primary_id() -> String {
    "scanner_a".to_string()
}

const fn default_hang_time() -> f64 {
    2.0
}

const fn default_auto_release() -> f64 {
    30.0
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            enable_sync: true,
            exclusion_mode: ExclusionMode::TgidAndFreq,
            priority_mode: PriorityMode::EqualPeers,
            primary_scanner_id: default_primary_id(),
            hang_time_seconds: default_hang_time(),
            auto_release_seconds: default_auto_release(),
        }
    }
}

/// Real-time audio loopback monitor configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioLoopbackConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub output_device_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_device_name: Option<String>,
    #[serde(default = "default_volume")]
    pub volume: f64,
    #[serde(default = "default_pan_mode")]
    pub pan_mode: String,
}

const fn default_volume() -> f64 {
    0.8
}

fn default_pan_mode() -> String {
    "STEREO_SPLIT".to_string()
}

impl Default for AudioLoopbackConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            output_device_index: None,
            output_device_name: None,
            volume: default_volume(),
            pan_mode: default_pan_mode(),
        }
    }
}

/// Default HTTP/WebSocket bind IP address (`127.0.0.1`, localhost-only).
pub const DEFAULT_SERVER_HOST: &str = "127.0.0.1";

/// Default HTTP/WebSocket bind port (`8080`, avoiding `ScanScribe` on `8000`).
pub const DEFAULT_SERVER_PORT: u16 = 8080;

fn default_server_host() -> String {
    DEFAULT_SERVER_HOST.to_string()
}

const fn default_server_port() -> u16 {
    DEFAULT_SERVER_PORT
}

/// Web dashboard and REST/WebSocket server bind configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_server_host")]
    pub host: String,
    #[serde(default = "default_server_port")]
    pub port: u16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_server_host(),
            port: default_server_port(),
        }
    }
}

impl ServerConfig {
    /// Returns `true` when both `host` and `port` match the built-in defaults (`127.0.0.1:8080`).
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.host.trim() == DEFAULT_SERVER_HOST && self.port == DEFAULT_SERVER_PORT
    }

    /// Validates that `host` parses as an IPv4/IPv6 address and `port` is non-zero.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidBindHost`] or [`ConfigError::InvalidBindPort`].
    pub fn validate(&self) -> Result<(), ConfigError> {
        let trimmed = self.host.trim();
        if trimmed.parse::<std::net::IpAddr>().is_err() {
            return Err(ConfigError::InvalidBindHost(self.host.clone()));
        }
        if self.port == 0 {
            return Err(ConfigError::InvalidBindPort(self.port));
        }
        Ok(())
    }

    /// Parses the configured `host` and `port` into a [`std::net::SocketAddr`].
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidBindHost`] or [`ConfigError::InvalidBindPort`].
    pub fn socket_addr(&self) -> Result<std::net::SocketAddr, ConfigError> {
        self.validate()?;
        let ip: std::net::IpAddr = self
            .host
            .trim()
            .parse()
            .map_err(|_| ConfigError::InvalidBindHost(self.host.clone()))?;
        Ok(std::net::SocketAddr::new(ip, self.port))
    }
}

/// Top-level application configuration containing scanner slots, sync rules, feeder, loopback, and server binding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    pub scanner_a: ScannerConfig,
    pub scanner_b: ScannerConfig,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_scanners: Vec<ScannerConfig>,
    #[serde(default)]
    pub sync: SyncConfig,
    #[serde(default)]
    pub feeder: ScanScribeFeederConfig,
    #[serde(default)]
    pub audio_loopback: AudioLoopbackConfig,
    #[serde(default, skip_serializing_if = "ServerConfig::is_default")]
    pub server: ServerConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            scanner_a: ScannerConfig {
                id: "scanner_a".to_string(),
                name: "Scanner A".to_string(),
                model: ScannerModel::BCD436HP,
                connection_mode: ConnectionMode::Serial,
                port: "COM5".to_string(),
                baud_rate: 115_200,
                ip_host: "127.0.0.1".to_string(),
                ip_port: 5000,
                enabled: true,
                poll_interval_ms: 150,
                lockout_method: LockoutMethod::Keypress,
                audio_device_index: None,
                audio_device_name: None,
                audio_channel: AudioChannelMode::Left,
                audio_enabled: true,
                filename_template: Some("%DT - %S - %C (%TG)".to_string()),
                tit2_template: Some("%C (%TG)".to_string()),
            },
            scanner_b: ScannerConfig {
                id: "scanner_b".to_string(),
                name: "Scanner B".to_string(),
                model: ScannerModel::BCD996P2,
                connection_mode: ConnectionMode::Serial,
                port: "NONE".to_string(),
                baud_rate: 115_200,
                ip_host: "127.0.0.1".to_string(),
                ip_port: 5000,
                enabled: true,
                poll_interval_ms: 150,
                lockout_method: LockoutMethod::Keypress,
                audio_device_index: None,
                audio_device_name: None,
                audio_channel: AudioChannelMode::Right,
                audio_enabled: true,
                filename_template: Some("%DT - %S - %C (%TG)".to_string()),
                tit2_template: Some("%C (%TG)".to_string()),
            },
            extra_scanners: Vec::new(),
            sync: SyncConfig::default(),
            feeder: ScanScribeFeederConfig::default(),
            audio_loopback: AudioLoopbackConfig::default(),
            server: ServerConfig::default(),
        }
    }
}

impl AppConfig {
    /// Deserializes `AppConfig` from a JSON string.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Json`] on invalid JSON syntax, or [`ConfigError`] if validation fails.
    pub fn from_json_str(json_str: &str) -> Result<Self, ConfigError> {
        let config: Self = serde_json::from_str(json_str)?;
        config.validate()?;
        Ok(config)
    }

    /// Serializes `AppConfig` to a formatted JSON string.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Json`] if serialization fails.
    pub fn to_json_string(&self) -> Result<String, ConfigError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Loads `AppConfig` from a JSON file.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Io`] on read failure, or [`ConfigError`] on parse or validation failure.
    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let content = std::fs::read_to_string(path)?;
        Self::from_json_str(&content)
    }

    /// Saves `AppConfig` as formatted JSON to a file on disk.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if validation, serialization, or file write fails.
    pub fn save_to_file(&self, path: impl AsRef<Path>) -> Result<(), ConfigError> {
        self.validate()?;
        let content = self.to_json_string()?;
        std::fs::write(path, content)?;
        Ok(())
    }

    /// Returns immutable references to all configured scanners (`scanner_a`, `scanner_b`, and `extra_scanners`).
    #[must_use]
    pub fn all_scanners(&self) -> Vec<&ScannerConfig> {
        let mut list = Vec::with_capacity(2 + self.extra_scanners.len());
        list.push(&self.scanner_a);
        list.push(&self.scanner_b);
        for sc in &self.extra_scanners {
            list.push(sc);
        }
        list
    }

    /// Returns mutable references to all configured scanners (`scanner_a`, `scanner_b`, and `extra_scanners`).
    #[must_use]
    pub fn all_scanners_mut(&mut self) -> Vec<&mut ScannerConfig> {
        let mut list = Vec::with_capacity(2 + self.extra_scanners.len());
        list.push(&mut self.scanner_a);
        list.push(&mut self.scanner_b);
        for sc in &mut self.extra_scanners {
            list.push(sc);
        }
        list
    }

    /// Returns the total number of configured scanner slots.
    #[must_use]
    pub fn scanner_count(&self) -> usize {
        2 + self.extra_scanners.len()
    }

    /// Returns immutable references to all enabled scanners.
    #[must_use]
    pub fn enabled_scanners(&self) -> Vec<&ScannerConfig> {
        self.all_scanners()
            .into_iter()
            .filter(|sc| sc.enabled)
            .collect()
    }

    /// Looks up a configured scanner by `id` (case-insensitive on trimmed ID).
    #[must_use]
    pub fn scanner_by_id(&self, id: &str) -> Option<&ScannerConfig> {
        let target = id.trim();
        self.all_scanners()
            .into_iter()
            .find(|sc| sc.id.trim().eq_ignore_ascii_case(target))
    }

    /// Looks up a mutable configured scanner by `id` (case-insensitive on trimmed ID).
    #[must_use]
    pub fn scanner_by_id_mut(&mut self, id: &str) -> Option<&mut ScannerConfig> {
        let target = id.trim();
        self.all_scanners_mut()
            .into_iter()
            .find(|sc| sc.id.trim().eq_ignore_ascii_case(target))
    }

    fn next_scanner_slot(&self) -> (String, String) {
        let existing_ids: HashSet<String> = self
            .all_scanners()
            .into_iter()
            .map(|s| s.id.trim().to_ascii_lowercase())
            .collect();

        for idx in 2_usize.. {
            let (id, name) = if let Ok(offset) = u8::try_from(idx) {
                if offset < 26 {
                    let ch_lower = (b'a' + offset) as char;
                    let ch_upper = (b'A' + offset) as char;
                    (format!("scanner_{ch_lower}"), format!("Scanner {ch_upper}"))
                } else {
                    let num = idx + 1;
                    (format!("scanner_{num}"), format!("Scanner {num}"))
                }
            } else {
                let num = idx + 1;
                (format!("scanner_{num}"), format!("Scanner {num}"))
            };

            if !existing_ids.contains(&id) {
                return (id, name);
            }
        }
        unreachable!("infinite integer range always yields an unused scanner slot")
    }

    /// Returns the next available scanner ID (e.g. `"scanner_c"`, `"scanner_d"`).
    #[must_use]
    pub fn next_scanner_id(&self) -> String {
        self.next_scanner_slot().0
    }

    /// Returns the next available human-readable scanner display name (e.g. `"Scanner C"`).
    #[must_use]
    pub fn next_scanner_name(&self) -> String {
        self.next_scanner_slot().1
    }

    /// Appends a new scanner slot to `extra_scanners` after validating its ID and settings.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::EmptyScannerId`] if `scanner.id` is blank,
    /// [`ConfigError::DuplicateScannerId`] if the ID already exists,
    /// or [`ConfigError::InvalidBaudRate`] if the baud rate is invalid for its model.
    pub fn add_scanner(&mut self, mut scanner: ScannerConfig) -> Result<(), ConfigError> {
        let trimmed = scanner.id.trim().to_string();
        if trimmed.is_empty() {
            return Err(ConfigError::EmptyScannerId);
        }
        if self.scanner_by_id(&trimmed).is_some() {
            return Err(ConfigError::DuplicateScannerId(trimmed));
        }
        scanner.id = trimmed;
        scanner.validate()?;
        self.extra_scanners.push(scanner);
        Ok(())
    }

    /// Removes an extra scanner slot by ID. Primary slots (`scanner_a` / `scanner_b`) cannot be removed.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::ProtectedScannerId`] for primary slots `scanner_a`/`scanner_b`,
    /// or [`ConfigError::ScannerNotFound`] if no extra scanner matches `id`.
    pub fn remove_scanner(&mut self, id: &str) -> Result<ScannerConfig, ConfigError> {
        let trimmed = id.trim();
        if self.scanner_a.id.trim().eq_ignore_ascii_case(trimmed)
            || self.scanner_b.id.trim().eq_ignore_ascii_case(trimmed)
        {
            return Err(ConfigError::ProtectedScannerId(trimmed.to_string()));
        }
        let Some(pos) = self
            .extra_scanners
            .iter()
            .position(|sc| sc.id.trim().eq_ignore_ascii_case(trimmed))
        else {
            return Err(ConfigError::ScannerNotFound(trimmed.to_string()));
        };
        Ok(self.extra_scanners.remove(pos))
    }

    /// Validates all sub-configurations across every configured scanner slot and feeder.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if any scanner ID is empty/duplicate, baud rate is invalid,
    /// or feeder configuration is invalid.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut seen_ids = HashSet::new();
        for sc in self.all_scanners() {
            let trimmed = sc.id.trim();
            if trimmed.is_empty() {
                return Err(ConfigError::EmptyScannerId);
            }
            if !seen_ids.insert(trimmed.to_ascii_lowercase()) {
                return Err(ConfigError::DuplicateScannerId(trimmed.to_string()));
            }
            sc.validate()?;
        }
        self.feeder.validate()?;
        self.server.validate()?;
        Ok(())
    }
}
