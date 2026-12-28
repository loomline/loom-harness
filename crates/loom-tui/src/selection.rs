//! Fullscreen transcript selection coordinates, extraction, and select-mode state.
//!
//! Selection anchors are cell/line/character coordinates in rendered transcript
//! lines, so they stay stable across redraws, scrolling, and viewport changes.
//! Rendering styles the visible portion; extraction walks the cached rendered
//! lines of the selected cell range and joins them for the clipboard.

use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;

use crate::diff::{LineChrome, SplitSide};
use crate::term::MAX_CLIPBOARD_BYTES;
use crate::transcript::{CellId, Transcript, TranscriptRow};
use crate::width::display_width;

/// One selection endpoint in rendered transcript text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SelectionPoint {
    /// Cell containing the endpoint.
    pub cell_id: CellId,
    /// Rendered line index within the cell.
    pub line_index: usize,
    /// Character offset within the rendered line text.
    pub char_offset: usize,
}

/// Application-owned transcript selection range.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranscriptSelection {
    anchor: Option<SelectionPoint>,
    head: Option<SelectionPoint>,
    dragging: bool,
}

impl TranscriptSelection {
    /// Create an empty selection.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a non-empty range is selected.
    pub fn is_empty(&self) -> bool {
        self.anchor.is_none() || self.head.is_none() || self.anchor == self.head
    }

    /// Anchor endpoint, if any.
    pub fn anchor(&self) -> Option<SelectionPoint> {
        self.anchor
    }

    /// Moving/head endpoint, if any.
    pub fn head(&self) -> Option<SelectionPoint> {
        self.head
    }

    /// Whether a mouse drag is currently extending the selection.
    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// Clear the selection and any drag state.
    pub fn clear(&mut self) {
        self.anchor = None;
        self.head = None;
        self.dragging = false;
    }

    /// Begin a collapsed mouse selection at `point`.
    pub(crate) fn begin_drag(&mut self, point: SelectionPoint) {
        self.anchor = Some(point);
        self.head = Some(point);
        self.dragging = true;
    }

    /// Update the moving endpoint while dragging.
    pub(crate) fn drag_to(&mut self, point: SelectionPoint) {
        if self.dragging {
            self.head = Some(point);
        }
    }

    /// End the current drag while keeping the selected range.
    pub(crate) fn finish_drag(&mut self) {
        self.dragging = false;
    }

    /// Set an explicit ordered or unordered range.
    pub(crate) fn set_range(&mut self, anchor: SelectionPoint, head: SelectionPoint) {
        self.anchor = Some(anchor);
        self.head = Some(head);
        self.dragging = false;
    }

    /// Collapse the selection to a single point without marking it active.
    pub(crate) fn collapse(&mut self, point: SelectionPoint) {
        self.anchor = Some(point);
        self.head = Some(point);
        self.dragging = false;
    }

    /// Ordered `(start, end)` endpoints in transcript cell order.
    pub(crate) fn ordered(
        &self,
        transcript: &Transcript,
    ) -> Option<(SelectionPoint, SelectionPoint)> {
        let anchor = self.anchor?;
        let head = self.head?;
        if anchor == head {
            return None;
        }
        let anchor_rank = cell_rank(transcript, anchor.cell_id)?;
        let head_rank = cell_rank(transcript, head.cell_id)?;
        let key = |rank: usize, point: SelectionPoint| (rank, point.line_index, point.char_offset);
        if key(anchor_rank, anchor) <= key(head_rank, head) {
            Some((anchor, head))
        } else {
            Some((head, anchor))
        }
    }

    /// Extract sanitized, byte-bounded clipboard text for the selection.
    pub fn text(&self, transcript: &Transcript) -> String {
        extract_text(transcript, self)
    }
}

/// Keyboard selection-mode cursor and selection anchor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectModeState {
    active: bool,
    cursor: Option<SelectionPoint>,
    anchor: Option<SelectionPoint>,
}

impl SelectModeState {
    /// Whether select mode is capturing keyboard input.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Current select-mode cursor.
    pub fn cursor(&self) -> Option<SelectionPoint> {
        self.cursor
    }

