//! Adaptive streaming reveal buffer for smooth typewriter-style output.
//!
//! Incoming `TextDelta` and `ThinkingDelta` chunks can arrive in bursts from
//! upstream providers or proxies. In [`StreamingRevealMode::Smooth`], prose is
//! released in small word/character chunks per frame tick while pipe tables and
//! fenced code blocks are held back until newline-complete to avoid flicker.
//! When backlog or wait time exceeds catch-up thresholds, the buffer drains
//! immediately so display lag never accumulates.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::PartKind;

/// Characters released per tick in smooth prose mode.
const SMOOTH_CHARS_PER_TICK: usize = 8;
/// Backlog character threshold that triggers a full catch-up flush.
const CATCH_UP_CHARS: usize = 240;
/// Oldest queued chunk age that triggers a full catch-up flush.
const CATCH_UP_AGE: Duration = Duration::from_millis(120);

/// Controls whether streaming text deltas animate smoothly or render at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamingRevealMode {
    /// Release prose smoothly and hold back incomplete fences/tables.
    Smooth,
    /// Apply incoming deltas immediately with no buffering.
    #[default]
    Instant,
}

impl StreamingRevealMode {
    /// Parse a mode name case-insensitively.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "smooth" => Some(Self::Smooth),
            "instant" => Some(Self::Instant),
            _ => None,
        }
    }

    /// Canonical lowercase name for status hints and configuration.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Smooth => "smooth",
            Self::Instant => "instant",
        }
    }
}

/// One queued streaming chunk belonging to a message content block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RevealChunk {
    pub message_id: String,
    pub index: usize,
    pub kind: PartKind,
    pub text: String,
}

#[derive(Debug)]
struct PendingItem {
    message_id: String,
    index: usize,
    kind: PartKind,
    text: String,
    enqueued_at: Instant,
}

/// FIFO reveal queue with block holdback and catch-up flush.
#[derive(Debug, Default)]
pub(crate) struct RevealBuffer {
    items: VecDeque<PendingItem>,
    total_chars: usize,
    in_fence: bool,
}

impl RevealBuffer {
    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Earliest instant when queued chunks hit the catch-up age deadline.
    pub(super) fn next_wakeup(&self) -> Option<Instant> {
        self.items
            .front()
            .map(|front| front.enqueued_at + CATCH_UP_AGE)
    }

    pub(super) fn clear(&mut self) {
        self.items.clear();
        self.total_chars = 0;
        self.in_fence = false;
    }

    pub(super) fn push(&mut self, message_id: &str, index: usize, kind: PartKind, text: &str) {
        if text.is_empty() {
            return;
        }
        let now = Instant::now();
        self.total_chars = self.total_chars.saturating_add(text.chars().count());
        if let Some(back) = self.items.back_mut()
            && back.message_id == message_id
            && back.index == index
            && back.kind == kind
        {
            back.text.push_str(text);
            return;
        }
        self.items.push_back(PendingItem {
            message_id: message_id.to_string(),
            index,
            kind,
            text: text.to_string(),
            enqueued_at: now,
        });
    }

    /// Drain every queued chunk immediately, preserving order.
    pub(super) fn drain_all(&mut self) -> Vec<RevealChunk> {
        let mut out = Vec::with_capacity(self.items.len());
        while let Some(item) = self.items.pop_front() {
            out.push(RevealChunk {
                message_id: item.message_id,
                index: item.index,
                kind: item.kind,
                text: item.text,
            });
        }
        self.total_chars = 0;
        self.in_fence = false;
        out
    }

