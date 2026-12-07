//! `sc-drivers`: Serial & network transports and Uniden DMA, `HomePatrol`/SDS, and Classic protocol drivers.

#![deny(unsafe_code)]

pub mod classic;
pub mod dma;
pub mod error;
pub mod factory;
pub mod hp;
pub mod parse_util;
pub mod transport;

pub use classic::{parse_classic_response, ClassicDriver};
pub use dma::{parse_dma_response, DmaDriver, DMA_POLL_COMMAND};
pub use error::DriverError;
pub use factory::{
    create_driver_for_model, create_hardware_driver, driver_family_for_model,
    poll_slot_with_autodetect, AnyScannerDriver, DriverFamily, HardwareTransport,
};
pub use hp::{
    clean_display_text, parse_hp_response, parse_sts_fallback, HpDriver, HP_POLL_COMMAND,
};
pub use parse_util::{
    clean_lcd_row_preserving_columns, extract_section, extract_section_raw,
    extract_uid_from_display_lines, normalize_unit_id, normalize_xml_tgid, parse_sts_display_lines,
};
pub use transport::{
    normalize_port_name, ReplayTransport, SerialTransport, TcpTransport, Transport, UdpTransport,
};

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::float_cmp)]
mod tests {
    use super::*;
    use sc_core::{AppConfig, ConnectionMode, ScannerConfig, ScannerModel, ScannerStatus};

    fn get_fixtures_dir() -> std::path::PathBuf {
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        std::path::Path::new(manifest_dir)
            .join("..")
            .join("..")
            .join("fixtures")
            .join("drivers")
    }

    fn make_config(id: &str, model: ScannerModel, port: &str) -> ScannerConfig {
        let mut cfg = AppConfig::default().scanner_a;
        cfg.id = id.to_string();
        cfg.name = format!("Test {}", model.as_str());
        cfg.model = model;
        cfg.connection_mode = ConnectionMode::Serial;
        cfg.port = port.to_string();
        cfg
    }

    #[test]
    fn test_all_5_driver_fixtures_parity() {
        let drv_dir = get_fixtures_dir();
        let cases = [
            ("dma_conventional", "scanner_b", ScannerModel::BCD996P2),
            ("dma_trunk", "scanner_b", ScannerModel::BCD996P2),
            ("dma_scanning", "scanner_b", ScannerModel::BCD996P2),
            ("hp_pipelined", "scanner_a", ScannerModel::BCD436HP),
            ("hp_encrypted", "scanner_a", ScannerModel::SDS100),
        ];

        for (name, scanner_id, model) in cases {
            let txt_path = drv_dir.join(format!("{name}.txt"));
            let json_path = drv_dir.join(format!("{name}_expected.json"));

            let raw_transcript =
                std::fs::read_to_string(&txt_path).expect("failed to read driver transcript");
            let expected_json =
                std::fs::read_to_string(&json_path).expect("failed to read expected json");
            let expected: ScannerStatus =
                serde_json::from_str(&expected_json).expect("failed to parse expected status");

            let cfg = make_config(scanner_id, model, "COM5");
            let replay = ReplayTransport::from_responses([raw_transcript]);
            let mut driver = create_driver_for_model(cfg, replay);

            let actual = driver.poll().clone();

            assert_eq!(actual.scanner_id, expected.scanner_id, "case {name}");
            assert_eq!(actual.model, expected.model, "case {name}");
            assert_eq!(actual.connected, expected.connected, "case {name}");
            assert_eq!(actual.receiving, expected.receiving, "case {name}");
            assert_eq!(actual.system_name, expected.system_name, "case {name}");
            assert_eq!(actual.dept_name, expected.dept_name, "case {name}");
            assert_eq!(actual.channel_name, expected.channel_name, "case {name}");
            assert_eq!(actual.frequency, expected.frequency, "case {name}");
            assert_eq!(actual.tgid, expected.tgid, "case {name}");
            assert_eq!(actual.modulation, expected.modulation, "case {name}");
            assert_eq!(actual.rssi, expected.rssi, "case {name}");
            assert_eq!(actual.status_line, expected.status_line, "case {name}");
        }
    }

