//! Capability-gated OSC terminal protocol helpers.
//!
//! Covers:
//! - OSC 133 (`A`/`B`/`C`) semantic prompt zone markers for inline scrollback.
//! - OSC 8 terminal hyperlinks.
//! - OSC 7501 program status reporting (`working`, `blocked`, `done`, `error`, `clear`).
//! - OSC 9;4 indeterminate progress reporting.
//! - OSC 22 pointer cursor shape sequences.
//! - DEC mode 2031 color-scheme change reporting and xterm `modifyOtherKeys`.
//! - OSC 10/11/4 RGB color reply parsing and luminance classification.
//! - DA1 (`\x1b[?...c`) sentinel detection paired with OSC 11 background probes.

use crate::app::{Activity, AppState};
use crate::theme::Background;

/// Enable DEC mode 2031 terminal color-scheme change notifications.
pub const DEC_2031_ENABLE: &[u8] = b"\x1b[?2031h";
/// Disable DEC mode 2031 terminal color-scheme change notifications.
pub const DEC_2031_DISABLE: &[u8] = b"\x1b[?2031l";
/// Enable xterm `modifyOtherKeys` level 2 (fallback when Kitty keyboard is unavailable).
pub const MODIFY_OTHER_KEYS_ENABLE: &[u8] = b"\x1b[>4;2m";
/// Disable xterm `modifyOtherKeys`.
pub const MODIFY_OTHER_KEYS_DISABLE: &[u8] = b"\x1b[>4;0m";

/// Pointer cursor shape for OSC 22 mouse cursor control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PointerShape {
    /// Restore the default cursor (or `text` I-beam on Ghostty).
    Default,
    /// Hand/pointer cursor for interactive targets.
    Pointer,
    /// Horizontal resize cursor.
    ResizeEw,
}

/// Encode an OSC 9;4 progress sequence (`3` indeterminate busy, `0` clear).
pub fn encode_osc9_4_progress(active: bool) -> &'static [u8] {
    if active {
        b"\x1b]9;4;3\x07"
    } else {
        b"\x1b]9;4;0\x07"
    }
}

/// Encode an OSC 22 pointer cursor shape sequence.
///
/// Ghostty keeps the prior arrow over text cells when reset with an empty
/// string; pass `use_ghostty_text_reset = true` to emit `text` instead.
pub fn encode_osc22_pointer(shape: PointerShape, use_ghostty_text_reset: bool) -> Vec<u8> {
    let name = match shape {
        PointerShape::Default if use_ghostty_text_reset => "text",
        PointerShape::Default => "",
        PointerShape::Pointer => "pointer",
        PointerShape::ResizeEw => "ew-resize",
    };
    format!("\x1b]22;{name}\x07").into_bytes()
}

/// Parsed reply from an OSC 10, OSC 11, or OSC 4 color query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OscColorReply {
    /// OSC 10 default foreground color.
    Foreground((u8, u8, u8)),
    /// OSC 11 default background color.
    Background((u8, u8, u8)),
    /// OSC 4 ANSI palette entry (index `0..16`).
    Palette {
        /// Palette slot index (`0..16`).
        index: u8,
        /// Decoded 8-bit RGB color.
        rgb: (u8, u8, u8),
    },
}

fn scale_hex_channel(part: &str) -> Option<u8> {
    if part.is_empty() || part.len() > 4 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(part, 16).ok()?;
    let scaled = match part.len() {
        1 => value * 0x11,
        2 => value,
        3 => (value * 255 + 2047) / 4095,
        4 => (value * 255 + 32767) / 65535,
        _ => return None,
    };
    Some(scaled as u8)
}

