//! Pure string extraction helpers for Uniden multi-command pipelined responses.

use std::time::{SystemTime, UNIX_EPOCH};

use sc_core::{DisplayLine, ScannerStatus};

/// Resets all active call/frequency metadata fields and sets `status_line` for an inactive scanner
/// (e.g. `"DISABLED"` or `"NO PORT (SELECT IN SETTINGS)"`).
pub fn set_inactive_status(status: &mut ScannerStatus, status_line: &str) {
    status.connected = false;
    status.receiving = false;
    status.avoided = false;
    status.rssi = 0;
    status.tgid = None;
    status.frequency = None;
    status.unit_id = None;
    status.unit_id_name = None;
    status.tone = None;
    status.system_name.clear();
    status.dept_name.clear();
    status.channel_name.clear();
    status.display_lines.clear();
    status.status_line = status_line.to_string();
}

/// Extracts the raw payload of a specific command tag from a CR/LF-delimited pipelined response
/// without trimming leading/trailing spaces (preserving fixed-width LCD column alignment).
#[must_use]
pub fn extract_section_raw<'a>(data: &'a str, key: &str) -> Option<&'a str> {
    for line in data.split(['\r', '\n']) {
        if let Some(rest) = line.strip_prefix(key) {
            return Some(rest);
        }
    }
    None
}

/// Converts non-printable Uniden glyph bytes (`< 0x20`, `0x7F`, non-ASCII) into single spaces
/// so character column alignment with `STS` mode masks stays intact.
#[must_use]
pub fn clean_lcd_row_preserving_columns(text: &str) -> String {
    text.chars()
        .map(|c| if (' '..='~').contains(&c) { c } else { ' ' })
        .collect()
}

fn is_sts_mode_token(tok: &str) -> bool {
    tok.is_empty()
        || tok
            .bytes()
            .all(|b| matches!(b, b' ' | b'*' | b'_' | b'#' | b'^'))
}

/// Parses a Uniden `STS` response (either with or without leading `"STS,"`) into structured
/// [`DisplayLine`] entries preserving font size (`DISP_FORM`) and highlight/divider attributes.
#[must_use]
pub fn parse_sts_display_lines(sts_payload: &str) -> Vec<DisplayLine> {
    let payload = sts_payload.strip_prefix("STS,").unwrap_or(sts_payload);
    let tokens: Vec<&str> = payload.split(',').collect();
    if tokens.len() < 2 {
        return Vec::new();
    }

    let disp_form = tokens[0].trim();
    if disp_form.len() < 2 || !disp_form.bytes().all(|b| b == b'0' || b == b'1') {
        return Vec::new();
    }

    let mut lines = Vec::with_capacity(disp_form.len());
    let mut idx = 1usize;

    for row_idx in 0..disp_form.len() {
        if idx >= tokens.len() {
            break;
        }
        let mut raw_text = tokens[idx].to_string();
        idx += 1;

        // Rejoin unescaped literal commas inside scanner alpha tags (stopping if the next token is a mode mask).
        while idx < tokens.len() && !is_sts_mode_token(tokens[idx]) && raw_text.len() <= 64 {
            raw_text.push(',');
            raw_text.push_str(tokens[idx]);
            idx += 1;
        }

        let raw_mode = if idx < tokens.len() {
            let m = tokens[idx];
            idx += 1;
            m
        } else {
            ""
        };

        let text = clean_lcd_row_preserving_columns(&raw_text);
        let large = disp_form.as_bytes().get(row_idx) == Some(&b'1');
        let underscore_count = raw_mode.bytes().filter(|&b| b == b'_').count();
        let underline_divider =
            underscore_count >= 8 && raw_mode.bytes().all(|b| b == b'_' || b == b' ');
        let mode =
            if underline_divider || !raw_mode.bytes().any(|b| matches!(b, b'*' | b'_' | b'#')) {
                String::new()
            } else {
                raw_mode.to_string()
            };

        lines.push(DisplayLine {
            text,
            mode,
            large,
            underline_divider,
        });
    }

    let any_visible = lines
        .iter()
        .any(|l| !l.text.trim().is_empty() || !l.mode.is_empty() || l.underline_divider);
    if any_visible {
        lines
    } else {
        Vec::new()
    }
}

