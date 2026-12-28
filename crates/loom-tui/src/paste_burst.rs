//! Deterministic unbracketed paste-burst detection state machine.
//!
//! Some terminals strip bracketed-paste markers (`\x1b[200~` .. `\x1b[201~`).
//! [`PasteBurst`] buffers rapid plain-character sequences arriving faster than
//! [`PASTE_BURST_CHAR_INTERVAL`] without OS threads. Once at least
//! [`PASTE_BURST_MIN_CHARS`] printable characters arrive rapidly, subsequent
//! rapid `Enter` and `Tab` keys are buffered as literal newlines/tabs rather
//! than triggering accidental submit or completion. The caller flushes the
//! buffer on [`PASTE_BURST_FLUSH_TIMEOUT`] ticks or when a non-burst key
//! arrives.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};

use crate::input::KeyStroke;

/// Maximum inter-key interval still classified as part of a paste burst.
pub const PASTE_BURST_CHAR_INTERVAL: Duration = Duration::from_millis(15);
/// Minimum rapid printable characters required to classify a sequence as a paste burst.
pub const PASTE_BURST_MIN_CHARS: usize = 3;
/// Idle timeout after which buffered keys are flushed.
pub const PASTE_BURST_FLUSH_TIMEOUT: Duration = Duration::from_millis(30);

/// Decision produced by [`PasteBurst`] for a key event or timer tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteBurstAction {
    /// Handle this single key immediately through normal dispatch.
    PassThrough(KeyStroke),
    /// Event was buffered; wait for more input or a flush tick.
    Buffered,
    /// A confirmed burst ended; pass this string to paste handling.
    FlushPaste(String),
    /// Buffered keys stayed below the burst threshold; replay them normally.
    FlushKeys(Vec<KeyStroke>),
    /// Flush the confirmed burst, then handle the trailing key normally.
    FlushPasteThenKey(String, KeyStroke),
    /// Replay buffered non-burst keys, then handle the trailing key normally.
    FlushKeysThenKey(Vec<KeyStroke>, KeyStroke),
}

/// Pure, single-threaded paste-burst detector driven by explicit timestamps.
#[derive(Debug, Clone, Default)]
pub struct PasteBurst {
    pending_keys: Vec<KeyStroke>,
    buffered_text: String,
    printable_count: usize,
    burst_active: bool,
    /// Trailing Enter on a single-line burst; held briefly so a multi-line
    /// paste converts it to `\n`, while single-line rapid typing (`hello<CR>`)
    /// still submits on flush.
    trailing_enter: Option<KeyStroke>,
    last_key_at: Option<Instant>,
}

impl PasteBurst {
    /// Create an idle paste-burst detector.
    pub fn new() -> Self {
        Self::default()
    }

    /// True while one or more key strokes are held in the buffer.
    pub fn is_buffering(&self) -> bool {
        !self.pending_keys.is_empty()
    }

    /// True once the buffered sequence crossed [`PASTE_BURST_MIN_CHARS`] at
    /// burst speed.
    pub fn is_active_burst(&self) -> bool {
        self.burst_active
    }