/// Parse an X11 (`rgb:`/`rgba:` with 1- to 4-digit hex channels) or hash
/// (`#rrggbb`, `#rrrrggggbbbb`) color specification into 8-bit RGB.
pub fn parse_osc_rgb_spec(spec: &str) -> Option<(u8, u8, u8)> {
    let trimmed = spec.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return match hex.len() {
            6 => Some((
                scale_hex_channel(&hex[0..2])?,
                scale_hex_channel(&hex[2..4])?,
                scale_hex_channel(&hex[4..6])?,
            )),
            12 => Some((
                scale_hex_channel(&hex[0..4])?,
                scale_hex_channel(&hex[4..8])?,
                scale_hex_channel(&hex[8..12])?,
            )),
            _ => None,
        };
    }
    let (body, expect_channels) = if let Some(rest) = trimmed.strip_prefix("rgb:") {
        (rest, 3)
    } else if let Some(rest) = trimmed.strip_prefix("rgba:") {
        (rest, 4)
    } else {
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("rgb:") {
            return parse_x11_channels(rest, 3);
        }
        if let Some(rest) = lower.strip_prefix("rgba:") {
            return parse_x11_channels(rest, 4);
        }
        return None;
    };
    parse_x11_channels(body, expect_channels)
}

fn parse_x11_channels(body: &str, expect_channels: usize) -> Option<(u8, u8, u8)> {
    let mut parts = body.split('/');
    let r = scale_hex_channel(parts.next()?)?;
    let g = scale_hex_channel(parts.next()?)?;
    let b = scale_hex_channel(parts.next()?)?;
    if expect_channels == 4 {
        let _alpha = scale_hex_channel(parts.next()?)?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some((r, g, b))
}

/// Parse an OSC 10 (foreground), OSC 11 (background), or OSC 4;idx (palette 0..16)
/// color reply, with or without surrounding `ESC ]` and `BEL`/`ST` delimiters.
pub fn parse_osc_color_reply(seq: &str) -> Option<OscColorReply> {
    let body = seq.strip_prefix("\x1b]").unwrap_or(seq);
    let body = body
        .strip_suffix("\x1b\\")
        .or_else(|| body.strip_suffix('\x07'))
        .unwrap_or(body);
    if body.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let mut parts = body.split(';');
    let code = parts.next()?;
    match code {
        "10" => {
            let rgb = parse_osc_rgb_spec(parts.next()?)?;
            if parts.next().is_some() {
                return None;
            }
            Some(OscColorReply::Foreground(rgb))
        }
        "11" => {
            let rgb = parse_osc_rgb_spec(parts.next()?)?;
            if parts.next().is_some() {
                return None;
            }
            Some(OscColorReply::Background(rgb))
        }
        "4" => {
            let idx_str = parts.next()?;
            if idx_str.is_empty() || !idx_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let index: u8 = idx_str.parse().ok()?;
            if index >= 16 {
                return None;
            }
            let rgb = parse_osc_rgb_spec(parts.next()?)?;
            if parts.next().is_some() {
                return None;
            }
            Some(OscColorReply::Palette { index, rgb })
        }
        _ => None,
    }
}

/// Classify an 8-bit RGB terminal background using the standard weighted
/// luminance threshold (`0.299 R + 0.587 G + 0.114 B >= 0.5`).
pub fn classify_background(rgb: (u8, u8, u8)) -> Background {
    let (r, g, b) = rgb;
    let luminance = (0.299 * f64::from(r) + 0.587 * f64::from(g) + 0.114 * f64::from(b)) / 255.0;
    if luminance >= 0.5 {
        Background::Light
    } else {
        Background::Dark
    }
}

/// OSC 133 prompt zone marker kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Osc133Marker {
    /// Start of prompt (`OSC 133 ; A BEL`).
    PromptStart,
    /// Start of command input (`OSC 133 ; B BEL`).
    CommandStart,
    /// Start of command output / execution (`OSC 133 ; C BEL`).
    CommandExec,
}

/// Raw escape bytes for an OSC 133 marker when `enabled` is true; empty otherwise.
pub fn osc133_marker(marker: Osc133Marker, enabled: bool) -> &'static [u8] {
    if !enabled {
        return b"";
    }
    match marker {
        Osc133Marker::PromptStart => b"\x1b]133;A\x07",
        Osc133Marker::CommandStart => b"\x1b]133;B\x07",
        Osc133Marker::CommandExec => b"\x1b]133;C\x07",
    }
}

