//! Lightweight Unix stdin byte parser and async stream.
//!
//! Parses incremental terminal byte chunks into [`RawTermEvent`] values without
//! relying on crossterm's blocking event reader, handling Kitty CSI-u, xterm
//! `modifyOtherKeys`, SGR mouse, bracketed paste, DEC 2031 color-scheme
//! notifications, OSC 10/11/4 replies, stray DA1/Kitty reply swallowing,
//! WezTerm's double-ESC CSI-u quirk, UTF-8 multibyte text across chunks, and
//! configurable lone-ESC timeout disambiguation.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};

use crate::input::{KeyStroke, MouseAction, MouseButton, MouseInput, TermInput};
use crate::term::osc::{OscColorReply, parse_osc_color_reply};
use crate::theme::Background;

const PASTE_END: &[u8] = b"\x1b[201~";
const MAX_CSI_LEN: usize = 1024;
const MAX_OSC_LEN: usize = 4096;
const MAX_PASTE_BYTES: usize = 4 * 1024 * 1024;
#[cfg(unix)]
const MAX_DRAIN_BYTES: usize = 64 * 1024;

#[cfg(unix)]
#[path = "stdin_buffer_unix.rs"]
mod stdin_buffer_unix;
#[cfg(unix)]
pub use stdin_buffer_unix::UnixStdinStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscardMode {
    /// Discard an oversized CSI parameter/intermediate tail until a final byte
    /// (`0x40..=0x7e`) or abort before a new ESC (`0x1b`).
    Csi,
    /// Discard an oversized OSC payload until BEL (`0x07`) or ST (`ESC \`).
    Osc,
    /// Discard an oversized DCS/APC/PM payload until ST (`ESC \`).
    StString,
}

/// Local lone-ESC disambiguation timeout.
pub const DEFAULT_LOCAL_ESC_TIMEOUT: Duration = Duration::from_millis(10);
/// SSH lone-ESC disambiguation timeout.
pub const DEFAULT_SSH_ESC_TIMEOUT: Duration = Duration::from_millis(100);

/// Event emitted by [`StdinParser`] / [`UnixStdinStream`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawTermEvent {
    /// Normalized terminal input event.
    Input(TermInput),
    /// DEC mode 2031 color-scheme notification (`\x1b[?997;1n` / `\x1b[?997;2n`).
    ColorSchemeChanged(Background),
    /// Parsed OSC 10, OSC 11, or OSC 4 color reply.
    PaletteColor(OscColorReply),
}

/// Resolve the lone-ESC timeout from an environment accessor.
///
/// Honors `LOOM_TUI_ESC_TIMEOUT` (milliseconds) when valid, otherwise returns
/// 100ms under SSH and 10ms locally.
pub fn esc_timeout_from_env(env: &dyn Fn(&str) -> Option<String>) -> Duration {
    if let Some(raw) = env("LOOM_TUI_ESC_TIMEOUT")
        && let Ok(ms) = raw.trim().parse::<u64>()
    {
        return Duration::from_millis(ms.min(5_000));
    }
    let ssh = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|key| env(key).is_some_and(|v| !v.trim().is_empty()));
    if ssh {
        DEFAULT_SSH_ESC_TIMEOUT
    } else {
        DEFAULT_LOCAL_ESC_TIMEOUT
    }
}

/// Resolve the lone-ESC timeout from the current process environment.
pub fn default_esc_timeout() -> Duration {
    esc_timeout_from_env(&|key| std::env::var(key).ok())
}

/// Deterministic incremental terminal input parser.
pub struct StdinParser {
    buffer: Vec<u8>,
    in_paste: bool,
    paste_buf: Vec<u8>,
    discard: Option<DiscardMode>,
    esc_timeout: Duration,
    pending_esc_since: Option<Instant>,
}

impl StdinParser {
    /// Create a parser with the given lone-ESC disambiguation timeout.
    pub fn new(esc_timeout: Duration) -> Self {
        Self {
            buffer: Vec::new(),
            in_paste: false,
            paste_buf: Vec::new(),
            discard: None,
            esc_timeout,
            pending_esc_since: None,
        }
    }

