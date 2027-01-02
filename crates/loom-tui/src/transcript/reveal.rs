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

use crate::frame::{AdaptiveChunkingPolicy, ChunkingGear};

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

#[derive(Debug, Clone, PartialEq, Eq)]
enum LineStartState {
    /// Still scanning the start of a line (leading whitespace + up to 3 chars).
    Prefix(String),
    /// Past the line-start fence/table region; ignore everything until `\n`.
    NonHeld,
}

impl Default for LineStartState {
    fn default() -> Self {
        Self::Prefix(String::new())
    }
}

/// FIFO reveal queue with block holdback and catch-up flush.
#[derive(Debug, Default)]
pub(crate) struct RevealBuffer {
    items: VecDeque<PendingItem>,
    total_chars: usize,
    active_item: Option<(String, usize)>,
    in_fence: bool,
    line_start: LineStartState,
    epoch: Option<Instant>,
    policy: AdaptiveChunkingPolicy,
}

impl RevealBuffer {
    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn queued_line_count(&self) -> usize {
        self.items
            .iter()
            .map(|item| {
                item.text.bytes().filter(|&b| b == b'\n').count()
                    + usize::from(!item.text.ends_with('\n'))
            })
            .sum()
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
        self.active_item = None;
        self.in_fence = false;
        self.line_start = LineStartState::default();
        self.epoch = None;
        self.policy.reset();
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
        self.active_item = None;
        self.in_fence = false;
        self.line_start = LineStartState::default();
        out
    }

    /// Advance the queue for one animation tick.
    pub(super) fn drain_tick(&mut self, now: Instant) -> Vec<RevealChunk> {
        let Some(front) = self.items.front() else {
            if self.policy.gear() == ChunkingGear::CatchUp {
                let epoch = *self.epoch.get_or_insert(now);
                let _ =
                    self.policy
                        .evaluate(0, Duration::ZERO, now.saturating_duration_since(epoch));
            }
            return Vec::new();
        };
        let oldest_age = now.saturating_duration_since(front.enqueued_at);
        let epoch = *self.epoch.get_or_insert(front.enqueued_at);
        let plan = self.policy.evaluate(
            self.queued_line_count(),
            oldest_age,
            now.saturating_duration_since(epoch),
        );
        if self.total_chars >= CATCH_UP_CHARS || oldest_age >= CATCH_UP_AGE || plan.flush_all {
            return self.drain_all();
        }
        let mut out = Vec::new();
        for _ in 0..plan.drain_count.max(1) {
            let Some(chunk) = self.drain_one() else {
                break;
            };
            out.push(chunk);
        }
        out
    }

    fn drain_one(&mut self) -> Option<RevealChunk> {
        let front = self.items.front()?;
        let front_key = (front.message_id.clone(), front.index);
        if self.active_item.as_ref() != Some(&front_key) {
            self.active_item = Some(front_key);
            self.in_fence = false;
            self.line_start = LineStartState::default();
        }
        let item = self.items.front_mut().expect("front checked");
        let take_bytes = if item.kind == PartKind::Text
            && should_hold_line(&self.line_start, &item.text, self.in_fence)
        {
            item.text.find('\n')? + 1
        } else {
            let mut take = smooth_prefix_bytes(&item.text, SMOOTH_CHARS_PER_TICK);
            if item.kind == PartKind::Text
                && let Some(clamp) = first_held_line_start(&item.text, take)
            {
                take = clamp;
            }
            take
        };
        if take_bytes == 0 {
            return None;
        }
        let chunk_text = item.text[..take_bytes].to_string();
        item.text.drain(..take_bytes);
        if item.kind == PartKind::Text {
            update_fence_state(&mut self.in_fence, &mut self.line_start, &chunk_text);
        }
        let chunk_chars = chunk_text.chars().count();
        self.total_chars = self.total_chars.saturating_sub(chunk_chars);
        let message_id = item.message_id.clone();
        let index = item.index;
        let kind = item.kind;
        if item.text.is_empty() {
            self.items.pop_front();
        }
        Some(RevealChunk {
            message_id,
            index,
            kind,
            text: chunk_text,
        })
    }
}

fn is_held_line_start(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('|') || trimmed.starts_with("```")
}

fn should_hold_line(line_start: &LineStartState, text: &str, in_fence: bool) -> bool {
    if in_fence {
        return true;
    }
    let LineStartState::Prefix(prefix) = line_start else {
        return false;
    };
    let first_line = text.lines().next().unwrap_or(text);
    if prefix.is_empty() {
        is_held_line_start(first_line)
    } else {
        let mut combined = String::with_capacity(prefix.len() + first_line.len());
        combined.push_str(prefix);
        combined.push_str(first_line);
        is_held_line_start(&combined)
    }
}

/// If `text[..take_bytes]` crosses a newline into a Markdown table or fenced
/// code line, clamp to the end of the preceding line so the held line starts
/// at index 0 on the next tick and is never split mid-row.
fn first_held_line_start(text: &str, take_bytes: usize) -> Option<usize> {
    let mut offset = 0usize;
    while let Some(rel_nl) = text[offset..take_bytes].find('\n') {
        let line_start = offset + rel_nl + 1;
        if line_start >= take_bytes {
            break;
        }
        let next_line_end = text[line_start..]
            .find('\n')
            .map_or(text.len(), |n| line_start + n);
        if is_held_line_start(&text[line_start..next_line_end]) {
            return Some(line_start);
        }
        offset = line_start;
    }
    None
}

