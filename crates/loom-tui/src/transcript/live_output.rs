//! Bounded live streaming output buffer for running tool cells.
//!
//! Full output is retained in-place up to [`LIVE_OUTPUT_MAX_BYTES`]. Once that
//! budget or [`LIVE_OUTPUT_MAX_LINE_BYTES`] is exceeded, storage switches to a
//! bounded head/tail ring (`VecDeque`) plus a single bounded pending line so
//! high-volume or newline-free floods never exhaust memory. Carriage-return
//! overwrites are resolved across arbitrary chunk boundaries, and unterminated
//! ANSI SGR styles are reset cleanly before omission markers.

use std::collections::VecDeque;

/// Maximum raw output retained verbatim before switching to head/tail mode.
pub(crate) const LIVE_OUTPUT_MAX_BYTES: usize = 1024 * 1024;
/// Number of leading completed lines preserved in bounded mode.
pub(crate) const LIVE_OUTPUT_HEAD_LINES: usize = 50;
/// Number of trailing completed lines preserved in bounded mode.
pub(crate) const LIVE_OUTPUT_TAIL_LINES: usize = 50;
/// Per-line byte cap enforced once buffering enters bounded mode.
pub(crate) const LIVE_OUTPUT_MAX_LINE_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Default)]
struct PendingLine {
    text: String,
    overwrite_pending: bool,
    truncated: bool,
    dropped_bytes: usize,
}

impl PendingLine {
    fn reset_for_overwrite(&mut self) -> usize {
        let dropped = self.dropped_bytes;
        self.text.clear();
        self.overwrite_pending = false;
        self.truncated = false;
        self.dropped_bytes = 0;
        dropped
    }

    fn push_segment(&mut self, segment: &str) {
        if segment.is_empty() {
            return;
        }
        if self.overwrite_pending {
            // Preserve dropped-byte accounting when a carriage return replaces
            // an already-truncated pending line.
            self.text.clear();
            self.overwrite_pending = false;
            self.truncated = false;
        }
        if self.truncated {
            self.dropped_bytes = self.dropped_bytes.saturating_add(segment.len());
            return;
        }
        let remaining = LIVE_OUTPUT_MAX_LINE_BYTES.saturating_sub(self.text.len());
        if segment.len() <= remaining {
            self.text.push_str(segment);
            return;
        }
        let allowed = clip_utf8_and_ansi(segment, remaining);
        let dropped = segment.len().saturating_sub(allowed.len());
        self.text.push_str(allowed);
        self.truncated = true;
        self.dropped_bytes = self.dropped_bytes.saturating_add(dropped);
    }