    /// Seed the parser with `replayed_input` preserved from startup probing.
    pub fn seed(&mut self, replayed_input: &[u8], now: Instant) -> Vec<RawTermEvent> {
        if replayed_input.is_empty() {
            return Vec::new();
        }
        self.push(replayed_input, now)
    }

    /// Append a chunk of bytes and return all complete events parsed so far.
    pub fn push(&mut self, bytes: &[u8], now: Instant) -> Vec<RawTermEvent> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        self.drain_buffer(&mut events, now);
        events
    }

    /// Flush a pending lone ESC (or double ESC) once `esc_timeout` has elapsed.
    pub fn flush_expired(&mut self, now: Instant) -> Vec<RawTermEvent> {
        let Some(since) = self.pending_esc_since else {
            return Vec::new();
        };
        if now.saturating_duration_since(since) < self.esc_timeout {
            return Vec::new();
        }
        let mut events = Vec::new();
        if self.buffer == b"\x1b" {
            self.buffer.clear();
            self.pending_esc_since = None;
            events.push(esc_event(KeyModifiers::NONE));
        } else if self.buffer == b"\x1b\x1b" {
            self.buffer.clear();
            self.pending_esc_since = None;
            events.push(esc_event(KeyModifiers::NONE));
            events.push(esc_event(KeyModifiers::NONE));
        } else {
            self.pending_esc_since = None;
            if self.buffer.starts_with(b"\x1bO") && self.buffer.len() == 2 {
                self.buffer.drain(..2);
                events.push(esc_event(KeyModifiers::NONE));
            } else if self.buffer.len() >= 2
                && self.buffer[0] == 0x1b
                && self.buffer[1] >= 0x80
                && is_incomplete_utf8_prefix(&self.buffer[1..])
            {
                self.buffer.clear();
                events.push(esc_event(KeyModifiers::NONE));
            } else {
                self.drain_buffer(&mut events, now);
            }
        }
        events
    }

    /// Flush any pending lone ESC bytes unconditionally (for EOF / shutdown).
    pub fn flush_all(&mut self) -> Vec<RawTermEvent> {
        let mut events = Vec::new();
        if self.discard.is_some() {
            self.buffer.clear();
            self.discard = None;
            self.pending_esc_since = None;
            return events;
        }
        if self.in_paste {
            if !self.buffer.is_empty() {
                let remaining = MAX_PASTE_BYTES.saturating_sub(self.paste_buf.len());
                if remaining > 0 {
                    let take = remaining.min(self.buffer.len());
                    self.paste_buf.extend_from_slice(&self.buffer[..take]);
                }
                self.buffer.clear();
            }
            if !self.paste_buf.is_empty() {
                let text = String::from_utf8_lossy(&self.paste_buf).into_owned();
                self.paste_buf.clear();
                events.push(RawTermEvent::Input(TermInput::Paste(text)));
            }
            self.in_paste = false;
            return events;
        }
        while !self.buffer.is_empty() {
            if self.buffer[0] == 0x1b {
                self.buffer.remove(0);
                events.push(esc_event(KeyModifiers::NONE));
            } else {
                let now = Instant::now();
                let before = self.buffer.len();
                self.drain_buffer(&mut events, now);
                if self.buffer.len() == before {
                    self.buffer.remove(0);
                }
            }
        }
        self.pending_esc_since = None;
        events
    }

    /// Earliest instant at which a pending lone ESC expires.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending_esc_since.map(|since| since + self.esc_timeout)
    }

    /// Whether unread bytes, an active paste, or a discarded string remain buffered.
    pub fn has_pending(&self) -> bool {
        !self.buffer.is_empty() || self.in_paste || self.discard.is_some()
    }

    fn drain_buffer(&mut self, events: &mut Vec<RawTermEvent>, now: Instant) {
        loop {
            if self.in_paste {
                if !self.drain_paste(events) {
                    return;
                }
                continue;
            }
            if let Some(mode) = self.discard {
                if !self.drain_discard(mode) {
                    return;
                }
                continue;
            }

            if self.buffer.is_empty() {
                self.pending_esc_since = None;
                return;
            }

            let first = self.buffer[0];
            if first == 0x1b {
                if !self.drain_escape(events, now) {
                    return;
                }
                continue;
            }

            self.pending_esc_since = None;
            if first >= 0x80 {
                if !self.drain_utf8(events) {
                    return;
                }
                continue;
            }

            self.buffer.remove(0);
            if let Some(key) = decode_ascii_byte(first) {
                events.push(RawTermEvent::Input(TermInput::Key(key)));
            }
        }
    }

    fn append_paste_capped(&mut self, bytes: &[u8]) {
        let remaining = MAX_PASTE_BYTES.saturating_sub(self.paste_buf.len());
        if remaining > 0 {
            let take = remaining.min(bytes.len());
            self.paste_buf.extend_from_slice(&bytes[..take]);
        }
    }

    fn drain_paste(&mut self, events: &mut Vec<RawTermEvent>) -> bool {
        if let Some(pos) = find_subslice(&self.buffer, PASTE_END) {
            let chunk = self.buffer[..pos].to_vec();
            self.buffer.drain(..pos + PASTE_END.len());
            self.append_paste_capped(&chunk);
            let text = String::from_utf8_lossy(&self.paste_buf).into_owned();
            self.paste_buf.clear();
            self.in_paste = false;
            events.push(RawTermEvent::Input(TermInput::Paste(text)));
            return true;
        }
        // Keep up to PASTE_END.len() - 1 trailing bytes in case the end marker
        // is split across read chunks.
        let keep = trailing_prefix_len(&self.buffer, PASTE_END);
        let safe = self.buffer.len().saturating_sub(keep);
        if safe > 0 {
            let remaining = MAX_PASTE_BYTES.saturating_sub(self.paste_buf.len());
            if remaining > 0 {
                let take = remaining.min(safe);
                self.paste_buf.extend_from_slice(&self.buffer[..take]);
            }
            self.buffer.drain(..safe);
        }
        false
    }

    fn drain_escape(&mut self, events: &mut Vec<RawTermEvent>, now: Instant) -> bool {
        if self.buffer.len() == 1 {
            if self.pending_esc_since.is_none() {
                self.pending_esc_since = Some(now);
            }
            return false;
        }

        match self.buffer[1] {
            b'[' => {
                self.pending_esc_since = None;
                self.drain_csi(events)
            }
            b'O' => {
                if self.buffer.len() < 3 {
                    if self.pending_esc_since.is_none() {
                        self.pending_esc_since = Some(now);
                    }
                    return false;
                }
                self.pending_esc_since = None;
                self.drain_ss3(events)
            }
            b']' => {
                self.pending_esc_since = None;
                self.drain_osc(events)
            }
            b'P' | b'_' | b'^' => {
                self.pending_esc_since = None;
                self.drain_st_string()
            }
            0x1b => self.drain_double_esc(events, now),
            _ => {
                let consumed = self.drain_alt_key(events);
                if consumed {
                    self.pending_esc_since = None;
                } else if self.pending_esc_since.is_none() {
                    self.pending_esc_since = Some(now);
                }
                consumed
            }
        }
    }

    fn drain_double_esc(&mut self, events: &mut Vec<RawTermEvent>, now: Instant) -> bool {
        // Wait briefly for a 3rd byte so WezTerm's \x1b\x1b[27;...u quirk can
        // be recognized even when split across read chunks.
        if self.buffer.len() == 2 {
            if self.pending_esc_since.is_none() {
                self.pending_esc_since = Some(now);
            }
            return false;
        }
        self.pending_esc_since = None;
        if self.buffer[2] == b'[' {
            let (params_end, total_len) = match find_csi_bounds(&self.buffer[1..]) {
                CsiScan::Complete {
                    params_end,
                    total_len,
                } => (params_end, total_len),
                CsiScan::Invalid { discard_len } => {
                    self.buffer.drain(..1 + discard_len);
                    return true;
                }
                CsiScan::Incomplete => {
                    if self.buffer.len() > MAX_CSI_LEN {
                        self.buffer.clear();
                        self.discard = Some(DiscardMode::Csi);
                        return false;
                    }
                    return false;
                }
            };
            let params = self.buffer[3..1 + params_end].to_vec();
            let final_byte = self.buffer[1 + params_end];
            self.buffer.drain(..1 + total_len);
            if params == b"200" && final_byte == b'~' {
                self.in_paste = true;
                self.paste_buf.clear();
                return true;
            }
            if let Some(ev) = parse_csi_event(&params, final_byte) {
                // WezTerm emits a spurious leading ESC before \x1b[27;...u.
                let is_wezterm_esc_u =
                    final_byte == b'u' && (params == b"27" || params.starts_with(b"27;"));
                if is_wezterm_esc_u {
                    events.push(ev);
                } else if let RawTermEvent::Input(TermInput::Key(mut key)) = ev {
                    key.modifiers |= KeyModifiers::ALT;
                    events.push(RawTermEvent::Input(TermInput::Key(key)));
                } else {
                    events.push(ev);
                }
            }
            return true;
        }
        // Not a double-ESC CSI; emit the first ESC and reprocess the rest.
        self.buffer.remove(0);
        events.push(esc_event(KeyModifiers::NONE));
        true
    }

    fn drain_csi(&mut self, events: &mut Vec<RawTermEvent>) -> bool {
        let (params_end, total_len) = match find_csi_bounds(&self.buffer) {
            CsiScan::Complete {
                params_end,
                total_len,
            } => (params_end, total_len),
            CsiScan::Invalid { discard_len } => {
                self.buffer.drain(..discard_len);
                return true;
            }
            CsiScan::Incomplete => {
                if self.buffer.len() > MAX_CSI_LEN {
                    self.buffer.clear();
                    self.discard = Some(DiscardMode::Csi);
                    return false;
                }
                return false;
            }
        };
        let params = self.buffer[2..params_end].to_vec();
        let final_byte = self.buffer[params_end];
        self.buffer.drain(..total_len);

        if params == b"200" && final_byte == b'~' {
            self.in_paste = true;
            self.paste_buf.clear();
            return true;
        }
        if let Some(ev) = parse_csi_event(&params, final_byte) {
            events.push(ev);
        }
        true
    }

    fn drain_ss3(&mut self, events: &mut Vec<RawTermEvent>) -> bool {
        if self.buffer.len() < 3 {
            return false;
        }
        let code = self.buffer[2];
        self.buffer.drain(..3);
        let key_code = match code {
            b'A' => KeyCode::Up,
            b'B' => KeyCode::Down,
            b'C' => KeyCode::Right,
            b'D' => KeyCode::Left,
            b'H' => KeyCode::Home,
            b'F' => KeyCode::End,
            b'P' => KeyCode::F(1),
            b'Q' => KeyCode::F(2),
            b'R' => KeyCode::F(3),
            b'S' => KeyCode::F(4),
            b'M' => KeyCode::Enter,
            b'I' => KeyCode::Tab,
            _ => return true,
        };
        events.push(RawTermEvent::Input(TermInput::Key(KeyStroke::new(
            key_code,
            KeyModifiers::NONE,
        ))));
        true
    }

    fn drain_osc(&mut self, events: &mut Vec<RawTermEvent>) -> bool {
        let mut i = 2usize;
        while i < self.buffer.len() {
            if self.buffer[i] == 0x07 {
                let seq = self.buffer.drain(..i + 1).collect::<Vec<_>>();
                if seq.len() <= MAX_OSC_LEN {
                    emit_osc_reply(&seq, events);
                }
                return true;
            }
            if self.buffer[i] == 0x1b {
                if i + 1 < self.buffer.len() {
                    if self.buffer[i + 1] == b'\\' {
                        let seq = self.buffer.drain(..i + 2).collect::<Vec<_>>();
                        if seq.len() <= MAX_OSC_LEN {
                            emit_osc_reply(&seq, events);
                        }
                        return true;
                    }
                    // Aborted OSC before a new ESC sequence.
                    self.buffer.drain(..i);
                    return true;
                }
                if self.buffer.len() > MAX_OSC_LEN {
                    self.buffer.drain(..i);
                    self.discard = Some(DiscardMode::Osc);
                }
                return false;
            }
            i += 1;
        }
        if self.buffer.len() > MAX_OSC_LEN {
            // Enter discard mode instead of stripping the introducer, which
            // would reinterpret the remaining payload bytes as keystrokes.
            self.buffer.clear();
            self.discard = Some(DiscardMode::Osc);
        }
        false
    }

    fn drain_st_string(&mut self) -> bool {
        let mut i = 2usize;
        while i < self.buffer.len() {
            if self.buffer[i] == 0x1b {
                if i + 1 < self.buffer.len() {
                    if self.buffer[i + 1] == b'\\' {
                        self.buffer.drain(..i + 2);
                        return true;
                    }
                    self.buffer.drain(..i);
                    return true;
                }
                if self.buffer.len() > MAX_OSC_LEN {
                    self.buffer.drain(..i);
                    self.discard = Some(DiscardMode::StString);
                }
                return false;
            }
            i += 1;
        }
        if self.buffer.len() > MAX_OSC_LEN {
            self.buffer.clear();
            self.discard = Some(DiscardMode::StString);
        }
        false
    }

    fn drain_discard(&mut self, mode: DiscardMode) -> bool {
        if mode == DiscardMode::Csi {
            let mut i = 0usize;
            while i < self.buffer.len() {
                let b = self.buffer[i];
                if (0x20..=0x3f).contains(&b) {
                    i += 1;
                } else if b == 0x1b {
                    // Abort discarded CSI before the new ESC sequence.
                    self.buffer.drain(..i);
                    self.discard = None;
                    return true;
                } else {
                    self.buffer.drain(..i + 1);
                    self.discard = None;
                    return true;
                }
            }
            self.buffer.clear();
            return false;
        }
        let mut i = 0usize;
        while i < self.buffer.len() {
            if mode == DiscardMode::Osc && self.buffer[i] == 0x07 {
                self.buffer.drain(..i + 1);
                self.discard = None;
                return true;
            }
            if self.buffer[i] == 0x1b {
                if i + 1 < self.buffer.len() {
                    if self.buffer[i + 1] == b'\\' {
                        self.buffer.drain(..i + 2);
                    } else {
                        // Aborted string before a new ESC sequence.
                        self.buffer.drain(..i);
                    }
                    self.discard = None;
                    return true;
                }
                // Keep trailing ESC so a split ST (`ESC` | `\`) completes cleanly.
                self.buffer.drain(..i);
                return false;
            }
            i += 1;
        }
        self.buffer.clear();
        false
    }

    fn drain_alt_key(&mut self, events: &mut Vec<RawTermEvent>) -> bool {
        let b = self.buffer[1];
        if b < 0x80 {
            self.buffer.drain(..2);
            if let Some(mut key) = decode_ascii_byte(b) {
                key.modifiers |= KeyModifiers::ALT;
                events.push(RawTermEvent::Input(TermInput::Key(key)));
            }
            return true;
        }
        let Some((ch, len)) = decode_utf8_char(&self.buffer[1..]) else {
            if is_incomplete_utf8_prefix(&self.buffer[1..]) {
                return false;
            }
            self.buffer.drain(..2);
            return true;
        };
        self.buffer.drain(..1 + len);
        events.push(RawTermEvent::Input(TermInput::Key(KeyStroke::new(
            KeyCode::Char(ch),
            KeyModifiers::ALT,
        ))));
        true
    }

    fn drain_utf8(&mut self, events: &mut Vec<RawTermEvent>) -> bool {
        let Some((ch, len)) = decode_utf8_char(&self.buffer) else {
            if is_incomplete_utf8_prefix(&self.buffer) {
                return false;
            }
            self.buffer.remove(0);
            return true;
        };
        self.buffer.drain(..len);
        events.push(RawTermEvent::Input(TermInput::Key(KeyStroke::char(ch))));
        true
    }
}