/// Wrap `label` in an OSC 8 hyperlink sequence pointing to `url` when enabled.
///
/// `url` is validated with [`super::hyperlinks::sanitize_hyperlink_url`] so
/// unsafe schemes (such as `javascript:`), remote `file://` hosts, whitespace,
/// quotes, bidi controls, control bytes, and oversized URLs are rejected.
/// Control characters are stripped from `label`. When `enabled` is false or
/// `url` is rejected, `label` is returned unchanged.
pub fn format_osc8_hyperlink(url: &str, label: &str, enabled: bool) -> String {
    if !enabled {
        return label.to_string();
    }
    let Some(safe_url) = super::hyperlinks::sanitize_hyperlink_url(url) else {
        return label.to_string();
    };
    let safe_label: String = label.chars().filter(|ch| !ch.is_control()).collect();
    format!("\x1b]8;;{safe_url}\x07{safe_label}\x1b]8;;\x07")
}

/// Semantic program status emitted via OSC 7501.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramStatus {
    /// An agent turn or background operation is actively running.
    Working,
    /// User attention is required (pending approval or UI prompt).
    Blocked,
    /// Session is idle without active error alert.
    Done,
    /// Session has a persistent error alert while idle.
    Error,
    /// Clear any previously reported program status on exit or suspend.
    Clear,
}

impl ProgramStatus {
    /// Canonical lowercase status token.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Error => "error",
            Self::Clear => "clear",
        }
    }
}

fn sanitize_osc7501_app_id(app: &str) -> String {
    app.chars()
        .filter(|ch| !ch.is_control() && !ch.is_whitespace() && *ch != ':' && *ch != ';')
        .collect()
}

/// Encode an OSC 7501 program status notification using ST termination and an
/// optional host-supplied `app` identifier.
///
/// Active states encode `state=<state>` (or `state=<state>:app=<id>` when `app`
/// is non-empty after stripping `:`, `;`, whitespace, and control characters).
/// [`ProgramStatus::Clear`] always emits `\x1b]7501;state=clear\x1b\\`.
pub fn encode_osc7501_with_app(status: ProgramStatus, app: Option<&str>) -> Vec<u8> {
    if status == ProgramStatus::Clear {
        return b"\x1b]7501;state=clear\x1b\\".to_vec();
    }
    let sanitized = app.map(sanitize_osc7501_app_id).filter(|s| !s.is_empty());
    match sanitized {
        Some(id) => format!("\x1b]7501;state={}:app={id}\x1b\\", status.as_str()).into_bytes(),
        None => format!("\x1b]7501;state={}\x1b\\", status.as_str()).into_bytes(),
    }
}

/// Encode an app-agnostic OSC 7501 program status notification using ST
/// termination (`\x1b]7501;state=<state>\x1b\\`).
pub fn encode_osc7501(status: ProgramStatus) -> Vec<u8> {
    encode_osc7501_with_app(status, None)
}

/// Derive the current [`ProgramStatus`] from application state.
pub fn program_status_for_state(state: &AppState) -> ProgramStatus {
    if state.is_waiting_for_input()
        || !state.pending.is_empty()
        || state.child_pending_approval_count() > 0
    {
        ProgramStatus::Blocked
    } else if state.activity != Activity::Idle || state.running {
        ProgramStatus::Working
    } else if state.persistent_alert.is_some() {
        ProgramStatus::Error
    } else {
        ProgramStatus::Done
    }
}

/// Returns true if `buffer` contains a primary device attributes (DA1) reply
/// such as `\x1b[?62;1;2;6c`.
pub fn contains_da1_response(buffer: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 3 < buffer.len() {
        if buffer[i] == 0x1b && buffer[i + 1] == b'[' && buffer[i + 2] == b'?' {
            let mut j = i + 3;
            let mut saw_param = false;
            while j < buffer.len() && (buffer[j].is_ascii_digit() || buffer[j] == b';') {
                saw_param = true;
                j += 1;
            }
            if saw_param && j < buffer.len() && buffer[j] == b'c' {
                return true;
            }
            i = j;
            continue;
        }
        i += 1;
    }
    false
}