    fn take_completed(&mut self) -> (String, usize) {
        self.overwrite_pending = false;
        self.truncated = false;
        let dropped = self.dropped_bytes;
        self.dropped_bytes = 0;
        (std::mem::take(&mut self.text), dropped)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BoundedLiveOutput {
    head: VecDeque<String>,
    tail: VecDeque<String>,
    pending: PendingLine,
    omitted_bytes: usize,
    head_ended: bool,
    head_ansi_active: bool,
}

impl BoundedLiveOutput {
    fn new() -> Self {
        Self {
            head: VecDeque::new(),
            tail: VecDeque::new(),
            pending: PendingLine::default(),
            omitted_bytes: 0,
            head_ended: false,
            head_ansi_active: false,
        }
    }

    fn push_completed_line(&mut self, mut line: String, dropped_bytes: usize) {
        if line.len() > LIVE_OUTPUT_MAX_LINE_BYTES {
            let clipped = clip_utf8_and_ansi(&line, LIVE_OUTPUT_MAX_LINE_BYTES);
            let extra = line.len().saturating_sub(clipped.len());
            self.omitted_bytes = self.omitted_bytes.saturating_add(extra);
            line.truncate(clipped.len());
        }
        if dropped_bytes > 0 {
            self.omitted_bytes = self.omitted_bytes.saturating_add(dropped_bytes);
            if !self.head_ended && self.head.len() < LIVE_OUTPUT_HEAD_LINES {
                self.head_ansi_active = update_ansi_sgr_state(self.head_ansi_active, &line);
                self.head.push_back(line);
                self.head_ended = true;
                return;
            }
            self.head_ended = true;
            self.push_tail_line(line);
            return;
        }
        if !self.head_ended && self.head.len() < LIVE_OUTPUT_HEAD_LINES {
            self.head_ansi_active = update_ansi_sgr_state(self.head_ansi_active, &line);
            self.head.push_back(line);
            return;
        }
        self.head_ended = true;
        self.push_tail_line(line);
    }

    fn push_tail_line(&mut self, line: String) {
        if self.tail.len() >= LIVE_OUTPUT_TAIL_LINES
            && let Some(evicted) = self.tail.pop_front()
        {
            self.omitted_bytes = self.omitted_bytes.saturating_add(evicted.len() + 1);
        }
        self.tail.push_back(line);
    }

    fn push_delta(&mut self, delta: &str) {
        for piece in split_control(delta) {
            match piece {
                ControlPiece::CarriageReturn => {
                    self.pending.overwrite_pending = true;
                }
                ControlPiece::Newline => {
                    let (line, dropped) = self.pending.take_completed();
                    self.push_completed_line(line, dropped);
                }
                ControlPiece::Text(segment) => {
                    if self.pending.overwrite_pending && self.pending.truncated {
                        let dropped = self.pending.reset_for_overwrite();
                        self.omitted_bytes = self.omitted_bytes.saturating_add(dropped);
                    }
                    self.pending.push_segment(segment);
                }
            }
        }
    }

    fn render_into(&self, out: &mut String) {
        out.clear();
        let total_omitted = self
            .omitted_bytes
            .saturating_add(self.pending.dropped_bytes);

        let mut wrote_head = false;
        for (idx, line) in self.head.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(line);
            wrote_head = true;
        }

        if wrote_head {
            if total_omitted > 0 && self.head_ansi_active {
                out.push_str("\x1b[0m");
            }
            if total_omitted > 0 {
                out.push('\n');
                push_omitted_marker(out, total_omitted);
            }
            for line in &self.tail {
                out.push('\n');
                out.push_str(line);
            }
            if !self.pending.text.is_empty() {
                out.push('\n');
                out.push_str(&self.pending.text);
                if self.pending.truncated && update_ansi_sgr_state(false, &self.pending.text) {
                    out.push_str("\x1b[0m");
                }
            }
            return;
        }

        // No completed head lines (for example a single newline-free flood).
        if !self.pending.text.is_empty() {
            out.push_str(&self.pending.text);
            if total_omitted > 0 && update_ansi_sgr_state(false, &self.pending.text) {
                out.push_str("\x1b[0m");
            }
        }
        if total_omitted > 0 {
            if !out.is_empty() {
                out.push('\n');
            }
            push_omitted_marker(out, total_omitted);
        }
        for line in &self.tail {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
        }
    }
}

/// Incremental streaming buffer for a tool call's live stdout/stderr output.
///
/// In full mode the cell's `output: String` itself holds the verbatim text so
/// appends remain O(len(delta)) with no duplicate allocation. Exceeding the
/// byte or line cap transitions permanently into bounded head/tail mode until
/// reset.
#[derive(Debug, Clone)]
pub struct LiveToolOutput(LiveToolOutputInner);

#[derive(Debug, Clone)]
enum LiveToolOutputInner {
    Full {
        pending_start: usize,
        overwrite_pending: bool,
    },
    Bounded(Box<BoundedLiveOutput>),
}

impl Default for LiveToolOutput {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveToolOutput {
    /// Create an empty live output buffer in verbatim mode.
    pub fn new() -> Self {
        Self(LiveToolOutputInner::Full {
            pending_start: 0,
            overwrite_pending: false,
        })
    }

    /// Initialize a buffer matching an already-accumulated `existing` string.
    pub fn from_existing(existing: &str) -> Self {
        let pending_start = existing.rfind('\n').map_or(0, |idx| idx + 1);
        if existing.len() > LIVE_OUTPUT_MAX_BYTES
            || existing.len().saturating_sub(pending_start) > LIVE_OUTPUT_MAX_LINE_BYTES
        {
            let mut bounded = BoundedLiveOutput::new();
            bounded.push_delta(existing);
            Self(LiveToolOutputInner::Bounded(Box::new(bounded)))
        } else {
            Self(LiveToolOutputInner::Full {
                pending_start,
                overwrite_pending: false,
            })
        }
    }