fn esc_event(modifiers: KeyModifiers) -> RawTermEvent {
    RawTermEvent::Input(TermInput::Key(KeyStroke::new(KeyCode::Esc, modifiers)))
}

fn emit_osc_reply(bytes: &[u8], events: &mut Vec<RawTermEvent>) {
    if let Ok(text) = std::str::from_utf8(bytes)
        && let Some(reply) = parse_osc_color_reply(text)
    {
        events.push(RawTermEvent::PaletteColor(reply));
    }
}

enum CsiScan {
    Complete { params_end: usize, total_len: usize },
    Incomplete,
    Invalid { discard_len: usize },
}

fn find_csi_bounds(bytes: &[u8]) -> CsiScan {
    let mut i = 2usize;
    while i < bytes.len() {
        let b = bytes[i];
        if (0x20..=0x3f).contains(&b) {
            i += 1;
        } else if (0x40..=0x7e).contains(&b) {
            return CsiScan::Complete {
                params_end: i,
                total_len: i + 1,
            };
        } else if b == 0x1b {
            return CsiScan::Invalid { discard_len: i };
        } else {
            return CsiScan::Invalid { discard_len: i + 1 };
        }
    }
    CsiScan::Incomplete
}

fn parse_csi_event(params: &[u8], final_byte: u8) -> Option<RawTermEvent> {
    let params_str = std::str::from_utf8(params).ok()?;

    // Focus reporting.
    if params_str.is_empty() && final_byte == b'I' {
        return Some(RawTermEvent::Input(TermInput::FocusGained));
    }
    if params_str.is_empty() && final_byte == b'O' {
        return Some(RawTermEvent::Input(TermInput::FocusLost));
    }

    // Private DEC sequences: color-scheme notifications, stray DA1/Kitty replies.
    if params_str.starts_with('?') {
        if final_byte == b'n' {
            return match params_str {
                "?997;1" => Some(RawTermEvent::ColorSchemeChanged(Background::Dark)),
                "?997;2" => Some(RawTermEvent::ColorSchemeChanged(Background::Light)),
                _ => None,
            };
        }
        // Swallow stray DA1 (\x1b[?...c), Kitty query (\x1b[?...u), etc.
        return None;
    }

    // SGR mouse (\x1b[<btn;x;yM or m).
    if let Some(rest) = params_str.strip_prefix('<')
        && (final_byte == b'M' || final_byte == b'm')
    {
        return parse_sgr_mouse(rest, final_byte == b'M').map(RawTermEvent::Input);
    }

    // Kitty CSI-u (\x1b[code[:shifted[:base]][;mod[:event]]u).
    if final_byte == b'u' {
        return parse_kitty_csi_u(params_str).map(|k| RawTermEvent::Input(TermInput::Key(k)));
    }

    // xterm modifyOtherKeys (\x1b[27;mod;code~).
    if final_byte == b'~' && params_str.starts_with("27;") {
        return parse_modify_other_keys(params_str).map(|k| RawTermEvent::Input(TermInput::Key(k)));
    }

    // Cursor position reports (row;colR) are swallowed rather than mapped to F3.
    if final_byte == b'R' && params_str.contains(';') {
        return None;
    }

    parse_standard_csi_key(params_str, final_byte).map(|k| RawTermEvent::Input(TermInput::Key(k)))
}