    /// Advance the queue for one animation tick.
    pub(super) fn drain_tick(&mut self, now: Instant) -> Vec<RevealChunk> {
        let Some(front) = self.items.front() else {
            return Vec::new();
        };
        let aged_out = now.saturating_duration_since(front.enqueued_at) >= CATCH_UP_AGE;
        if self.total_chars >= CATCH_UP_CHARS || aged_out {
            return self.drain_all();
        }
        let item = self.items.front_mut().expect("front checked");
        let take_bytes =
            if item.kind == PartKind::Text && should_hold_line(&item.text, self.in_fence) {
                match item.text.find('\n') {
                    Some(pos) => pos + 1,
                    None => return Vec::new(),
                }
            } else {
                smooth_prefix_bytes(&item.text, SMOOTH_CHARS_PER_TICK)
            };
        if take_bytes == 0 {
            return Vec::new();
        }
        let chunk_text = item.text[..take_bytes].to_string();
        item.text.drain(..take_bytes);
        if item.kind == PartKind::Text {
            update_fence_state(&mut self.in_fence, &chunk_text);
        }
        let chunk_chars = chunk_text.chars().count();
        self.total_chars = self.total_chars.saturating_sub(chunk_chars);
        let message_id = item.message_id.clone();
        let index = item.index;
        let kind = item.kind;
        if item.text.is_empty() {
            self.items.pop_front();
        }
        vec![RevealChunk {
            message_id,
            index,
            kind,
            text: chunk_text,
        }]
    }
}

fn should_hold_line(text: &str, in_fence: bool) -> bool {
    if in_fence {
        return true;
    }
    let line = text.lines().next().unwrap_or(text);
    let trimmed = line.trim_start();
    trimmed.starts_with('|') || trimmed.starts_with("```")
}

fn update_fence_state(in_fence: &mut bool, emitted: &str) {
    for line in emitted.lines() {
        if line.trim_start().starts_with("```") {
            *in_fence = !*in_fence;
        }
    }
}

/// Pick a UTF-8 byte boundary around `target_chars`, snapping to a trailing
/// whitespace boundary when one appears shortly after `target_chars`.
fn smooth_prefix_bytes(text: &str, target_chars: usize) -> usize {
    for (chars, (byte_idx, ch)) in text.char_indices().enumerate() {
        if chars >= target_chars {
            if ch.is_whitespace() {
                return byte_idx + ch.len_utf8();
            }
            if chars >= target_chars + 4 {
                return byte_idx;
            }
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_mode_releases_small_prose_chunks() {
        let mut buf = RevealBuffer::default();
        buf.push("m1", 0, PartKind::Text, "hello world this is a stream");
        let now = Instant::now();
        let first = buf.drain_tick(now);
        assert_eq!(first.len(), 1);
        assert!(first[0].text.len() < "hello world this is a stream".len());
        assert!(!buf.is_empty());
        let rest = buf.drain_all();
        let combined = format!("{}{}", first[0].text, rest[0].text);
        assert_eq!(combined, "hello world this is a stream");
    }

    #[test]
    fn table_and_fence_lines_hold_back_until_newline() {
        let mut buf = RevealBuffer::default();
        buf.push("m1", 0, PartKind::Text, "| col1 | co");
        let now = Instant::now();
        assert!(buf.drain_tick(now).is_empty());
        buf.push("m1", 0, PartKind::Text, "l2 |\n");
        let emitted = buf.drain_tick(now);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].text, "| col1 | col2 |\n");
    }

    #[test]
    fn backlog_or_age_triggers_catch_up_flush() {
        let mut buf = RevealBuffer::default();
        let big = "a".repeat(CATCH_UP_CHARS + 10);
        buf.push("m1", 0, PartKind::Text, &big);
        let flushed = buf.drain_tick(Instant::now());
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].text, big);
        assert!(buf.is_empty());

        buf.push("m1", 0, PartKind::Text, "small delayed text");
        let future = Instant::now() + CATCH_UP_AGE + Duration::from_millis(5);
        let flushed = buf.drain_tick(future);
        assert_eq!(flushed[0].text, "small delayed text");
        assert!(buf.is_empty());
    }

    #[test]
    fn next_wakeup_tracks_held_back_chunk_deadline() {
        let mut buf = RevealBuffer::default();
        assert_eq!(buf.next_wakeup(), None);

        let before = Instant::now();
        buf.push("m1", 0, PartKind::Text, "| col1 | co");
        let wakeup = buf.next_wakeup().expect("pending wakeup");
        let after = Instant::now();
        assert!(wakeup >= before + CATCH_UP_AGE);
        assert!(wakeup <= after + CATCH_UP_AGE);
        assert!(buf.drain_tick(before).is_empty());
        assert_eq!(buf.drain_tick(wakeup).len(), 1);
        assert_eq!(buf.next_wakeup(), None);
    }
}