    #[test]
    fn test_all_34_models_driver_factory_mapping() {
        for model in ScannerModel::ALL {
            let cfg = make_config("test_scanner", model, "COM1");
            let replay = ReplayTransport::from_responses(Vec::<String>::new());
            let driver = create_driver_for_model(cfg, replay);
            assert_eq!(driver.config().model, model);
        }

        assert_eq!(
            driver_family_for_model(ScannerModel::SDS200),
            DriverFamily::HomePatrolSds
        );
        assert_eq!(
            driver_family_for_model(ScannerModel::SDS100),
            DriverFamily::HomePatrolSds
        );
        assert_eq!(
            driver_family_for_model(ScannerModel::BCD436HP),
            DriverFamily::HomePatrolSds
        );

        assert_eq!(
            driver_family_for_model(ScannerModel::BCD996P2),
            DriverFamily::XtDma
        );
        assert_eq!(
            driver_family_for_model(ScannerModel::BCD325P2),
            DriverFamily::XtDma
        );
        assert_eq!(
            driver_family_for_model(ScannerModel::BCD996XT),
            DriverFamily::XtDma
        );

        assert_eq!(
            driver_family_for_model(ScannerModel::BC125AT),
            DriverFamily::ClassicDn
        );
        assert_eq!(
            driver_family_for_model(ScannerModel::BCD160DN),
            DriverFamily::ClassicDn
        );
        assert_eq!(
            driver_family_for_model(ScannerModel::BC780XLT),
            DriverFamily::ClassicDn
        );
    }

    #[test]
    fn test_hp_sts_screen_fallback_parsing() {
        let sample_sts_hold = concat!(
            "STS,00110110110000, F0:---------9 17:29    ,, S0:--2------- Sep23    ,",
            "________________________,Medical Helicopters /   ,,EMS Agencies (Area Wide),,Statewide               ,",
            "________________________,Air Methods - ARCH      ,,Helicopter              ,,                        ,",
            "________________________,ARCH Dispatch - St Louis,,                        ,,  461.5250MHz\x0f\x10\x0e\x0bC192.8 ,",
            ",EMS Dispatch        ,________________________,                      ,,Tag:--.--.---         ,,0,1,0,0,,,0,OFF,0"
        );

        let cfg = make_config("scanner_a", ScannerModel::BCD436HP, "COM5");
        let replay = ReplayTransport::from_responses([sample_sts_hold]);
        let mut driver = HpDriver::new(cfg, replay);
        let status = driver.poll().clone();

        assert_eq!(status.channel_name, "ARCH Dispatch - St Louis");
        assert_eq!(status.dept_name, "Air Methods - ARCH");
        assert_eq!(
            status.system_name,
            "Medical Helicopters / EMS Agencies (Area Wide)"
        );
        assert_eq!(status.frequency, Some(461.525));
        assert!(status.status_line.contains("HOLD"));
        assert_eq!(status.rssi, 1);

        let sample_sts_scanning = concat!(
            "STS,00110110110000, F0:---------9 17:29    ,, S0:--2------- Sep23    ,",
            "________________________,Missouri Statewide     ,,Emergency Services     ,,Statewide               ,",
            "________________________,Department 1           ,,                        ,,                        ,",
            "________________________,Scanning...             ,,                        ,,                        ,",
            ",                    ,________________________,                      ,,Tag:--.--.---         ,,0,0,0,0,,,0,OFF,0"
        );

        let cfg2 = make_config("scanner_a", ScannerModel::BCD436HP, "COM5");
        let replay2 = ReplayTransport::from_responses([sample_sts_scanning]);
        let mut driver2 = HpDriver::new(cfg2, replay2);
        let status2 = driver2.poll().clone();

        assert_eq!(status2.channel_name, "Scanning...");
        assert_eq!(status2.status_line, "SCANNING");
        assert!(!status2.receiving);
        assert_eq!(status2.frequency, None);
    }

    #[test]
    fn test_hp_driver_seamlessly_parses_dma_scanner() {
        let raw_response = concat!(
            "MDL,BCD996P2\r",
            "STS,00000000000000, F0:---------9 17:29    ,, S0:--2------- Sep23    ,\r",
            "GLG,1557975,NFM,,0,St. Francois,Sheriff,Law 1 Dispatch,1,,,,,0\r",
            "VOL,12\r",
            "SQL,2\r",
            "PWR,272,1557975\r"
        );

        let cfg = make_config("scanner_a", ScannerModel::BCD436HP, "COM5");
        let replay = ReplayTransport::from_responses([raw_response]);
        let mut driver = HpDriver::new(cfg, replay);
        let status = driver.poll().clone();

        assert_eq!(status.model, "BCD996P2");
        assert_eq!(status.system_name, "St. Francois");
        assert_eq!(status.dept_name, "Sheriff");
        assert_eq!(status.channel_name, "Law 1 Dispatch");
        assert_eq!(status.frequency, Some(155.7975));
        assert!(status.receiving);
        assert_eq!(status.rssi, 272);
    }