fn parse_sgr_mouse(params: &str, pressed: bool) -> Option<TermInput> {
    let mut parts = params.split(';');
    let btn: u16 = parts.next()?.parse().ok()?;
    let x: u16 = parts.next()?.parse().ok()?;
    let y: u16 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }

    let mut modifiers = KeyModifiers::NONE;
    if btn & 4 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if btn & 8 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if btn & 16 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }

    let is_motion = btn & 32 != 0;
    let is_wheel = btn & 64 != 0;
    let code = btn & 3;

    let action = if is_wheel {
        if !pressed {
            return None;
        }
        match code {
            0 => MouseAction::ScrollUp,
            1 => MouseAction::ScrollDown,
            2 => MouseAction::ScrollLeft,
            3 => MouseAction::ScrollRight,
            _ => return None,
        }
    } else if is_motion {
        let button = match code {
            0 => MouseButton::Left,
            1 => MouseButton::Middle,
            2 => MouseButton::Right,
            // Drop hover motion to match input.rs::convert_mouse_kind.
            _ => return None,
        };
        MouseAction::Drag(button)
    } else {
        let button = match code {
            0 => MouseButton::Left,
            1 => MouseButton::Middle,
            2 => MouseButton::Right,
            _ => return None,
        };
        if pressed {
            MouseAction::Down(button)
        } else {
            MouseAction::Up(button)
        }
    };

    Some(TermInput::Mouse(MouseInput {
        action,
        column: x.saturating_sub(1),
        row: y.saturating_sub(1),
        modifiers,
    }))
}