    /// Active selection anchor while extending, if any.
    pub fn anchor(&self) -> Option<SelectionPoint> {
        self.anchor
    }

    /// Enter select mode at `cursor` without an active selection anchor.
    pub(crate) fn enter(&mut self, cursor: Option<SelectionPoint>) {
        self.active = true;
        self.cursor = cursor;
        self.anchor = None;
    }

    /// Leave select mode and discard cursor and anchor.
    pub fn exit(&mut self) {
        self.active = false;
        self.cursor = None;
        self.anchor = None;
    }

    /// Move the cursor, preserving the selection anchor when one is active.
    pub(crate) fn move_cursor(&mut self, cursor: Option<SelectionPoint>) {
        self.cursor = cursor;
    }

    /// Toggle selection at the cursor; returns `true` when extending.
    pub(crate) fn toggle_anchor(&mut self) -> bool {
        if self.anchor.is_some() {
            self.anchor = None;
            false
        } else {
            self.anchor = self.cursor;
            true
        }
    }
}

/// Visible transcript rows recorded by the fullscreen scene for mouse mapping.
#[derive(Debug, Clone, Default)]
pub(crate) struct SelectionViewport {
    pub(crate) origin_x: u16,
    pub(crate) origin_y: u16,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) rows: Vec<TranscriptRow>,
}

impl SelectionViewport {
    /// Point under terminal coordinate `(column, row)` when it hits a cell row.
    pub(crate) fn point_at(&self, column: u16, row: u16) -> Option<SelectionPoint> {
        if !self.contains_column(column) {
            return None;
        }
        let row_index = self.row_index(row)?;
        let rendered = self.rows.get(row_index)?;
        let cell_id = rendered.cell_id?;
        let line_index = rendered.line_index?;
        let column = column.saturating_sub(self.origin_x) as usize;
        let text = line_text(&rendered.line);
        Some(SelectionPoint {
            cell_id,
            line_index,
            char_offset: char_offset_for_column(&text, column),
        })
    }

    /// Whether a terminal row falls inside the transcript viewport.
    pub(crate) fn contains_row(&self, row: u16) -> bool {
        self.row_index(row).is_some()
    }

    /// Whether a terminal column falls inside the rendered transcript columns.
    pub(crate) fn contains_column(&self, column: u16) -> bool {
        column >= self.origin_x && column < self.origin_x.saturating_add(self.width)
    }

    /// Whether a terminal coordinate falls inside the transcript viewport.
    pub(crate) fn contains_cell(&self, column: u16, row: u16) -> bool {
        self.contains_column(column) && self.contains_row(row)
    }

    /// Terminal row is above or below the transcript viewport.
    pub(crate) fn row_direction(&self, row: u16) -> i32 {
        if row < self.origin_y {
            -1
        } else if row >= self.origin_y.saturating_add(self.height) {
            1
        } else {
            0
        }
    }

    /// Whether `point` belongs to a currently visible transcript row.
    pub(crate) fn contains_point(&self, point: SelectionPoint) -> bool {
        self.rows.iter().any(|row| {
            row.cell_id == Some(point.cell_id) && row.line_index == Some(point.line_index)
        })
    }

    /// Selectable point on the first or last visible row at `column`.
    pub(crate) fn edge_point(&self, bottom: bool, column: u16) -> Option<SelectionPoint> {
        if !self.contains_column(column) {
            return None;
        }
        let rendered = if bottom {
            self.rows
                .iter()
                .rev()
                .find(|row| row.cell_id.is_some() && row.line_index.is_some())?
        } else {
            self.rows
                .iter()
                .find(|row| row.cell_id.is_some() && row.line_index.is_some())?
        };
        let text = line_text(&rendered.line);
        Some(SelectionPoint {
            cell_id: rendered.cell_id?,
            line_index: rendered.line_index?,
            char_offset: char_offset_for_column(
                &text,
                column.saturating_sub(self.origin_x) as usize,
            ),
        })
    }

    /// First selectable point in the viewport.
    pub(crate) fn first_point(&self) -> Option<SelectionPoint> {
        self.rows.iter().find_map(|row| {
            let cell_id = row.cell_id?;
            let line_index = row.line_index?;
            Some(SelectionPoint {
                cell_id,
                line_index,
                char_offset: 0,
            })
        })
    }

