//! `sc-core`: Configuration models, domain enums, and scanner status definitions.

#![deny(unsafe_code)]

pub mod config;
pub mod enums;
pub mod error;
pub mod status;

pub use config::{
    AppConfig, AudioLoopbackConfig, ScanScribeFeederConfig, ScannerConfig, ServerConfig,
    SyncConfig, DEFAULT_SERVER_HOST, DEFAULT_SERVER_PORT,
};
pub use enums::{
    AudioChannelMode, ConnectionMode, ExclusionMode, FeederMode, LockoutMethod, PriorityMode,
    ScannerModel, ALLOWED_SAMPLE_RATES,
};
pub use error::ConfigError;
pub use status::{normalize_frequency, DisplayLine, ScannerStatus};

/// Returns the version of the `sc-core` crate.
#[must_use]
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unreadable_literal)]
mod tests {
    use super::*;

    #[test]
    fn test_version() {
        assert_eq!(version(), "0.1.0");
    }

    #[test]
    fn test_default_config_validates() {
        let config = AppConfig::default();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_load_real_production_config_json() {
        // Read the production fixture config.production.json from fixtures/
        let config_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/config.production.json"
        );
        let content =
            std::fs::read_to_string(config_path).expect("Failed to read root config.json");

        let config =
            AppConfig::from_json_str(&content).expect("Failed to deserialize root config.json");

        assert_eq!(config.scanner_a.id, "scanner_a");
        assert_eq!(config.scanner_a.model, ScannerModel::BCD996P2);
        assert_eq!(config.scanner_a.port, "COM5");
        assert_eq!(config.scanner_a.connection_mode, ConnectionMode::Serial);
        assert_eq!(config.scanner_a.audio_channel, AudioChannelMode::Mono);

        assert_eq!(config.scanner_b.id, "scanner_b");
        assert_eq!(config.scanner_b.model, ScannerModel::BCD996P2);
        assert_eq!(config.scanner_b.port, "NONE");
        assert!(!config.scanner_b.enabled);

        assert_eq!(config.sync.exclusion_mode, ExclusionMode::TgidAndFreq);
        assert_eq!(config.sync.priority_mode, PriorityMode::EqualPeers);

        assert_eq!(config.feeder.feeder_mode, FeederMode::DirectoryDrop);
        assert_eq!(config.feeder.sample_rate, 16000);
        assert_eq!(config.feeder.audio_format, "MP3");

        // Test roundtrip: serialize back to JSON and re-parse
        let serialized = config.to_json_string().expect("Serialization failed");
        let roundtrip = AppConfig::from_json_str(&serialized).expect("Roundtrip parsing failed");
        assert_eq!(config, roundtrip);
    }

    #[test]
    fn test_scanner_baud_rate_validation() {
        let mut cfg = ScannerConfig {
            id: "test".to_string(),
            name: "Test Radio".to_string(),
            model: ScannerModel::BC125AT,
            connection_mode: ConnectionMode::Serial,
            port: "COM1".to_string(),
            baud_rate: 115_200,
            ip_host: "127.0.0.1".to_string(),
            ip_port: 5000,
            enabled: true,
            poll_interval_ms: 150,
            lockout_method: LockoutMethod::Keypress,
            audio_device_index: None,
            audio_device_name: None,
            audio_channel: AudioChannelMode::Mono,
            audio_enabled: true,
            filename_template: None,
            tit2_template: None,
        };
        assert!(cfg.validate().is_ok());

        // BC125AT only supports 115200; 9600 must fail
        cfg.baud_rate = 9600;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_feeder_sample_rate_validation() {
        let mut feeder = ScanScribeFeederConfig::default();
        assert!(feeder.validate().is_ok());

        // Test all 5 allowed rates
        for rate in [8000, 11025, 16000, 22050, 44100] {
            feeder.sample_rate = rate;
            assert!(feeder.validate().is_ok());
        }

        // Invalid rates must fail
        for invalid in [0, 4000, 12000, 48000, 96000] {
            feeder.sample_rate = invalid;
            assert!(feeder.validate().is_err());
        }
    }

    #[test]
    fn test_frequency_normalization() {
        assert_eq!(normalize_frequency(Some(155.7975)), Some(155.7975));
        assert_eq!(normalize_frequency(Some(851.25)), Some(851.25));
        // 10Hz units
        assert_eq!(normalize_frequency(Some(15_579_750.0)), Some(155.7975));
        // 100Hz units
        assert_eq!(normalize_frequency(Some(1_557_975.0)), Some(155.7975));
        // Non-positive or None
        assert_eq!(normalize_frequency(Some(0.0)), None);
        assert_eq!(normalize_frequency(None), None);
    }

    #[test]
    fn test_multi_radio_config_add_remove_lookup_and_validation() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.scanner_count(), 2);
        assert_eq!(cfg.all_scanners().len(), 2);
        assert_eq!(cfg.enabled_scanners().len(), 2);
        assert_eq!(cfg.next_scanner_id(), "scanner_c");
        assert_eq!(cfg.next_scanner_name(), "Scanner C");

        // Legacy JSON omits empty extra_scanners
        let default_json = cfg.to_json_string().expect("serialize default");
        assert!(!default_json.contains("extra_scanners"));