fn parse_kitty_csi_u(params: &str) -> Option<KeyStroke> {
    let mut parts = params.split(';');
    let key_part = parts.next()?;
    let mod_part = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let code: u32 = key_part.split(':').next()?.parse().ok()?;
    let (modifiers, is_release) = parse_mod_and_event(mod_part)?;
    if is_release {
        return None;
    }
    normalize_key_code(code, modifiers)
}

fn parse_modify_other_keys(params: &str) -> Option<KeyStroke> {
    let mut parts = params.split(';');
    let prefix = parts.next()?;
    if prefix != "27" {
        return None;
    }
    let mod_val: u16 = parts.next()?.parse().ok()?;
    let code: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let modifiers = decode_xterm_modifiers(mod_val);
    normalize_key_code(code, modifiers)
}

fn parse_standard_csi_key(params: &str, final_byte: u8) -> Option<KeyStroke> {
    let mut parts = params.split(';');
    let first = parts.next().unwrap_or("");
    let mod_part = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let (mut modifiers, is_release) = parse_mod_and_event(mod_part)?;
    if is_release {
        return None;
    }
    let key_num = first.split(':').next().unwrap_or("");
    let code = match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'Z' => {
            modifiers.remove(KeyModifiers::SHIFT);
            KeyCode::BackTab
        }
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => KeyCode::F(3),
        b'S' => KeyCode::F(4),
        b'~' => match key_num.parse::<u16>().ok()? {
            1 | 7 => KeyCode::Home,
            2 => KeyCode::Insert,
            3 => KeyCode::Delete,
            4 | 8 => KeyCode::End,
            5 => KeyCode::PageUp,
            6 => KeyCode::PageDown,
            11 => KeyCode::F(1),
            12 => KeyCode::F(2),
            13 => KeyCode::F(3),
            14 => KeyCode::F(4),
            15 => KeyCode::F(5),
            17 => KeyCode::F(6),
            18 => KeyCode::F(7),
            19 => KeyCode::F(8),
            20 => KeyCode::F(9),
            21 => KeyCode::F(10),
            23 => KeyCode::F(11),
            24 => KeyCode::F(12),
            _ => return None,
        },
        _ => return None,
    };
    Some(KeyStroke::new(code, modifiers))
}