    fn row_index(&self, row: u16) -> Option<usize> {
        if row < self.origin_y || row >= self.origin_y.saturating_add(self.height) {
            return None;
        }
        let index = (row - self.origin_y) as usize;
        (index < self.rows.len()).then_some(index)
    }
}

/// Text of a rendered line across all spans.
pub(crate) fn line_text(line: &Line<'_>) -> String {
    let mut text = String::new();
    for span in &line.spans {
        text.push_str(span.content.as_ref());
    }
    text
}

/// Character count of a rendered line.
pub(crate) fn line_char_len(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| span.content.chars().count())
        .sum()
}

/// Character offset nearest display column `column` in `text`.
pub(crate) fn char_offset_for_column(text: &str, column: usize) -> usize {
    let mut used = 0usize;
    let mut char_index = 0usize;
    if column == 0 {
        return 0;
    }
    for grapheme in text.graphemes(true) {
        let width = display_width(grapheme);
        if column < used + width {
            return char_index;
        }
        used += width;
        char_index += grapheme.chars().count();
        if column == used {
            return char_index;
        }
    }
    char_index
}

/// Character offset just before or after `offset` on a grapheme boundary.
pub(crate) fn step_grapheme(text: &str, offset: usize, forward: bool) -> usize {
    let mut char_index = 0usize;
    let mut last_start = 0usize;
    for grapheme in text.graphemes(true) {
        let count = grapheme.chars().count();
        if forward && char_index >= offset {
            return char_index + count;
        }
        if !forward && char_index >= offset {
            return last_start;
        }
        last_start = char_index;
        char_index += count;
    }
    if forward { char_index } else { last_start }
}

/// Character range of the word-like run containing `offset` in `text`.
pub(crate) fn word_range(text: &str, offset: usize) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }
    let mut graphemes: Vec<(usize, usize, u8)> = Vec::new();
    let mut char_index = 0usize;
    for grapheme in text.graphemes(true) {
        let count = grapheme.chars().count();
        let class = grapheme.chars().next().map(classify_char).unwrap_or(0);
        graphemes.push((char_index, char_index + count, class));
        char_index += count;
    }
    let total = char_index;
    let target = offset.min(total.saturating_sub(1));
    let index = graphemes
        .iter()
        .position(|(start, end, _)| target >= *start && target < *end)
        .unwrap_or(0);
    let class = graphemes[index].2;
    let mut first = index;
    let mut last = index;
    while first > 0 && graphemes[first - 1].2 == class {
        first -= 1;
    }
    while last + 1 < graphemes.len() && graphemes[last + 1].2 == class {
        last += 1;
    }
    (graphemes[first].0, graphemes[last].1)
}

fn classify_char(ch: char) -> u8 {
    if ch.is_alphanumeric() || ch == '_' {
        2
    } else if ch.is_whitespace() {
        1
    } else {
        0
    }
}

/// One navigable transcript row for keyboard select mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DocumentRow {
    pub(crate) cell_id: CellId,
    pub(crate) line_index: usize,
    pub(crate) char_len: usize,
}

/// Visible rendered rows in transcript order for keyboard navigation.
pub(crate) fn document_rows(transcript: &Transcript) -> Vec<DocumentRow> {
    let mut rows = Vec::new();
    for cell in transcript.cells() {
        for (line_index, line) in cell.cached_lines().iter().enumerate() {
            rows.push(DocumentRow {
                cell_id: cell.id(),
                line_index,
                char_len: line_char_len(line),
            });
        }
    }
    rows
}

/// Position of `point` within [`document_rows`] output.
pub(crate) fn find_point_index(rows: &[DocumentRow], point: SelectionPoint) -> Option<usize> {
    rows.iter()
        .position(|row| row.cell_id == point.cell_id && row.line_index == point.line_index)
}