    /// Next instant at which [`Self::on_tick`] will flush buffered input.
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.pending_keys.is_empty() {
            return None;
        }
        self.last_key_at
            .map(|at| at.checked_add(PASTE_BURST_FLUSH_TIMEOUT).unwrap_or(at))
    }

    /// Feed one key event captured at `now`.
    pub fn on_key(&mut self, key: KeyStroke, now: Instant) -> PasteBurstAction {
        let Some(ch) = burst_char(key) else {
            return self.break_with_key(key);
        };

        let is_whitespace_terminator = matches!(ch, '\n' | '\t');
        if self.pending_keys.is_empty() {
            // Never delay lone Enter or Tab so empty-prompt submit and completion
            // stay instantaneous.
            if is_whitespace_terminator {
                return PasteBurstAction::PassThrough(key);
            }
            self.pending_keys.push(key);
            self.buffered_text.push(ch);
            self.printable_count = 1;
            self.burst_active = false;
            self.last_key_at = Some(now);
            return PasteBurstAction::Buffered;
        }

        let elapsed = self
            .last_key_at
            .map(|at| now.saturating_duration_since(at))
            .unwrap_or(PASTE_BURST_CHAR_INTERVAL);
        if elapsed >= PASTE_BURST_CHAR_INTERVAL {
            return self.break_with_key(key);
        }

        // Fast human typing like `ok<Enter>` stays below the threshold; let
        // Enter/Tab execute normally instead of turning into a newline/tab.
        if is_whitespace_terminator && !self.burst_active {
            return self.break_with_key(key);
        }

        if let Some(pending_enter) = self.trailing_enter.take() {
            // More burst input arrived after Enter: treat it as a multi-line paste.
            self.pending_keys.push(pending_enter);
            self.buffered_text.push('\n');
        }

        if ch == '\n' && !self.buffered_text.contains('\n') {
            self.trailing_enter = Some(key);
            self.last_key_at = Some(now);
            return PasteBurstAction::Buffered;
        }

        self.pending_keys.push(key);
        self.buffered_text.push(ch);
        if !is_whitespace_terminator {
            self.printable_count += 1;
            if self.printable_count >= PASTE_BURST_MIN_CHARS {
                self.burst_active = true;
            }
        }
        self.last_key_at = Some(now);
        PasteBurstAction::Buffered
    }

    /// Flush buffered input once [`PASTE_BURST_FLUSH_TIMEOUT`] has elapsed.
    pub fn on_tick(&mut self, now: Instant) -> Option<PasteBurstAction> {
        if self.pending_keys.is_empty() {
            return None;
        }
        let elapsed = self
            .last_key_at
            .map(|at| now.saturating_duration_since(at))
            .unwrap_or(PASTE_BURST_FLUSH_TIMEOUT);
        if elapsed < PASTE_BURST_FLUSH_TIMEOUT {
            return None;
        }
        self.flush()
    }

    /// Drain whatever is buffered immediately, preserving paste vs key semantics.
    pub fn flush(&mut self) -> Option<PasteBurstAction> {
        if self.pending_keys.is_empty() {
            return None;
        }
        let was_burst = self.burst_active;
        let trailing_enter = self.trailing_enter.take();
        let text = std::mem::take(&mut self.buffered_text);
        let keys = std::mem::take(&mut self.pending_keys);
        self.printable_count = 0;
        self.burst_active = false;
        self.last_key_at = None;
        if was_burst {
            if let Some(enter_key) = trailing_enter {
                Some(PasteBurstAction::FlushPasteThenKey(text, enter_key))
            } else {
                Some(PasteBurstAction::FlushPaste(text))
            }
        } else {
            Some(PasteBurstAction::FlushKeys(keys))
        }
    }

    fn break_with_key(&mut self, key: KeyStroke) -> PasteBurstAction {
        if self.pending_keys.is_empty() {
            return PasteBurstAction::PassThrough(key);
        }
        if let Some(pending_enter) = self.trailing_enter.take() {
            self.pending_keys.push(pending_enter);
            self.buffered_text.push('\n');
        }
        let was_burst = self.burst_active;
        let text = std::mem::take(&mut self.buffered_text);
        let keys = std::mem::take(&mut self.pending_keys);
        self.printable_count = 0;
        self.burst_active = false;
        self.last_key_at = None;
        if was_burst {
            PasteBurstAction::FlushPasteThenKey(text, key)
        } else {
            PasteBurstAction::FlushKeysThenKey(keys, key)
        }
    }
}