fn parse_mod_and_event(mod_part: Option<&str>) -> Option<(KeyModifiers, bool)> {
    let Some(part) = mod_part else {
        return Some((KeyModifiers::NONE, false));
    };
    let mut sub = part.split(':');
    let mod_str = sub.next().unwrap_or("");
    let mod_val = if mod_str.is_empty() {
        1
    } else {
        mod_str.parse::<u16>().ok()?
    };
    let event_kind = match sub.next() {
        Some(ev) if !ev.is_empty() => ev.parse::<u16>().ok()?,
        _ => 1,
    };
    // Event kind 3 is key release in the Kitty keyboard protocol.
    Some((decode_xterm_modifiers(mod_val), event_kind == 3))
}

fn decode_xterm_modifiers(mod_val: u16) -> KeyModifiers {
    let bits = mod_val.saturating_sub(1);
    let mut modifiers = KeyModifiers::NONE;
    if bits & 1 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if bits & 2 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if bits & 4 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    if bits & 8 != 0 {
        modifiers |= KeyModifiers::SUPER;
    }
    if bits & 16 != 0 {
        modifiers |= KeyModifiers::HYPER;
    }
    if bits & 32 != 0 {
        modifiers |= KeyModifiers::META;
    }
    modifiers
}

fn normalize_key_code(code: u32, mut modifiers: KeyModifiers) -> Option<KeyStroke> {
    let key_code = match code {
        9 => {
            if modifiers.contains(KeyModifiers::SHIFT) {
                modifiers.remove(KeyModifiers::SHIFT);
                KeyCode::BackTab
            } else {
                KeyCode::Tab
            }
        }
        13 => KeyCode::Enter,
        27 => KeyCode::Esc,
        8 | 127 => KeyCode::Backspace,
        57364..=57375 => KeyCode::F((code - 57363) as u8),
        57376..=57387 => KeyCode::F((code - 57363) as u8),
        57414 => KeyCode::Enter,
        57417 => KeyCode::Left,
        57418 => KeyCode::Right,
        57419 => KeyCode::Up,
        57420 => KeyCode::Down,
        57421 => KeyCode::PageUp,
        57422 => KeyCode::PageDown,
        57423 => KeyCode::Home,
        57424 => KeyCode::End,
        57425 => KeyCode::Insert,
        57426 => KeyCode::Delete,
        c => {
            let mut ch = char::from_u32(c)?;
            if modifiers.contains(KeyModifiers::CONTROL) && ch.is_ascii_uppercase() {
                ch = ch.to_ascii_lowercase();
            }
            KeyCode::Char(ch)
        }
    };
    Some(KeyStroke::new(key_code, modifiers))
}