    #[test]
    fn test_bcd436hp_send_skip_never_sends_key_s() {
        let cfg = make_config("scanner_b", ScannerModel::BCD436HP, "COM6");
        // Simulate knob step failing ("NG", "NG"), then Channel Hold cycle succeeding ("OK", "OK")
        let replay = ReplayTransport::from_responses(["NG", "NG", "OK", "OK"]);
        let mut driver = HpDriver::new(cfg, replay);

        assert!(driver.send_skip());
        let sent = driver.transport().sent_commands();
        assert!(!sent.contains(&"KEY,S,P".to_string()));
        assert_eq!(sent, &["KEY,>,P", "KEY,>, P", "KEY,Z,P", "KEY,Z,P"]);
    }

    #[test]
    fn test_autodetect_upgrades_driver_family_in_place() {
        // Configure as DMA (BCD996P2), but connected radio identifies itself as HomePatrol (BCD436HP)
        let cfg = make_config("scanner_a", ScannerModel::BCD996P2, "COM5");
        let hp_reply = concat!(
            "MDL,BCD436HP\r",
            "STS,001100,,\r",
            "GLG,10401,NFM,,0,County,Fire,Dispatch 1,1,,,,,0\r"
        );
        let replay = ReplayTransport::from_responses([hp_reply]);
        let mut slot = Some(create_driver_for_model(cfg, replay));
        assert_eq!(slot.as_ref().unwrap().family(), DriverFamily::XtDma);

        let (status, changed_model) = poll_slot_with_autodetect(&mut slot).unwrap();
        assert_eq!(changed_model, Some(ScannerModel::BCD436HP));
        assert_eq!(status.model, "BCD436HP");
        assert_eq!(slot.as_ref().unwrap().family(), DriverFamily::HomePatrolSds);
        assert_eq!(
            slot.as_ref().unwrap().config().model,
            ScannerModel::BCD436HP
        );
    }