        // Add 3rd radio (SDS200) and 4th radio (BCD536HP)
        let mut radio_c = ScannerConfig::new_radio(cfg.next_scanner_id(), cfg.next_scanner_name());
        radio_c.model = ScannerModel::SDS200;
        radio_c.connection_mode = ConnectionMode::Ip;
        radio_c.ip_host = "192.168.10.50".to_string();
        cfg.add_scanner(radio_c).expect("add scanner_c");

        assert_eq!(cfg.scanner_count(), 3);
        assert_eq!(cfg.next_scanner_id(), "scanner_d");
        assert_eq!(cfg.next_scanner_name(), "Scanner D");

        let mut radio_d = ScannerConfig::new_radio(cfg.next_scanner_id(), cfg.next_scanner_name());
        radio_d.model = ScannerModel::BCD536HP;
        radio_d.enabled = false;
        cfg.add_scanner(radio_d).expect("add scanner_d");

        assert_eq!(cfg.scanner_count(), 4);
        assert_eq!(cfg.enabled_scanners().len(), 3);
        assert_eq!(
            cfg.scanner_by_id("scanner_c").map(|s| s.model),
            Some(ScannerModel::SDS200)
        );

        // Mutate extra radio through scanner_by_id_mut and verify JSON round-trip
        if let Some(sc) = cfg.scanner_by_id_mut("scanner_c") {
            sc.port = "UDP".to_string();
        }
        let roundtrip =
            AppConfig::from_json_str(&cfg.to_json_string().expect("serialize 4-radio config"))
                .expect("roundtrip 4-radio config");
        assert_eq!(roundtrip, cfg);
        assert_eq!(roundtrip.scanner_count(), 4);

        // Reject duplicate ID, empty ID, and invalid baud rate on extra slot
        let dup = ScannerConfig::new_radio("SCANNER_C", "Dup");
        assert!(matches!(
            cfg.add_scanner(dup),
            Err(ConfigError::DuplicateScannerId(_))
        ));

        let blank = ScannerConfig::new_radio("   ", "Blank");
        assert!(matches!(
            cfg.add_scanner(blank),
            Err(ConfigError::EmptyScannerId)
        ));

        let mut bad_baud = ScannerConfig::new_radio("scanner_e", "Scanner E");
        bad_baud.model = ScannerModel::BC125AT;
        bad_baud.baud_rate = 9600;
        assert!(matches!(
            cfg.add_scanner(bad_baud),
            Err(ConfigError::InvalidBaudRate { .. })
        ));

        // Reject duplicate inside extra_scanners on direct validate()
        let mut bad_cfg = cfg.clone();
        bad_cfg
            .extra_scanners
            .push(ScannerConfig::new_radio("scanner_a", "Collision"));
        assert!(matches!(
            bad_cfg.validate(),
            Err(ConfigError::DuplicateScannerId(_))
        ));

        // Protected slot guard & removal
        assert!(matches!(
            cfg.remove_scanner("scanner_a"),
            Err(ConfigError::ProtectedScannerId(_))
        ));
        let removed = cfg
            .remove_scanner("scanner_c")
            .expect("remove scanner_c cleanly");
        assert_eq!(removed.id, "scanner_c");
        assert_eq!(cfg.scanner_count(), 3);
        assert_eq!(cfg.next_scanner_id(), "scanner_c");
        assert!(matches!(
            cfg.remove_scanner("scanner_z"),
            Err(ConfigError::ScannerNotFound(_))
        ));
    }

    #[test]
    fn test_server_config_validation_and_default_omission() {
        let mut cfg = AppConfig::default();
        let default_json = cfg.to_json_string().expect("serialize default config");
        let parsed_val: serde_json::Value =
            serde_json::from_str(&default_json).expect("valid json");
        assert!(
            parsed_val.get("server").is_none(),
            "default server config should be omitted for golden fixture parity"
        );

        // Non-default IPv4 LAN bind round-trip
        cfg.server = ServerConfig {
            host: "0.0.0.0".to_string(),
            port: 8090,
        };
        assert!(!cfg.server.is_default());
        assert_eq!(
            cfg.server.socket_addr().expect("valid IPv4 socket addr"),
            "0.0.0.0:8090"
                .parse::<std::net::SocketAddr>()
                .expect("valid socket literal")
        );
        let serialized = cfg.to_json_string().expect("serialize custom server");
        let reparsed = AppConfig::from_json_str(&serialized).expect("reparse custom server");
        assert_eq!(reparsed.server, cfg.server);

        // Non-default IPv6 loopback round-trip
        let ipv6_cfg = ServerConfig {
            host: "::1".to_string(),
            port: 8081,
        };
        assert_eq!(
            ipv6_cfg.socket_addr().expect("valid IPv6 socket addr"),
            "[::1]:8081"
                .parse::<std::net::SocketAddr>()
                .expect("valid IPv6 socket literal")
        );

        // Invalid IP host rejected
        let mut bad_ip = AppConfig::default();
        bad_ip.server.host = "999.999.1.1".to_string();
        assert!(matches!(
            bad_ip.validate(),
            Err(ConfigError::InvalidBindHost(_))
        ));

        // Port 0 rejected
        let mut bad_port = AppConfig::default();
        bad_port.server.port = 0;
        assert!(matches!(
            bad_port.validate(),
            Err(ConfigError::InvalidBindPort(0))
        ));
    }
}