/// Selection char range `(from, to)` for a rendered row, if selected.
pub(crate) fn row_selection_range(
    transcript: &Transcript,
    selection: &TranscriptSelection,
    cell_id: CellId,
    line_index: usize,
    line_len: usize,
) -> Option<(usize, usize)> {
    let (start, end) = selection.ordered(transcript)?;
    let row_rank = cell_rank(transcript, cell_id)?;
    let start_rank = cell_rank(transcript, start.cell_id)?;
    let end_rank = cell_rank(transcript, end.cell_id)?;
    if row_rank < start_rank || row_rank > end_rank {
        return None;
    }
    if row_rank == start_rank && line_index < start.line_index {
        return None;
    }
    if row_rank == end_rank && line_index > end.line_index {
        return None;
    }
    let from = if row_rank == start_rank && line_index == start.line_index {
        start.char_offset.min(line_len)
    } else {
        0
    };
    let to = if row_rank == end_rank && line_index == end.line_index {
        end.char_offset.min(line_len)
    } else {
        line_len
    };
    (from < to).then_some((from, to))
}

fn cell_rank(transcript: &Transcript, cell_id: CellId) -> Option<usize> {
    transcript
        .cells()
        .iter()
        .position(|cell| cell.id() == cell_id)
}

/// Extract selected rendered text, joining lines with newlines.
pub(crate) fn extract_text(transcript: &Transcript, selection: &TranscriptSelection) -> String {
    let Some((start, end)) = selection.ordered(transcript) else {
        return String::new();
    };
    let Some(start_rank) = cell_rank(transcript, start.cell_id) else {
        return String::new();
    };
    let Some(end_rank) = cell_rank(transcript, end.cell_id) else {
        return String::new();
    };
    let cells = transcript.cells();
    let mut lines: Vec<String> = Vec::new();
    for (rank, cell) in cells.iter().enumerate().take(end_rank + 1).skip(start_rank) {
        let cell_lines = cell.cached_lines();
        if cell_lines.is_empty() {
            continue;
        }
        let chrome_map = cell.cached_chrome();
        let start_line = if rank == start_rank {
            start.line_index.min(cell_lines.len() - 1)
        } else {
            0
        };
        let end_line = if rank == end_rank {
            end.line_index.min(cell_lines.len() - 1)
        } else {
            cell_lines.len() - 1
        };
        let mut active_split_side: Option<SplitSide> = None;
        for (line_index, line) in cell_lines
            .iter()
            .enumerate()
            .take(end_line + 1)
            .skip(start_line)
        {
            let text = line_text(line);
            let chars: Vec<char> = text.chars().collect();
            let start_endpoint = rank == start_rank && line_index == start.line_index;
            let end_endpoint = rank == end_rank && line_index == end.line_index;
            let from = if start_endpoint {
                start.char_offset.min(chars.len())
            } else {
                0
            };
            let to = if end_endpoint {
                end.char_offset.min(chars.len())
            } else {
                chars.len()
            };

            let chrome = chrome_map.and_then(|map| map.get(line_index).copied().flatten());
            match chrome {
                Some(LineChrome::Unified { content_start }) => {
                    active_split_side = None;
                    let eff_from = from.max(content_start).min(chars.len());
                    let eff_to = to.min(chars.len());
                    if eff_from < eff_to || (!start_endpoint && !end_endpoint) {
                        lines.push(chars[eff_from..eff_to].iter().collect());
                    }
                }
                Some(LineChrome::Split {
                    left_start,
                    left_end,
                    right_start,
                    left_empty,
                    right_empty,
                }) => {
                    let side = *active_split_side.get_or_insert(
                        if start_endpoint && start.char_offset < left_end {
                            SplitSide::Left
                        } else {
                            SplitSide::Right
                        },
                    );
                    match side {
                        SplitSide::Left => {
                            if left_empty {
                                continue;
                            }
                            let eff_from = from.max(left_start).min(left_end.min(chars.len()));
                            let eff_to = to.min(left_end.min(chars.len()));
                            if eff_from < eff_to {
                                let mut slice: String = chars[eff_from..eff_to].iter().collect();
                                if !end_endpoint || end.char_offset >= left_end {
                                    slice = slice.trim_end().to_string();
                                }
                                lines.push(slice);
                            } else if !start_endpoint && !end_endpoint {
                                lines.push(String::new());
                            }
                        }
                        SplitSide::Right => {
                            if right_empty {
                                continue;
                            }
                            let eff_from = from.max(right_start).min(chars.len());
                            let eff_to = to.min(chars.len());
                            if eff_from < eff_to {
                                lines.push(chars[eff_from..eff_to].iter().collect());
                            } else if !start_endpoint && !end_endpoint {
                                lines.push(String::new());
                            }
                        }
                    }
                }
                None => {
                    active_split_side = None;
                    // Interior blank lines belong to the selection and must survive as
                    // empty entries; endpoint lines contribute only their sliced chars.
                    if from < to || (!start_endpoint && !end_endpoint) {
                        lines.push(chars[from..to].iter().collect());
                    }
                }
            }
        }
    }
    let joined = lines.join("\n");
    bound_clipboard_text(&crate::width::sanitize_text(&joined))
}