/// Combined OSC 11 + DA1 probe state after reading a response chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Osc11ProbeOutcome {
    /// Background color decoded successfully from OSC 11 reply.
    Background(crate::theme::Background),
    /// Terminal terminated the probe (DA1 sentinel or malformed OSC terminator).
    Done,
    /// More bytes are still needed before deciding.
    Pending,
}

/// Evaluate bytes received from an `\x1b]11;?\x07\x1b[c` background probe.
pub fn parse_osc11_probe_buffer(buffer: &[u8]) -> Osc11ProbeOutcome {
    let text = String::from_utf8_lossy(buffer);
    if let Some(background) = crate::theme::parse_osc11_background(&text) {
        return Osc11ProbeOutcome::Background(background);
    }
    if let Some(OscColorReply::Background(rgb)) = extract_osc11_reply(&text) {
        return Osc11ProbeOutcome::Background(classify_background(rgb));
    }
    if contains_da1_response(buffer) {
        return Osc11ProbeOutcome::Done;
    }
    if buffer.contains(&0x07) || buffer.windows(2).any(|window| window == b"\x1b\\") {
        return Osc11ProbeOutcome::Done;
    }
    Osc11ProbeOutcome::Pending
}

fn extract_osc11_reply(text: &str) -> Option<OscColorReply> {
    let mut rest = text;
    while let Some(start) = rest.find("\x1b]11;") {
        let candidate = &rest[start..];
        let bel = candidate.find('\x07').map(|idx| idx + 1);
        let st = candidate.find("\x1b\\").map(|idx| idx + 2);
        let end = match (bel, st) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return None,
        };
        if let Some(reply) = parse_osc_color_reply(&candidate[..end]) {
            return Some(reply);
        }
        rest = &candidate[end..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Background;

    #[test]
    fn osc133_markers_are_capability_gated() {
        assert_eq!(osc133_marker(Osc133Marker::PromptStart, false), b"");
        assert_eq!(osc133_marker(Osc133Marker::CommandStart, false), b"");
        assert_eq!(osc133_marker(Osc133Marker::CommandExec, false), b"");
        assert_eq!(
            osc133_marker(Osc133Marker::PromptStart, true),
            b"\x1b]133;A\x07"
        );
        assert_eq!(
            osc133_marker(Osc133Marker::CommandStart, true),
            b"\x1b]133;B\x07"
        );
        assert_eq!(
            osc133_marker(Osc133Marker::CommandExec, true),
            b"\x1b]133;C\x07"
        );
    }

    #[test]
    fn osc8_hyperlink_sanitizes_control_bytes_and_respects_flag() {
        assert_eq!(
            format_osc8_hyperlink("https://example.com", "docs", false),
            "docs"
        );
        assert_eq!(
            format_osc8_hyperlink("https://example.com", "docs", true),
            "\x1b]8;;https://example.com\x07docs\x1b]8;;\x07"
        );
        assert_eq!(
            format_osc8_hyperlink("https://example.com/\x1b[31m\x07ok", "docs", true),
            "docs"
        );
        assert_eq!(
            format_osc8_hyperlink("javascript:alert(1)", "docs", true),
            "docs"
        );
        assert_eq!(
            format_osc8_hyperlink("https://example.com/a b", "docs", true),
            "docs"
        );
        assert_eq!(
            format_osc8_hyperlink("https://example.com/\"x\"", "docs", true),
            "docs"
        );
        assert_eq!(
            format_osc8_hyperlink("https://example.com/\u{202e}x", "docs", true),
            "docs"
        );
        assert_eq!(
            format_osc8_hyperlink(
                "https://example.com",
                "bad\x1b]8;;https://evil.example\x07label\x1b[2J",
                true
            ),
            "\x1b]8;;https://example.com\x07bad]8;;https://evil.examplelabel[2J\x1b]8;;\x07"
        );
        assert_eq!(format_osc8_hyperlink("\x07\x1b", "docs", true), "docs");
    }

    #[test]
    fn osc7501_encoding_matches_expected_sequences() {
        assert_eq!(
            encode_osc7501(ProgramStatus::Working),
            b"\x1b]7501;state=working\x1b\\"
        );
        assert_eq!(
            encode_osc7501(ProgramStatus::Blocked),
            b"\x1b]7501;state=blocked\x1b\\"
        );
        assert_eq!(
            encode_osc7501(ProgramStatus::Done),
            b"\x1b]7501;state=done\x1b\\"
        );
        assert_eq!(
            encode_osc7501(ProgramStatus::Error),
            b"\x1b]7501;state=error\x1b\\"
        );
        assert_eq!(
            encode_osc7501(ProgramStatus::Clear),
            b"\x1b]7501;state=clear\x1b\\"
        );
        assert_eq!(
            encode_osc7501_with_app(ProgramStatus::Working, Some("my-host")),
            b"\x1b]7501;state=working:app=my-host\x1b\\"
        );
        assert_eq!(
            encode_osc7501_with_app(ProgramStatus::Working, Some("my:host;1 \x1b\x07")),
            b"\x1b]7501;state=working:app=myhost1\x1b\\"
        );
        assert_eq!(
            encode_osc7501_with_app(ProgramStatus::Working, Some(":; \x1b")),
            b"\x1b]7501;state=working\x1b\\"
        );
        assert_eq!(
            encode_osc7501_with_app(ProgramStatus::Clear, Some("my-host")),
            b"\x1b]7501;state=clear\x1b\\"
        );
    }

    #[test]
    fn da1_sentinel_exits_osc11_probe_without_blocking() {
        assert!(contains_da1_response(b"\x1b[?62;1;2;6c"));
        assert!(contains_da1_response(b"prefix\x1b[?1;2c"));
        assert!(!contains_da1_response(b"\x1b[?62;1"));
        assert!(!contains_da1_response(b"\x1b[c"));

        assert_eq!(
            parse_osc11_probe_buffer(b"\x1b]11;rgb:ffff/ffff/ffff\x07"),
            Osc11ProbeOutcome::Background(Background::Light)
        );
        assert_eq!(
            parse_osc11_probe_buffer(b"\x1b]11;rgb:1010/1010/1010\x1b\\\x1b[?62;1c"),
            Osc11ProbeOutcome::Background(Background::Dark)
        );
        assert_eq!(
            parse_osc11_probe_buffer(b"\x1b[?62;1;2c"),
            Osc11ProbeOutcome::Done
        );
        assert_eq!(
            parse_osc11_probe_buffer(b"\x1b]11;rgb:ff"),
            Osc11ProbeOutcome::Pending
        );
    }

    #[test]
    fn osc9_4_progress_and_mode_constants() {
        assert_eq!(encode_osc9_4_progress(true), b"\x1b]9;4;3\x07");
        assert_eq!(encode_osc9_4_progress(false), b"\x1b]9;4;0\x07");
        assert_eq!(DEC_2031_ENABLE, b"\x1b[?2031h");
        assert_eq!(DEC_2031_DISABLE, b"\x1b[?2031l");
        assert_eq!(MODIFY_OTHER_KEYS_ENABLE, b"\x1b[>4;2m");
        assert_eq!(MODIFY_OTHER_KEYS_DISABLE, b"\x1b[>4;0m");
    }

    #[test]
    fn osc22_pointer_encoding_supports_ghostty_text_reset() {
        assert_eq!(
            encode_osc22_pointer(PointerShape::Default, false),
            b"\x1b]22;\x07"
        );
        assert_eq!(
            encode_osc22_pointer(PointerShape::Default, true),
            b"\x1b]22;text\x07"
        );
        assert_eq!(
            encode_osc22_pointer(PointerShape::Pointer, false),
            b"\x1b]22;pointer\x07"
        );
        assert_eq!(
            encode_osc22_pointer(PointerShape::ResizeEw, true),
            b"\x1b]22;ew-resize\x07"
        );
    }

    #[test]
    fn parse_osc_rgb_spec_accepts_x11_and_hash_formats() {
        // 1-, 2-, 3-, and 4-digit X11 rgb:
        assert_eq!(parse_osc_rgb_spec("rgb:f/0/8"), Some((0xff, 0x00, 0x88)));
        assert_eq!(parse_osc_rgb_spec("rgb:12/ab/ff"), Some((0x12, 0xab, 0xff)));
        assert_eq!(
            parse_osc_rgb_spec("rgb:fff/000/800"),
            Some((0xff, 0x00, 0x80))
        );
        assert_eq!(
            parse_osc_rgb_spec("rgb:ffff/1010/8080"),
            Some((0xff, 0x10, 0x80))
        );
        // rgba: case-insensitive, alpha validated and ignored
        assert_eq!(
            parse_osc_rgb_spec("RGBA:ff/80/00/ff"),
            Some((0xff, 0x80, 0x00))
        );
        assert_eq!(parse_osc_rgb_spec("rgba:ff/80/00"), None);
        assert_eq!(parse_osc_rgb_spec("rgba:ff/80/00/zz"), None);
        assert_eq!(parse_osc_rgb_spec("rgb:ff/80/00/ff"), None);
        // #rrggbb and #rrrrggggbbbb
        assert_eq!(parse_osc_rgb_spec("#1a2b3c"), Some((0x1a, 0x2b, 0x3c)));
        assert_eq!(
            parse_osc_rgb_spec("#ffff00008080"),
            Some((0xff, 0x00, 0x80))
        );
        // Invalid specs
        assert_eq!(parse_osc_rgb_spec("#fff"), None);
        assert_eq!(parse_osc_rgb_spec("rgb:fffff/0/0"), None);
        assert_eq!(parse_osc_rgb_spec("rgb:00/00"), None);
        assert_eq!(parse_osc_rgb_spec("not-a-color"), None);
    }

    #[test]
    fn parse_osc_color_reply_handles_osc_10_11_and_4() {
        assert_eq!(
            parse_osc_color_reply("\x1b]10;rgb:e2e2/e6e6/ecec\x07"),
            Some(OscColorReply::Foreground((0xe2, 0xe6, 0xec)))
        );
        assert_eq!(
            parse_osc_color_reply("\x1b]11;#12141a\x1b\\"),
            Some(OscColorReply::Background((0x12, 0x14, 0x1a)))
        );
        assert_eq!(
            parse_osc_color_reply("\x1b]4;0;rgb:111/222/333\x1b\\"),
            Some(OscColorReply::Palette {
                index: 0,
                rgb: (0x11, 0x22, 0x33)
            })
        );
        assert_eq!(
            parse_osc_color_reply("4;15;rgb:f/f/f"),
            Some(OscColorReply::Palette {
                index: 15,
                rgb: (0xff, 0xff, 0xff)
            })
        );
        // Out of range palette index, extra fields, and control bytes rejected.
        assert_eq!(parse_osc_color_reply("\x1b]4;16;rgb:ff/ff/ff\x07"), None);
        assert_eq!(
            parse_osc_color_reply("\x1b]10;rgb:ff/ff/ff;extra\x07"),
            None
        );
        assert_eq!(parse_osc_color_reply("\x1b]11;rgb:ff\x07/ff/ff\x07"), None);
        assert_eq!(parse_osc_color_reply("\x1b]99;rgb:ff/ff/ff\x07"), None);
    }

    #[test]
    fn classify_background_matches_luminance_threshold() {
        assert_eq!(classify_background((0, 0, 0)), Background::Dark);
        assert_eq!(classify_background((18, 20, 26)), Background::Dark);
        assert_eq!(classify_background((255, 255, 255)), Background::Light);
        assert_eq!(classify_background((250, 250, 248)), Background::Light);
        // Boundary around 0.5 luminance: pure green (0.587 >= 0.5) vs pure red (0.299 < 0.5).
        assert_eq!(classify_background((0, 255, 0)), Background::Light);
        assert_eq!(classify_background((255, 0, 0)), Background::Dark);
    }

    #[test]
    fn osc11_probe_buffer_accepts_extended_osc_specs() {
        assert_eq!(
            parse_osc11_probe_buffer(b"\x1b]11;#fafafa\x1b\\"),
            Osc11ProbeOutcome::Background(Background::Light)
        );
        assert_eq!(
            parse_osc11_probe_buffer(b"\x1b]11;rgb:1/1/1\x07"),
            Osc11ProbeOutcome::Background(Background::Dark)
        );
    }
}