    #[test]
    fn test_sts_live_lcd_display_parsing() {
        // 1. Full 14-line BCD436HP STS hold screen
        let sample_sts_hold = concat!(
            "STS,00110110110000, F0:---------9 17:29    ,, S0:--2------- Sep23    ,",
            "________________________,Medical Helicopters /   ,,EMS Agencies (Area Wide),,Statewide               ,",
            "________________________,Air Methods - ARCH      ,,Helicopter              ,,                        ,",
            "________________________,ARCH Dispatch - St Louis,,                        ,,  461.5250MHz\x0f\x10\x0e\x0bC192.8 ,",
            ",EMS Dispatch        ,________________________,                      ,,Tag:--.--.---         ,,0,1,0,0,,,0,OFF,0"
        );
        let lines = parse_sts_display_lines(sample_sts_hold);
        assert_eq!(lines.len(), 14);
        let expected_large = [
            false, false, true, true, false, true, true, false, true, true, false, false, false,
            false,
        ];
        for (idx, &exp) in expected_large.iter().enumerate() {
            assert_eq!(lines[idx].large, exp, "row {idx} large flag mismatch");
        }
        assert!(!lines[0].underline_divider);
        assert!(lines[1].underline_divider);
        assert!(lines[4].underline_divider);
        assert!(lines[7].underline_divider);
        assert!(lines[11].underline_divider);
        assert_eq!(lines[2].text, "Medical Helicopters /   ");
        assert_eq!(lines[8].text, "ARCH Dispatch - St Louis");
        assert_eq!(lines[10].text, "  461.5250MHz    C192.8 ");
        assert_eq!(lines[13].text, "Tag:--.--.---         ");

        // 2. Reverse-video ('*', '#') highlights + unescaped comma in alpha tag
        let sts_highlight = concat!(
            "STS,010,Top Bar,   ****,St. Francois, MO        ,################        ,",
            "Bottom Normal,"
        );
        let hl_lines = parse_sts_display_lines(sts_highlight);
        assert_eq!(hl_lines.len(), 3);
        assert_eq!(hl_lines[0].mode, "   ****");
        assert!(!hl_lines[0].large);
        assert_eq!(hl_lines[1].text, "St. Francois, MO        ");
        assert_eq!(hl_lines[1].mode, "################        ");
        assert!(hl_lines[1].large);
        assert_eq!(hl_lines[2].text, "Bottom Normal");
        assert_eq!(hl_lines[2].mode, "");

        // 3. Pipelined HP idle scanning response populates display_lines even while receiving == false
        let hp_idle = concat!(
            "MDL,BCD436HP\r",
            "STS,001101, F0:01------- 13:45    ,, S0:1--------- Nov21    ,________________________,",
            "St. Francois County     ,,Fire Agencies           ,,ID Scan                 ,\r",
            "GLG,,,,,,,,,\r",
            "PWR,-999,0\r",
            "GSI,<XML>,<ScannerInfo/></ScannerInfo>\r"
        );
        let cfg_hp = make_config("scanner_a", ScannerModel::BCD436HP, "COM5");
        let mut drv_hp = HpDriver::new(cfg_hp, ReplayTransport::from_responses([hp_idle]));
        let st_hp = drv_hp.poll().clone();
        assert!(!st_hp.receiving);
        assert_eq!(st_hp.display_lines.len(), 5);
        assert_eq!(st_hp.display_lines[2].text, "St. Francois County     ");
        assert_eq!(st_hp.display_lines[4].text, "ID Scan                 ");

        // 4. Pipelined DMA response populates display_lines
        let dma_idle = concat!(
            "MDL,BCD996P2\r",
            "STS,0110,F0:---------9 17:29    ,,County Fire System      ,****************        ,",
            "Scanning...             ,,                        ,\r",
            "GLG,,,,0,,,,0,,,,,0\r",
            "VOL,12\rSQL,2\rPWR,0,0\r"
        );
        let cfg_dma = make_config("scanner_b", ScannerModel::BCD996P2, "COM6");
        let mut drv_dma = DmaDriver::new(cfg_dma, ReplayTransport::from_responses([dma_idle]));
        let st_dma = drv_dma.poll().clone();
        assert!(!st_dma.receiving);
        assert_eq!(st_dma.display_lines.len(), 4);
        assert_eq!(st_dma.display_lines[1].text, "County Fire System      ");
        assert_eq!(st_dma.display_lines[1].mode, "****************        ");

        // 5. Stub/empty STS returns empty Vec
        assert_eq!(parse_sts_display_lines("STS,001100,,"), Vec::new());
    }

    #[test]
    fn test_hp_real_gsi_attributes_unit_id_and_clear_on_idle() {
        let hp_active = concat!(
            "MDL,BCD436HP\r",
            "STS,00110110,F0:--------- 12:00    ,,MOSWIN                  ,__,,",
            "Department              ,,Dispatch 1 [I-1]        ,\r",
            "GLG,155,NFM,,0,Potosi,Troop I,Dispatch 1 [I-1],0,1,0,0,0,0\r",
            "PWR,316,1703875\r",
            "GSI,<XML>,<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
            "<ScannerInfo Mode=\"Trunk Scan\" V_Screen=\"trunk_scan\">",
            "<Department Name=\"Missouri Highway Patrol - Troop I (Rolla)\"/>",
            "<TGID Name=\"Dispatch 1 [I-1]\" TGID=\"TGID: 155\"/>",
            "<UnitID Name=\"Engine 12\" U_Id=\"UID:3210085\"/>",
            "<SiteFrequency Freq=\" 170.3875MHz\"/>",
            "<Property P25Status=\"None\" Mute=\"Unmute\" Rssi=\"316\"/>",
            "</ScannerInfo>\r"
        );
        let hp_idle = concat!(
            "MDL,BCD436HP\r",
            "STS,001101,F0:--------- 12:00    ,,MOSWIN                  ,__,,",
            "Department              ,,Scanning...             ,\r",
            "GLG,,,,,,,,,\r",
            "PWR,-999,0\r",
            "GSI,<XML>,<ScannerInfo Mode=\"Trunk Scan\"/></ScannerInfo>\r"
        );

        let cfg = make_config("scanner_a", ScannerModel::BCD436HP, "COM5");
        let replay = ReplayTransport::from_responses([hp_active, hp_idle]);
        let mut driver = HpDriver::new(cfg, replay);

        let st_active = driver.poll().clone();
        assert!(st_active.receiving);
        assert_eq!(st_active.tgid.as_deref(), Some("155"));
        assert_eq!(st_active.frequency, Some(170.3875));
        assert_eq!(st_active.unit_id.as_deref(), Some("3210085"));
        assert_eq!(st_active.unit_id_name.as_deref(), Some("Engine 12"));

        let st_idle = driver.poll().clone();
        assert!(!st_idle.receiving);
        assert_eq!(st_idle.unit_id, None);
        assert_eq!(st_idle.unit_id_name, None);
    }