fn update_fence_state(in_fence: &mut bool, line_start: &mut LineStartState, emitted: &str) {
    let mut start = 0usize;
    while let Some(rel_nl) = emitted[start..].find('\n') {
        let line = &emitted[start..start + rel_nl];
        match line_start {
            LineStartState::Prefix(prefix) => {
                if prefix.is_empty() {
                    if line.trim_start().starts_with("```") {
                        *in_fence = !*in_fence;
                    }
                } else {
                    let mut combined = String::with_capacity(prefix.len() + line.len());
                    combined.push_str(prefix);
                    combined.push_str(line);
                    if combined.trim_start().starts_with("```") {
                        *in_fence = !*in_fence;
                    }
                    prefix.clear();
                }
            }
            LineStartState::NonHeld => {
                *line_start = LineStartState::default();
            }
        }
        start += rel_nl + 1;
    }
    let tail = &emitted[start..];
    if tail.is_empty() {
        return;
    }
    let LineStartState::Prefix(prefix) = line_start else {
        return;
    };
    let trimmed = tail.trim_start();
    if prefix.is_empty() && trimmed.is_empty() {
        // Pure leading indentation: keep waiting at line start without storing
        // unbounded whitespace.
        return;
    }
    prefix.push_str(trimmed);
    if prefix.starts_with("```") || "```".starts_with(prefix.as_str()) {
        // Still a valid opening fence prefix or complete fence line.
        return;
    }
    *line_start = LineStartState::NonHeld;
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

    #[test]
    fn leading_prose_does_not_split_following_table_row() {
        let mut buf = RevealBuffer::default();
        buf.push("m1", 0, PartKind::Text, "hi\n| A | B |\n");
        let now = Instant::now();
        let first = buf.drain_tick(now);
        assert_eq!(first[0].text, "hi\n");
        let second = buf.drain_tick(now);
        assert_eq!(second[0].text, "| A | B |\n");
    }

    #[test]
    fn split_opening_fence_toggles_in_fence_accurately() {
        let mut in_fence = false;
        let mut line_start = LineStartState::default();
        update_fence_state(&mut in_fence, &mut line_start, "``");
        assert!(!in_fence);
        update_fence_state(&mut in_fence, &mut line_start, "`rust\n");
        assert!(in_fence, "split fence opening must set in_fence");
        update_fence_state(&mut in_fence, &mut line_start, "fn main() {}\n");
        assert!(in_fence);
        update_fence_state(&mut in_fence, &mut line_start, "```\n");
        assert!(!in_fence, "closing fence must clear in_fence");
    }

    #[test]
    fn indented_prose_with_midline_backticks_does_not_toggle_in_fence() {
        let mut in_fence = false;
        let mut line_start = LineStartState::default();
        let spaces = " ".repeat(24);
        update_fence_state(&mut in_fence, &mut line_start, &format!("{spaces}abc "));
        assert_eq!(line_start, LineStartState::NonHeld);
        assert!(!in_fence);
        update_fence_state(&mut in_fence, &mut line_start, "```\n");
        assert!(
            !in_fence,
            "mid-line backticks after long indented prose must not toggle in_fence"
        );
        assert_eq!(line_start, LineStartState::default());

        // Deeply indented real opening fence still toggles cleanly.
        update_fence_state(&mut in_fence, &mut line_start, &spaces);
        assert!(!in_fence);
        update_fence_state(&mut in_fence, &mut line_start, "```rust\n");
        assert!(in_fence);
    }

    #[test]
    fn unclosed_fence_does_not_leak_to_next_message_item() {
        let mut buf = RevealBuffer::default();
        buf.push("m1", 0, PartKind::Text, "```rust\n");
        buf.push("m2", 0, PartKind::Text, "plain prose without newline");
        let now = Instant::now();
        let first = buf.drain_tick(now);
        assert_eq!(first[0].message_id, "m1");
        assert!(buf.in_fence);

        // Next item is m2: fence state must reset so m2 streams instead of holding back.
        let second = buf.drain_tick(now);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].message_id, "m2");
        assert!(!buf.in_fence);
    }

    #[test]
    fn adaptive_reveal_enters_catch_up_batch_drain_and_flushes_severe_backlog() {
        let mut buf = RevealBuffer::default();
        // 10 short lines stays below CATCH_UP_CHARS (240) but crosses CATCH_UP_ENTER_DEPTH (8).
        let burst = (0..10).map(|i| format!("l{i}\n")).collect::<String>();
        assert!(burst.len() < CATCH_UP_CHARS);
        buf.push("m1", 0, PartKind::Text, &burst);
        let now = Instant::now();
        let batch = buf.drain_tick(now);
        assert!(
            batch.len() > 1,
            "expected multi-chunk catch-up batch, got {}",
            batch.len()
        );
        assert_eq!(buf.policy.gear(), ChunkingGear::CatchUp);

        // 64+ short lines stays below CATCH_UP_CHARS? Use 64 single-char lines ("a\n" = 128 bytes).
        let mut severe = RevealBuffer::default();
        let lines = "a\n".repeat(64);
        assert!(lines.len() < CATCH_UP_CHARS);
        severe.push("m1", 0, PartKind::Text, &lines);
        let flushed = severe.drain_tick(Instant::now());
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].text, lines);
        assert!(severe.is_empty());
    }
}