fn bound_clipboard_text(text: &str) -> String {
    if text.len() <= MAX_CLIPBOARD_BYTES {
        return text.to_string();
    }
    let mut end = MAX_CLIPBOARD_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
#[path = "selection_diff_tests.rs"]
mod diff_chrome_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_and_grapheme_mapping_handles_wide_and_combining_text() {
        let text = "a你e\u{301}b";
        assert_eq!(char_offset_for_column(text, 0), 0);
        assert_eq!(char_offset_for_column(text, 1), 1);
        // Inside the wide character maps to its start.
        assert_eq!(char_offset_for_column(text, 2), 1);
        assert_eq!(char_offset_for_column(text, 3), 2);
        // Combining mark stays with its grapheme.
        assert_eq!(char_offset_for_column(text, 4), 4);
        assert_eq!(char_offset_for_column(text, 99), 5);
        assert_eq!(step_grapheme(text, 0, true), 1);
        assert_eq!(step_grapheme(text, 1, true), 2);
        assert_eq!(step_grapheme(text, 2, true), 4);
        assert_eq!(step_grapheme(text, 4, false), 2);
    }

    #[test]
    fn word_range_expands_word_graphemes_and_punctuation() {
        assert_eq!(word_range("hello world", 1), (0, 5));
        assert_eq!(word_range("hello world", 7), (6, 11));
        assert_eq!(word_range("foo_bar-baz", 2), (0, 7));
        assert_eq!(word_range("foo_bar-baz", 8), (8, 11));
        assert_eq!(word_range("你好世界", 2), (0, 4));
        assert_eq!(word_range("e\u{301}cole test", 0), (0, 6));
        assert_eq!(word_range("", 0), (0, 0));
    }

    #[test]
    fn bounding_respects_utf8_boundaries() {
        let text = "é".repeat(MAX_CLIPBOARD_BYTES / 2 + 2);
        let bounded = bound_clipboard_text(&text);
        assert!(bounded.len() <= MAX_CLIPBOARD_BYTES);
        assert!(bounded.len() + 2 > MAX_CLIPBOARD_BYTES);
        assert!(bounded.chars().all(|ch| ch == 'é'));
    }
    fn transcript_from(messages: &[&str], width: usize) -> Transcript {
        use loom_app_client::Message;
        use loom_app_client::{SessionInfo, SessionStatus, Snapshot, SnapshotMessage};

        let snapshot = Snapshot {
            session_id: "session-1".to_string(),
            log_epoch: 1,
            seq: 1,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
            messages: messages
                .iter()
                .map(|text| SnapshotMessage {
                    entry_id: None,
                    message: Message::assistant_text(*text),
                })
                .collect(),
            history_cursor: None,
            pending_interactions: Vec::new(),
            pending_ui_prompt_count: 0,
            pending_extension_ui: Vec::new(),
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        };
        let mut transcript = Transcript::from_snapshot(&snapshot);
        transcript.render_rows(
            width,
            100,
            &crate::theme::Theme::dark(),
            crate::transcript::RenderOptions::default(),
        );
        transcript
    }

    #[test]
    fn extraction_joins_wrapped_lines_and_reversed_ranges() {
        let transcript = transcript_from(&["alpha beta gamma delta epsilon"], 12);
        let cell_id = transcript.cells()[0].id();
        let lines: Vec<String> = transcript.cells()[0]
            .cached_lines()
            .iter()
            .map(line_text)
            .collect();
        assert!(lines.len() >= 2, "message must wrap: {lines:?}");
        let last_line = lines.len() - 1;
        let last_len = lines[last_line].chars().count();
        let start = SelectionPoint {
            cell_id,
            line_index: 0,
            char_offset: 0,
        };
        let end = SelectionPoint {
            cell_id,
            line_index: last_line,
            char_offset: last_len,
        };
        let mut selection = TranscriptSelection::new();
        selection.set_range(start, end);
        assert_eq!(selection.text(&transcript), lines.join("\n"));

        let mut reversed = TranscriptSelection::new();
        reversed.set_range(end, start);
        assert_eq!(reversed.text(&transcript), lines.join("\n"));
    }

    #[test]
    fn extraction_keeps_interior_blank_lines() {
        let transcript = transcript_from(&["para one\n\npara two"], 40);
        let cell_id = transcript.cells()[0].id();
        let lines: Vec<String> = transcript.cells()[0]
            .cached_lines()
            .iter()
            .map(line_text)
            .collect();
        let last = lines.len() - 1;
        assert!(lines.iter().any(|line| line.is_empty()), "{lines:?}");
        let last_len = lines[last].chars().count();
        let mut selection = TranscriptSelection::new();
        selection.set_range(
            SelectionPoint {
                cell_id,
                line_index: 0,
                char_offset: 0,
            },
            SelectionPoint {
                cell_id,
                line_index: last,
                char_offset: last_len,
            },
        );
        assert_eq!(selection.text(&transcript), lines.join("\n"));
    }

    #[test]
    fn extraction_crosses_cells_with_newline_join() {
        let transcript = transcript_from(&["first line", "second line"], 40);
        let first_id = transcript.cells()[0].id();
        let second_id = transcript.cells()[1].id();
        let second_len = line_text(&transcript.cells()[1].cached_lines()[0])
            .chars()
            .count();
        let mut selection = TranscriptSelection::new();
        selection.set_range(
            SelectionPoint {
                cell_id: second_id,
                line_index: 0,
                char_offset: second_len,
            },
            SelectionPoint {
                cell_id: first_id,
                line_index: 0,
                char_offset: 0,
            },
        );
        assert_eq!(selection.text(&transcript), "first line\nsecond line");
    }

    #[test]
    fn extraction_preserves_unicode_graphemes_and_sanitizes() {
        let transcript = transcript_from(&["e\u{301}cole 你好"], 40);
        let cell_id = transcript.cells()[0].id();
        let mut selection = TranscriptSelection::new();
        selection.set_range(
            SelectionPoint {
                cell_id,
                line_index: 0,
                char_offset: 0,
            },
            SelectionPoint {
                cell_id,
                line_index: 0,
                char_offset: 6,
            },
        );
        assert_eq!(selection.text(&transcript), "e\u{301}cole");

        let mut transcript = transcript_from(&["ok"], 40);
        transcript.push_notice(
            "bell\u{0007} and \u{202e}bidi",
            crate::transcript::NoticeLevel::Dim,
        );
        transcript.render_rows(
            40,
            100,
            &crate::theme::Theme::dark(),
            crate::transcript::RenderOptions::default(),
        );
        let notice_id = transcript.cells()[1].id();
        let line_len = line_text(&transcript.cells()[1].cached_lines()[0])
            .chars()
            .count();
        let mut selection = TranscriptSelection::new();
        selection.set_range(
            SelectionPoint {
                cell_id: notice_id,
                line_index: 0,
                char_offset: 0,
            },
            SelectionPoint {
                cell_id: notice_id,
                line_index: 0,
                char_offset: line_len,
            },
        );
        let text = selection.text(&transcript);
        assert!(text.contains("bell"), "{text:?}");
        assert!(text.contains("bidi"), "{text:?}");
        assert!(!text.contains('\u{0007}'), "{text:?}");
        assert!(!text.contains('\u{202e}'), "{text:?}");
    }
}