fn burst_char(key: KeyStroke) -> Option<char> {
    let has_chord = key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
    if has_chord {
        return None;
    }
    match key.code {
        KeyCode::Char(ch) if !ch.is_control() => Some(ch),
        KeyCode::Enter => Some('\n'),
        KeyCode::Tab => Some('\t'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(c: char) -> KeyStroke {
        KeyStroke::char(c)
    }

    fn enter() -> KeyStroke {
        KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE)
    }

    fn tab() -> KeyStroke {
        KeyStroke::new(KeyCode::Tab, KeyModifiers::NONE)
    }

    #[test]
    fn rapid_multiline_input_buffers_enter_and_tab_as_paste() {
        let mut burst = PasteBurst::new();
        let t0 = Instant::now();
        let inputs = [
            (ch('f'), 0),
            (ch('o'), 2),
            (ch('o'), 4),
            (enter(), 6),
            (ch('b'), 8),
            (tab(), 10),
            (ch('r'), 12),
        ];
        for (key, ms) in inputs {
            let action = burst.on_key(key, t0 + Duration::from_millis(ms));
            assert_eq!(action, PasteBurstAction::Buffered);
        }
        assert!(burst.is_active_burst());
        assert_eq!(burst.on_tick(t0 + Duration::from_millis(41)), None);
        assert_eq!(
            burst.on_tick(t0 + Duration::from_millis(42)),
            Some(PasteBurstAction::FlushPaste("foo\nb\tr".to_string()))
        );
        assert!(!burst.is_buffering());
        assert!(!burst.is_active_burst());
    }

    #[test]
    fn lone_enter_and_short_fast_typing_submit_without_becoming_paste() {
        let mut burst = PasteBurst::new();
        let t0 = Instant::now();
        assert_eq!(
            burst.on_key(enter(), t0),
            PasteBurstAction::PassThrough(enter())
        );
        assert_eq!(burst.on_key(ch('o'), t0), PasteBurstAction::Buffered);
        assert_eq!(
            burst.on_key(ch('k'), t0 + Duration::from_millis(5)),
            PasteBurstAction::Buffered
        );
        assert_eq!(
            burst.on_key(enter(), t0 + Duration::from_millis(10)),
            PasteBurstAction::FlushKeysThenKey(vec![ch('o'), ch('k')], enter())
        );
        assert!(!burst.is_buffering());
    }

    #[test]
    fn slow_typing_flushes_keys_individually_below_threshold() {
        let mut burst = PasteBurst::new();
        let t0 = Instant::now();
        assert_eq!(burst.on_key(ch('a'), t0), PasteBurstAction::Buffered);
        assert_eq!(
            burst.on_key(ch('b'), t0 + PASTE_BURST_CHAR_INTERVAL),
            PasteBurstAction::FlushKeysThenKey(vec![ch('a')], ch('b'))
        );
        assert_eq!(
            burst.on_key(ch('c'), t0 + PASTE_BURST_CHAR_INTERVAL),
            PasteBurstAction::Buffered
        );
        assert_eq!(
            burst.on_tick(t0 + PASTE_BURST_CHAR_INTERVAL + PASTE_BURST_FLUSH_TIMEOUT),
            Some(PasteBurstAction::FlushKeys(vec![ch('c')]))
        );
    }

    #[test]
    fn non_burst_key_flushes_active_paste_before_key() {
        let mut burst = PasteBurst::new();
        let t0 = Instant::now();
        assert_eq!(burst.on_key(ch('x'), t0), PasteBurstAction::Buffered);
        assert_eq!(
            burst.on_key(ch('y'), t0 + Duration::from_millis(3)),
            PasteBurstAction::Buffered
        );
        assert_eq!(
            burst.on_key(ch('z'), t0 + Duration::from_millis(6)),
            PasteBurstAction::Buffered
        );
        let esc = KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(
            burst.on_key(esc, t0 + Duration::from_millis(9)),
            PasteBurstAction::FlushPasteThenKey("xyz".to_string(), esc)
        );
    }

    #[test]
    fn single_line_rapid_unicode_with_trailing_enter_submits_instead_of_newline() {
        let mut burst = PasteBurst::new();
        let t0 = Instant::now();
        assert_eq!(burst.on_key(ch('你'), t0), PasteBurstAction::Buffered);
        assert_eq!(
            burst.on_key(ch('好'), t0 + Duration::from_millis(2)),
            PasteBurstAction::Buffered
        );
        assert_eq!(
            burst.on_key(ch('!'), t0 + Duration::from_millis(4)),
            PasteBurstAction::Buffered
        );
        assert_eq!(
            burst.on_key(enter(), t0 + Duration::from_millis(6)),
            PasteBurstAction::Buffered
        );
        assert_eq!(
            burst.on_tick(t0 + Duration::from_millis(40)),
            Some(PasteBurstAction::FlushPasteThenKey(
                "你好!".to_string(),
                enter()
            ))
        );
    }
}