    #[test]
    fn test_hp_encrypted_fixture_populates_unit_id_and_sts_uid_fallback() {
        let drv_dir = get_fixtures_dir();
        let raw_enc = std::fs::read_to_string(drv_dir.join("hp_encrypted.txt")).unwrap();
        let cfg = make_config("scanner_a", ScannerModel::SDS100, "COM5");
        let mut drv = HpDriver::new(cfg, ReplayTransport::from_responses([raw_enc]));
        let st = drv.poll().clone();
        assert_eq!(st.unit_id.as_deref(), Some("720101"));

        let hp_sts_uid = concat!(
            "MDL,BCD436HP\r",
            "STS,00110110,F0:--------- 12:00    ,,MOSWIN                  ,__,,",
            "Fire Dispatch           ,,UID:44021   Fire Tac    ,\r",
            "GLG,10401,NFM,,0,MOSWIN,Fire Dispatch,Fire Tac,0,1,0,0,0,0\r",
            "PWR,4,8535000\r"
        );
        let cfg2 = make_config("scanner_a", ScannerModel::BCD436HP, "COM5");
        let mut drv2 = HpDriver::new(cfg2, ReplayTransport::from_responses([hp_sts_uid]));
        let st2 = drv2.poll().clone();
        assert!(st2.receiving);
        assert_eq!(st2.unit_id.as_deref(), Some("44021"));
    }

    #[test]
    fn test_dma_uid_extraction_clear_and_no_false_positives() {
        let dma_with_i_uid = concat!(
            "MDL,BCD996P2\r",
            "STS,011000,St. Francois,,Law 2,,i180010   155.7675,,S0:*****67890,,GRP----------,\r",
            "GLG,1557675,NFM,,0,St. Francois,Sheriff,Law 2,1,,,,,0\r",
            "PWR,220,1557675\r"
        );
        let dma_with_uid_label = concat!(
            "MDL,BCD996P2\r",
            "STS,011000,St. Francois,,Law 2,,UID:99012   155.7675,,S0:*****67890,,GRP----------,\r",
            "GLG,1557675,NFM,,0,St. Francois,Sheriff,Law 2,1,,,,,0\r",
            "PWR,220,1557675\r"
        );
        let dma_no_uid = concat!(
            "MDL,BCD996P2\r",
            "STS,011000,St. Francois,,Dispatch 1 [I-1],,155.7675,,S0:*****67890,,GRP----------,\r",
            "GLG,1557675,NFM,,0,St. Francois,Sheriff,Dispatch 1 [I-1],1,,,,,0\r",
            "PWR,220,1557675\r"
        );
        let dma_idle = concat!(
            "MDL,BCD996P2\r",
            "STS,011000,St. Francois,,SCAN,,S0:*****67890,,GRP----------,\r",
            "GLG,,,,0,,,,0,,,,,0\r",
            "PWR,0,0\r"
        );

        let cfg = make_config("scanner_b", ScannerModel::BCD996P2, "COM6");
        let replay = ReplayTransport::from_responses([
            dma_with_i_uid,
            dma_idle,
            dma_with_uid_label,
            dma_no_uid,
        ]);
        let mut drv = DmaDriver::new(cfg, replay);

        let st1 = drv.poll().clone();
        assert!(st1.receiving);
        assert_eq!(st1.unit_id.as_deref(), Some("180010"));

        let st2 = drv.poll().clone();
        assert!(!st2.receiving);
        assert_eq!(st2.unit_id, None);

        let st3 = drv.poll().clone();
        assert!(st3.receiving);
        assert_eq!(st3.unit_id.as_deref(), Some("99012"));

        let st4 = drv.poll().clone();
        assert!(st4.receiving);
        assert_eq!(st4.unit_id, None);
    }
}