fn decode_ascii_byte(byte: u8) -> Option<KeyStroke> {
    match byte {
        0x0d | 0x0a => Some(KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE)),
        0x09 => Some(KeyStroke::new(KeyCode::Tab, KeyModifiers::NONE)),
        0x7f | 0x08 => Some(KeyStroke::new(KeyCode::Backspace, KeyModifiers::NONE)),
        0x00 => Some(KeyStroke::ctrl(' ')),
        0x01..=0x1a => {
            let ch = (byte - 1 + b'a') as char;
            Some(KeyStroke::ctrl(ch))
        }
        0x1c..=0x1f => {
            let ch = (byte + 0x40) as char;
            Some(KeyStroke::ctrl(ch))
        }
        0x20..=0x7e => Some(KeyStroke::char(byte as char)),
        _ => None,
    }
}

fn decode_utf8_char(bytes: &[u8]) -> Option<(char, usize)> {
    let first = *bytes.first()?;
    let expected = match first {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return None,
    };
    if bytes.len() < expected {
        return None;
    }
    let text = std::str::from_utf8(&bytes[..expected]).ok()?;
    let ch = text.chars().next()?;
    Some((ch, ch.len_utf8()))
}

fn is_incomplete_utf8_prefix(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() >= 4 {
        return false;
    }
    match std::str::from_utf8(bytes) {
        Err(err) => err.valid_up_to() == 0 && err.error_len().is_none(),
        Ok(_) => false,
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn trailing_prefix_len(haystack: &[u8], needle: &[u8]) -> usize {
    let max = (needle.len().saturating_sub(1)).min(haystack.len());
    for len in (1..=max).rev() {
        if haystack[haystack.len() - len..] == needle[..len] {
            return len;
        }
    }
    0
}

#[cfg(test)]
#[path = "stdin_buffer_tests.rs"]
mod tests;