/// Extracts any `STS,` section from a single or pipelined response and updates
/// `status.display_lines` when at least one non-blank LCD line is present.
pub fn update_sts_display_lines(res: &str, status: &mut ScannerStatus) {
    if let Some(sts_raw) = extract_section_raw(res, "STS,") {
        let lines = parse_sts_display_lines(sts_raw);
        if !lines.is_empty() {
            status.display_lines = lines;
        }
    }
}

/// Extracts the payload of a specific command tag from a CR/LF-delimited pipelined response.
///
/// Matches `(?:^|[\r\n]){key}(.*?)(?:[\r\n]|$)` (e.g. `extract_section(resp, "GLG,")` finds
/// `\rGLG,<payload>\r` or `^GLG,<payload>\r`).
#[must_use]
pub fn extract_section(data: &str, key: &str) -> Option<String> {
    for line in data.split(['\r', '\n']) {
        if let Some(rest) = line.strip_prefix(key) {
            return Some(rest.trim().to_string());
        }
    }
    None
}

/// Normalizes a scanner Unit ID string (`"UID:3210085"`, `"ID:i180010"`, `"i180010"`, etc.).
///
/// Strips `UID:` / `UID ` / `ID:` prefixes (case-insensitive) and a DMA `i`/`I` prefix when
/// followed exclusively by ASCII digits. Rejects empty strings, placeholders (`"NONE"`, `"N/A"`,
/// repeated `-`/`_`/`*`), and returns `None` if nothing valid remains.
#[must_use]
pub fn normalize_unit_id(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.as_bytes()
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"UID:") || p.eq_ignore_ascii_case(b"UID "))
    {
        s = s[4..].trim();
    }
    if s.as_bytes()
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"ID:"))
    {
        s = s[3..].trim();
    }
    if let Some(rest) = s.strip_prefix(['i', 'I']) {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            s = rest;
        }
    }
    if s.is_empty()
        || s.eq_ignore_ascii_case("NONE")
        || s.eq_ignore_ascii_case("N/A")
        || s.bytes().all(|b| matches!(b, b'-' | b'_' | b'*'))
    {
        return None;
    }
    Some(s.to_string())
}

/// Normalizes an XML `TGID` attribute value (`"TGID: 155"`, `"ID:10401"`, `"51022"`, etc.).
///
/// Strips `TGID:` / `ID:` prefixes (case-insensitive) and rejects empty or placeholder values.
#[must_use]
pub fn normalize_xml_tgid(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.as_bytes()
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"TGID:"))
    {
        s = s[5..].trim();
    } else if s
        .as_bytes()
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"ID:"))
    {
        s = s[3..].trim();
    }
    if s.is_empty()
        || s.eq_ignore_ascii_case("NONE")
        || s.eq_ignore_ascii_case("N/A")
        || s.bytes().all(|b| matches!(b, b'-' | b'_'))
    {
        return None;
    }
    Some(s.to_string())
}

/// Extracts a Unit ID from live LCD `STS` [`DisplayLine`] entries.
///
/// Pass 1 (all models): looks for `UID:<token>` (case-insensitive).
/// Pass 2 (`allow_dma_i_prefix == true`, DMA models like `BCD996P2`): looks for `ID:i<digits>`
/// or a whitespace-delimited `i<digits>` token (`2..=8` digits with lowercase `'i'`).
#[must_use]
pub fn extract_uid_from_display_lines(
    lines: &[DisplayLine],
    allow_dma_i_prefix: bool,
) -> Option<String> {
    // Pass 1: explicit "UID:" label (HP/SDS and custom DMA labels)
    for line in lines {
        let bytes = line.text.as_bytes();
        let mut idx = 0usize;
        while idx + 4 <= bytes.len() {
            if bytes[idx..idx + 4].eq_ignore_ascii_case(b"UID:") {
                let after = line.text[idx + 4..].trim_start();
                let token: String = after
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .collect();
                if let Some(uid) = normalize_unit_id(&token) {
                    if uid.bytes().any(|b| b.is_ascii_digit()) {
                        return Some(uid);
                    }
                }
                idx += 4;
            } else {
                idx += 1;
            }
        }
    }

    if !allow_dma_i_prefix {
        return None;
    }

    // Pass 2a: DMA "ID:i<digits>" / "ID: i<digits>"
    for line in lines {
        let bytes = line.text.as_bytes();
        let mut idx = 0usize;
        while idx + 3 <= bytes.len() {
            if bytes[idx..idx + 3].eq_ignore_ascii_case(b"ID:") {
                let after = line.text[idx + 3..].trim_start();
                if let Some(rest) = after.strip_prefix(['i', 'I']) {
                    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                    if !digits.is_empty() {
                        return Some(digits);
                    }
                }
                idx += 3;
            } else {
                idx += 1;
            }
        }
    }

    // Pass 2b: DMA standalone whitespace-delimited "i<2..=8 digits>" token
    for line in lines {
        for token in line.text.split_whitespace() {
            if let Some(digits) = token.strip_prefix('i') {
                if (2..=8).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Some(digits.to_string());
                }
            }
        }
    }

    None
}

