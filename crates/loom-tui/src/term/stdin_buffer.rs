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
const MAX_DRAIN_BYTES: usize = 64 * 1024;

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
            self.drain_buffer(&mut events, now);
        }
        events
    }

    /// Flush any pending lone ESC bytes unconditionally (for EOF / shutdown).
    pub fn flush_all(&mut self) -> Vec<RawTermEvent> {
        let mut events = Vec::new();
        if self.in_paste {
            if !self.buffer.is_empty() {
                self.paste_buf.extend_from_slice(&self.buffer);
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

    /// Whether unread bytes or an active paste remain buffered.
    pub fn has_pending(&self) -> bool {
        !self.buffer.is_empty() || self.in_paste
    }

    fn drain_buffer(&mut self, events: &mut Vec<RawTermEvent>, now: Instant) {
        loop {
            if self.in_paste {
                if !self.drain_paste(events) {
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

    fn drain_paste(&mut self, events: &mut Vec<RawTermEvent>) -> bool {
        if let Some(pos) = find_subslice(&self.buffer, PASTE_END) {
            self.paste_buf.extend_from_slice(&self.buffer[..pos]);
            self.buffer.drain(..pos + PASTE_END.len());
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
            self.paste_buf.extend_from_slice(&self.buffer[..safe]);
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
                self.pending_esc_since = None;
                self.drain_alt_key(events)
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
            let Some((params_end, total_len)) = find_csi_bounds(&self.buffer[1..]) else {
                if self.buffer.len() > MAX_CSI_LEN {
                    self.buffer.remove(0);
                    events.push(esc_event(KeyModifiers::NONE));
                    return true;
                }
                return false;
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
        let Some((params_end, total_len)) = find_csi_bounds(&self.buffer) else {
            if self.buffer.len() > MAX_CSI_LEN {
                self.buffer.remove(0);
                events.push(esc_event(KeyModifiers::NONE));
                return true;
            }
            return false;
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
                emit_osc_reply(&seq, events);
                return true;
            }
            if self.buffer[i] == 0x1b {
                if i + 1 < self.buffer.len() {
                    if self.buffer[i + 1] == b'\\' {
                        let seq = self.buffer.drain(..i + 2).collect::<Vec<_>>();
                        emit_osc_reply(&seq, events);
                        return true;
                    }
                    // Aborted OSC before a new ESC sequence.
                    self.buffer.drain(..i);
                    return true;
                }
                return false;
            }
            i += 1;
        }
        if self.buffer.len() > MAX_OSC_LEN {
            self.buffer.drain(..2);
            return true;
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
                return false;
            }
            i += 1;
        }
        if self.buffer.len() > MAX_OSC_LEN {
            self.buffer.drain(..2);
            return true;
        }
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

fn find_csi_bounds(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut i = 2usize;
    while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
        i += 1;
    }
    if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
        Some((i, i + 1))
    } else {
        None
    }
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

#[cfg(unix)]
struct OwnedFd(i32);

#[cfg(unix)]
impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

#[cfg(unix)]
fn set_cloexec_nonblock(fd: i32) {
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD, 0);
        if fd_flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
        let fl_flags = libc::fcntl(fd, libc::F_GETFL, 0);
        if fl_flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK);
        }
    }
}

/// Async Unix stdin reader backed by a dedicated `poll()` thread and
/// [`StdinParser`].
///
/// Uses a duplicated stdin descriptor and a self-pipe wake handle rather than
/// `tokio::io::unix::AsyncFd` so it works reliably on macOS/BSD ttys and
/// requires no `tokio/net` feature.
#[cfg(unix)]
pub struct UnixStdinStream {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    drain_fd: Option<OwnedFd>,
    wake_tx: Option<OwnedFd>,
    reader: Option<std::thread::JoinHandle<()>>,
    parser: StdinParser,
    pending: std::collections::VecDeque<RawTermEvent>,
    eof: bool,
}

#[cfg(unix)]
impl UnixStdinStream {
    /// Open a duplicated stdin reader thread and seed any startup type-ahead.
    pub fn new(esc_timeout: Duration, replayed_input: &[u8]) -> std::io::Result<Self> {
        let thread_fd = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 0) };
        if thread_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let thread_fd = OwnedFd(thread_fd);

        let drain_fd = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 0) };
        if drain_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let drain_fd = OwnedFd(drain_fd);

        let mut pipe_fds = [0i32; 2];
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        set_cloexec_nonblock(pipe_fds[0]);
        set_cloexec_nonblock(pipe_fds[1]);
        let wake_rx = OwnedFd(pipe_fds[0]);
        let wake_tx = OwnedFd(pipe_fds[1]);

        let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(64);
        let reader = std::thread::Builder::new()
            .name("loom-stdin".into())
            .spawn(move || stdin_reader_loop(thread_fd, wake_rx, tx))?;

        let mut parser = StdinParser::new(esc_timeout);
        let pending = parser.seed(replayed_input, Instant::now()).into();
        Ok(Self {
            rx,
            drain_fd: Some(drain_fd),
            wake_tx: Some(wake_tx),
            reader: Some(reader),
            parser,
            pending,
            eof: false,
        })
    }

    /// Receive the next parsed terminal event, or `None` on EOF.
    pub async fn next_event(&mut self) -> std::io::Result<Option<RawTermEvent>> {
        loop {
            if let Some(ev) = self.pending.pop_front() {
                return Ok(Some(ev));
            }
            if self.eof {
                let flushed = self.parser.flush_all();
                if flushed.is_empty() {
                    return Ok(None);
                }
                self.pending.extend(flushed);
                continue;
            }
            let received = if let Some(deadline) = self.parser.next_deadline() {
                let sleep_target = tokio::time::Instant::from_std(deadline);
                tokio::select! {
                    _ = tokio::time::sleep_until(sleep_target) => {
                        let flushed = self.parser.flush_expired(Instant::now());
                        self.pending.extend(flushed);
                        continue;
                    }
                    msg = self.rx.recv() => msg,
                }
            } else {
                self.rx.recv().await
            };
            match received {
                Some(Ok(bytes)) if bytes.is_empty() => self.eof = true,
                Some(Ok(bytes)) => {
                    let parsed = self.parser.push(&bytes, Instant::now());
                    self.pending.extend(parsed);
                }
                Some(Err(err)) => return Err(err),
                None => self.eof = true,
            }
        }
    }

    /// Stop the reader thread and briefly drain unread bytes on stdin so
    /// trailing terminal replies do not leak into the parent shell prompt.
    pub fn drain_input(&mut self, duration: Duration) {
        self.stop_reader();
        if duration.is_zero() {
            return;
        }
        let Some(fd) = self.drain_fd.as_ref().map(|f| f.0) else {
            return;
        };
        let orig_flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
        if orig_flags >= 0 {
            unsafe {
                libc::fcntl(fd, libc::F_SETFL, orig_flags | libc::O_NONBLOCK);
            }
        }
        struct FlagsGuard {
            fd: i32,
            orig_flags: i32,
        }
        impl Drop for FlagsGuard {
            fn drop(&mut self) {
                if self.orig_flags >= 0 {
                    unsafe {
                        libc::fcntl(self.fd, libc::F_SETFL, self.orig_flags);
                    }
                }
            }
        }
        let _guard = FlagsGuard { fd, orig_flags };

        let deadline = Instant::now() + duration;
        let mut buf = [0u8; 4096];
        let mut total = 0usize;
        while total < MAX_DRAIN_BYTES {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
            if ready <= 0 || pfd.revents & libc::POLLIN == 0 {
                break;
            }
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            if n <= 0 {
                break;
            }
            total += n as usize;
        }
    }

    fn stop_reader(&mut self) {
        if let Some(wake) = self.wake_tx.take() {
            let byte = [1u8; 1];
            unsafe {
                libc::write(wake.0, byte.as_ptr().cast::<libc::c_void>(), 1);
            }
        }
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
impl Drop for UnixStdinStream {
    fn drop(&mut self) {
        self.stop_reader();
    }
}

#[cfg(unix)]
fn stdin_reader_loop(
    stdin_fd: OwnedFd,
    wake_rx: OwnedFd,
    tx: tokio::sync::mpsc::Sender<std::io::Result<Vec<u8>>>,
) {
    let mut buf = [0u8; 4096];
    loop {
        let mut pfds = [
            libc::pollfd {
                fd: stdin_fd.0,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_rx.0,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            let _ = tx.blocking_send(Err(err));
            return;
        }
        if pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            return;
        }
        if pfds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let n = unsafe {
                libc::read(
                    stdin_fd.0,
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n > 0 {
                if tx.blocking_send(Ok(buf[..n as usize].to_vec())).is_err() {
                    return;
                }
            } else if n == 0 {
                let _ = tx.blocking_send(Ok(Vec::new()));
                return;
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted
                    || err.kind() == std::io::ErrorKind::WouldBlock
                {
                    continue;
                }
                let _ = tx.blocking_send(Err(err));
                return;
            }
        } else if pfds[0].revents & libc::POLLERR != 0 {
            let _ = tx.blocking_send(Ok(Vec::new()));
            return;
        }
    }
}

#[cfg(test)]
#[path = "stdin_buffer_tests.rs"]
mod tests;
