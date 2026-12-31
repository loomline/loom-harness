//! Capability-gated OSC terminal protocol helpers.
//!
//! Covers:
//! - OSC 133 (`A`/`B`/`C`) semantic prompt zone markers for inline scrollback.
//! - OSC 8 terminal hyperlinks.
//! - OSC 7501 program status reporting (`working`, `blocked`, `done`, `error`, `clear`).
//! - DA1 (`\x1b[?...c`) sentinel detection paired with OSC 11 background probes.

use crate::app::{Activity, AppState};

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
/// Control characters (including ESC and BEL) are stripped from both `url` and
/// `label` so an untrusted link cannot inject terminal escape sequences. When
/// `enabled` is false or the sanitized URL is empty, `label` is returned
/// unchanged.
pub fn format_osc8_hyperlink(url: &str, label: &str, enabled: bool) -> String {
    if !enabled {
        return label.to_string();
    }
    let safe_url: String = url.chars().filter(|ch| !ch.is_control()).collect();
    if safe_url.is_empty() {
        return label.to_string();
    }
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

/// Encode an OSC 7501 program status notification using ST termination.
///
/// Active states encode `state=<state>:app=loom`; [`ProgramStatus::Clear`]
/// emits `\x1b]7501;state=clear\x1b\\` to clear terminal indicators.
pub fn encode_osc7501(status: ProgramStatus) -> Vec<u8> {
    match status {
        ProgramStatus::Clear => b"\x1b]7501;state=clear\x1b\\".to_vec(),
        other => format!("\x1b]7501;state={}:app=loom\x1b\\", other.as_str()).into_bytes(),
    }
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
    if contains_da1_response(buffer) {
        return Osc11ProbeOutcome::Done;
    }
    if buffer.contains(&0x07) || buffer.windows(2).any(|window| window == b"\x1b\\") {
        return Osc11ProbeOutcome::Done;
    }
    Osc11ProbeOutcome::Pending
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
            "\x1b]8;;https://example.com/[31mok\x07docs\x1b]8;;\x07"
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
            b"\x1b]7501;state=working:app=loom\x1b\\"
        );
        assert_eq!(
            encode_osc7501(ProgramStatus::Blocked),
            b"\x1b]7501;state=blocked:app=loom\x1b\\"
        );
        assert_eq!(
            encode_osc7501(ProgramStatus::Done),
            b"\x1b]7501;state=done:app=loom\x1b\\"
        );
        assert_eq!(
            encode_osc7501(ProgramStatus::Error),
            b"\x1b]7501;state=error:app=loom\x1b\\"
        );
        assert_eq!(
            encode_osc7501(ProgramStatus::Clear),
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
}