/// Returns the current UNIX timestamp in fractional seconds.
#[must_use]
pub fn now_unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_section_pipelined() {
        let sample =
            "MDL,BCD996P2\rSTS,000000\rGLG,155.7975,NFM,,0,Sys,Dept,Chan,1\rPWR,4,15579750\r";
        assert_eq!(extract_section(sample, "MDL,").as_deref(), Some("BCD996P2"));
        assert_eq!(
            extract_section(sample, "GLG,").as_deref(),
            Some("155.7975,NFM,,0,Sys,Dept,Chan,1")
        );
        assert_eq!(
            extract_section(sample, "PWR,").as_deref(),
            Some("4,15579750")
        );
        assert_eq!(extract_section(sample, "GSI,"), None);
    }

    #[test]
    fn test_normalize_unit_id_and_xml_tgid() {
        assert_eq!(normalize_unit_id("UID:3210085").as_deref(), Some("3210085"));
        assert_eq!(
            normalize_unit_id(" uid: 180010 ").as_deref(),
            Some("180010")
        );
        assert_eq!(normalize_unit_id("ID:i180010").as_deref(), Some("180010"));
        assert_eq!(normalize_unit_id("i180010").as_deref(), Some("180010"));
        assert_eq!(normalize_unit_id("720101").as_deref(), Some("720101"));
        assert_eq!(normalize_unit_id(""), None);
        assert_eq!(normalize_unit_id("NONE"), None);
        assert_eq!(normalize_unit_id("UID:----"), None);

        assert_eq!(normalize_xml_tgid("TGID: 155").as_deref(), Some("155"));
        assert_eq!(normalize_xml_tgid("ID:10401").as_deref(), Some("10401"));
        assert_eq!(normalize_xml_tgid("51022").as_deref(), Some("51022"));
        assert_eq!(normalize_xml_tgid("").as_deref(), None);
        assert_eq!(normalize_xml_tgid("NONE").as_deref(), None);
    }

    #[test]
    fn test_extract_uid_from_display_lines() {
        let mk_line = |text: &str| DisplayLine {
            text: text.to_string(),
            mode: String::new(),
            large: false,
            underline_divider: false,
        };

        let hp_lines = vec![
            mk_line("Missouri Statewide"),
            mk_line("Dispatch 1 [I-1]"),
            mk_line("UID: 3210085   P25"),
        ];
        assert_eq!(
            extract_uid_from_display_lines(&hp_lines, false).as_deref(),
            Some("3210085")
        );

        let dma_id_lines = vec![mk_line("St. Francois"), mk_line("ID:i180010  Law 1")];
        assert_eq!(
            extract_uid_from_display_lines(&dma_id_lines, true).as_deref(),
            Some("180010")
        );

        let dma_tok_lines = vec![mk_line("County Fire"), mk_line("  i180010   155.7675")];
        assert_eq!(
            extract_uid_from_display_lines(&dma_tok_lines, true).as_deref(),
            Some("180010")
        );
        // HP mode should not match standalone `i180010`
        assert_eq!(extract_uid_from_display_lines(&dma_tok_lines, false), None);

        // Reject non-UID strings on live LCD screens
        let non_uid_lines = vec![
            mk_line("St. Francois"),
            mk_line("Dispatch 1 [I-1]"),
            mk_line("S0:*****67890"),
            mk_line("GRP----------"),
            mk_line("UID:-----"),
        ];
        assert_eq!(extract_uid_from_display_lines(&non_uid_lines, true), None);
    }
}