    /// Append a stdout/stderr delta and update `out` with the current display text.
    pub fn push_delta(&mut self, delta: &str, out: &mut String) {
        if delta.is_empty() {
            return;
        }
        match &mut self.0 {
            LiveToolOutputInner::Full {
                pending_start,
                overwrite_pending,
            } => {
                let mut offset = 0usize;
                for piece in split_control(delta) {
                    match piece {
                        ControlPiece::CarriageReturn => {
                            *overwrite_pending = true;
                            offset += 1;
                        }
                        ControlPiece::Newline => {
                            if out.len() + 1 > LIVE_OUTPUT_MAX_BYTES {
                                let mut bounded =
                                    transition_to_bounded(out, *pending_start, *overwrite_pending);
                                bounded.push_delta(&delta[offset..]);
                                bounded.render_into(out);
                                self.0 = LiveToolOutputInner::Bounded(Box::new(bounded));
                                return;
                            }
                            *overwrite_pending = false;
                            out.push('\n');
                            *pending_start = out.len();
                            offset += 1;
                        }
                        ControlPiece::Text(segment) => {
                            if *overwrite_pending {
                                out.truncate(*pending_start);
                                *overwrite_pending = false;
                            }
                            let next_line_len =
                                out.len().saturating_sub(*pending_start) + segment.len();
                            let next_total_len = out.len() + segment.len();
                            if next_line_len > LIVE_OUTPUT_MAX_LINE_BYTES
                                || next_total_len > LIVE_OUTPUT_MAX_BYTES
                            {
                                let mut bounded =
                                    transition_to_bounded(out, *pending_start, *overwrite_pending);
                                bounded.push_delta(&delta[offset..]);
                                bounded.render_into(out);
                                self.0 = LiveToolOutputInner::Bounded(Box::new(bounded));
                                return;
                            }
                            out.push_str(segment);
                            offset += segment.len();
                        }
                    }
                }
            }
            LiveToolOutputInner::Bounded(bounded) => {
                bounded.push_delta(delta);
                bounded.render_into(out);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn is_bounded(&self) -> bool {
        matches!(self.0, LiveToolOutputInner::Bounded(_))
    }
}

fn transition_to_bounded(
    out: &str,
    pending_start: usize,
    overwrite_pending: bool,
) -> BoundedLiveOutput {
    let mut bounded = BoundedLiveOutput::new();
    let split = pending_start.min(out.len());
    let completed = &out[..split];
    let pending_slice = &out[split..];
    if !completed.is_empty() {
        let trimmed = completed.strip_suffix('\n').unwrap_or(completed);
        for line in trimmed.split('\n') {
            bounded.push_completed_line(line.to_string(), 0);
        }
    }
    if !pending_slice.is_empty() {
        bounded.pending.push_segment(pending_slice);
    }
    bounded.pending.overwrite_pending = overwrite_pending;
    bounded
}

fn push_omitted_marker(out: &mut String, omitted_bytes: usize) {
    out.push_str(&format!("… ({omitted_bytes} bytes omitted) …"));
}

enum ControlPiece<'a> {
    CarriageReturn,
    Newline,
    Text(&'a str),
}

fn split_control(input: &str) -> Vec<ControlPiece<'_>> {
    let mut pieces = Vec::new();
    let bytes = input.as_bytes();
    let mut start = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() {
        match bytes[idx] {
            b'\r' => {
                if idx > start {
                    pieces.push(ControlPiece::Text(&input[start..idx]));
                }
                pieces.push(ControlPiece::CarriageReturn);
                idx += 1;
                start = idx;
            }
            b'\n' => {
                if idx > start {
                    pieces.push(ControlPiece::Text(&input[start..idx]));
                }
                pieces.push(ControlPiece::Newline);
                idx += 1;
                start = idx;
            }
            _ => idx += 1,
        }
    }
    if start < bytes.len() {
        pieces.push(ControlPiece::Text(&input[start..]));
    }
    pieces
}

/// Truncate `s` to at most `max_bytes` on a UTF-8 char boundary, backing off
/// before any trailing incomplete ESC/CSI/OSC sequence.
pub(crate) fn clip_utf8_and_ansi(s: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let slice = &s[..end];
    let Some(esc_idx) = slice.rfind('\x1b') else {
        return slice;
    };
    let tail = &slice.as_bytes()[esc_idx + 1..];
    let incomplete = if tail.is_empty() {
        true
    } else if tail[0] == b'[' {
        // CSI sequence ends with a byte in 0x40..=0x7e.
        !tail[1..].iter().any(|&b| (0x40..=0x7e).contains(&b))
    } else if tail[0] == b']' {
        // OSC sequence ends with BEL (0x07) or ST (ESC \).
        !tail[1..].contains(&0x07) && !tail[1..].windows(2).any(|w| w == [0x1b, b'\\'])
    } else {
        false
    };
    if incomplete { &slice[..esc_idx] } else { slice }
}

/// Track whether an ANSI SGR style (foreground/background/modifier) remains
/// active after scanning `s`.
fn update_ansi_sgr_state(mut active: bool, s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == 0x1b && idx + 1 < bytes.len() && bytes[idx + 1] == b'[' {
            let param_start = idx + 2;
            let mut end = param_start;
            while end < bytes.len() && !(0x40..=0x7e).contains(&bytes[end]) {
                end += 1;
            }
            if end < bytes.len() && bytes[end] == b'm' {
                let params = &bytes[param_start..end];
                active = if params.is_empty() {
                    false
                } else {
                    !params
                        .split(|&b| b == b';')
                        .all(|part| part.is_empty() || part.iter().all(|&b| b == b'0'))
                };
            }
            idx = end.saturating_add(1);
            continue;
        }
        idx += 1;
    }
    active
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_mode_keeps_output_verbatim_under_limit() {
        let mut buf = LiveToolOutput::new();
        let mut out = String::new();
        buf.push_delta("hello ", &mut out);
        buf.push_delta("world\nline2", &mut out);
        assert!(!buf.is_bounded());
        assert_eq!(out, "hello world\nline2");
    }

    #[test]
    fn carriage_return_overwrites_across_chunk_boundaries() {
        let mut buf = LiveToolOutput::new();
        let mut out = String::new();
        buf.push_delta("progress 10%\r", &mut out);
        buf.push_delta("progress 50%\r", &mut out);
        buf.push_delta("done!", &mut out);
        assert_eq!(out, "done!");

        // CRLF split across chunks must preserve the completed line.
        buf.push_delta("\r", &mut out);
        buf.push_delta("\nnext line", &mut out);
        assert_eq!(out, "done!\nnext line");
    }

    #[test]
    fn bounded_mode_retains_head_and_tail_lines_with_omitted_marker() {
        let mut buf = LiveToolOutput::new();
        let mut out = String::new();
        let line_body = "x".repeat(4000);
        for i in 0..400 {
            buf.push_delta(&format!("line-{i:03} {line_body}\n"), &mut out);
        }
        assert!(buf.is_bounded());
        assert!(out.contains("line-000 "));
        assert!(out.contains("line-049 "));
        assert!(!out.contains("line-200 "));
        assert!(out.contains("line-350 "));
        assert!(out.contains("line-399 "));
        assert!(out.contains("bytes omitted)"));
        assert!(out.len() <= LIVE_OUTPUT_MAX_BYTES);
    }

    #[test]
    fn newline_free_flood_is_bounded_and_resets_ansi_before_marker() {
        let mut buf = LiveToolOutput::new();
        let mut out = String::new();
        let payload = format!("\x1b[31m{}", "a".repeat(LIVE_OUTPUT_MAX_LINE_BYTES * 3));
        buf.push_delta(&payload, &mut out);
        assert!(buf.is_bounded());
        let marker_pos = out.find("bytes omitted)").expect("omitted marker");
        let before_marker = &out[..marker_pos];
        assert!(
            before_marker.contains("\x1b[0m"),
            "must emit ANSI reset before omission marker"
        );
        assert!(out.len() < LIVE_OUTPUT_MAX_LINE_BYTES + 128);
    }

    #[test]
    fn clip_utf8_and_ansi_avoids_partial_escape_sequences() {
        let text = "hello\x1b[38;5;196mworld";
        let clipped = clip_utf8_and_ansi(text, 10);
        assert_eq!(clipped, "hello");
        assert_eq!(clip_utf8_and_ansi("abc\x1b", 4), "abc");
        assert_eq!(clip_utf8_and_ansi("abc\x1b[31mX", 10), "abc\x1b[31mX");
        let utf8 = "aé";
        assert_eq!(clip_utf8_and_ansi(utf8, 2), "a");
    }

    #[test]
    fn head_ansi_reset_emitted_before_omitted_marker() {
        let mut buf = LiveToolOutput::new();
        let mut out = String::new();
        buf.push_delta("\x1b[32mstart\n", &mut out);
        for i in 1..300 {
            let body = "y".repeat(LIVE_OUTPUT_MAX_LINE_BYTES / 2);
            buf.push_delta(&format!("row-{i} {body}\n"), &mut out);
        }
        assert!(buf.is_bounded());
        let marker_pos = out.find("bytes omitted)").expect("omitted marker");
        let reset_pos = out[..marker_pos]
            .rfind("\x1b[0m")
            .expect("ANSI reset before omission marker");
        assert!(reset_pos < marker_pos);
    }

    #[test]
    fn newline_at_max_bytes_transitions_to_bounded_mode() {
        let mut out = String::new();
        let line = format!("{}\n", "z".repeat(4095));
        let mut buf = LiveToolOutput::new();
        while out.len() + line.len() <= LIVE_OUTPUT_MAX_BYTES {
            buf.push_delta(&line, &mut out);
        }
        let rem = LIVE_OUTPUT_MAX_BYTES - out.len();
        if rem > 0 {
            let pad = "p".repeat(rem);
            buf.push_delta(&pad, &mut out);
        }
        assert!(!buf.is_bounded());
        assert_eq!(out.len(), LIVE_OUTPUT_MAX_BYTES);

        buf.push_delta("\n", &mut out);
        assert!(buf.is_bounded());
        assert!(out.len() <= LIVE_OUTPUT_MAX_BYTES);
    }
}
