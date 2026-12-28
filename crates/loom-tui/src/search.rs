//! Literal fullscreen transcript search state and matching.
//!
//! Search runs over complete persisted cell content (user/assistant text,
//! thinking blocks, and collapsed tool output), not rendered viewport lines.
//! Match ranges are character offsets within a cell's searchable text, so they
//! stay stable across terminal widths and render configurations. Matching is
//! literal (no regex) and uses smart-case: a query with any uppercase character
//! is case-sensitive, otherwise matching is case-insensitive. Results are
//! ordered by transcript cell order and then offset order; the selected index
//! wraps during navigation.

use unicode_segmentation::UnicodeSegmentation;

use crate::transcript::{AssistantPart, Cell, CellId, CellKind, Transcript};

/// Maximum query size in bytes accepted by transcript search.
pub const MAX_SEARCH_QUERY_BYTES: usize = 512;

/// One literal match within a transcript cell.
///
/// `start` and `end` are character offsets (not bytes or terminal columns)
/// into the cell's complete searchable text, with `start < end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SearchMatch {
    /// Cell containing the match.
    pub cell_id: CellId,
    /// Inclusive start character offset in the cell's searchable text.
    pub start: usize,
    /// Exclusive end character offset in the cell's searchable text.
    pub end: usize,
}

/// Incremental transcript search state owned by the application session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranscriptSearch {
    active: bool,
    query: String,
    matches: Vec<SearchMatch>,
    selected: usize,
}

impl TranscriptSearch {
    /// Create an inactive search with an empty query.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the search bar is open and capturing input.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Current literal query text.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Ordered matches across the loaded transcript.
    pub fn matches(&self) -> &[SearchMatch] {
        &self.matches
    }

    /// Number of loaded matches.
    pub fn match_count(&self) -> usize {
        self.matches.len()
    }

    /// Selected match index, or `None` when there are no matches.
    pub fn selected_index(&self) -> Option<usize> {
        (!self.matches.is_empty()).then_some(self.selected)
    }

    /// One-based selected match position paired with the total match count.
    pub fn selected_position(&self) -> Option<(usize, usize)> {
        self.selected_index()
            .map(|index| (index + 1, self.matches.len()))
    }

    /// Currently selected match, when at least one match exists.
    pub fn selected_match(&self) -> Option<&SearchMatch> {
        self.matches.get(self.selected)
    }

    /// Whether the current query is matched case-sensitively (smart-case).
    pub fn case_sensitive(&self) -> bool {
        self.query.chars().any(char::is_uppercase)
    }

    /// Open the search bar with an empty query.
    pub fn open(&mut self) {
        self.active = true;
        self.query.clear();
        self.matches.clear();
        self.selected = 0;
    }

    /// Close the search bar and discard query, matches, and selection.
    pub fn reset(&mut self) {
        self.active = false;
        self.query.clear();
        self.matches.clear();
        self.selected = 0;
    }

    /// Close the search bar; alias for [`Self::reset`].
    pub fn close(&mut self) {
        self.reset();
    }

    /// Append one literal character to the query, enforcing the byte bound.
    ///
    /// Returns `true` when the query changed. Control characters are ignored.
    pub fn push_char(&mut self, ch: char) -> bool {
        if !self.active || ch.is_control() {
            return false;
        }
        if self.query.len() + ch.len_utf8() > MAX_SEARCH_QUERY_BYTES {
            return false;
        }
        self.query.push(ch);
        true
    }

    /// Append pasted text to the query, enforcing the byte bound.
    ///
    /// Newlines and other control characters are flattened to spaces so the
    /// query stays a single-line literal. Returns `true` when the query
    /// changed.
    pub fn push_str(&mut self, text: &str) -> bool {
        if !self.active {
            return false;
        }
        let mut changed = false;
        for ch in text.chars() {
            let ch = if ch.is_control() { ' ' } else { ch };
            if self.query.len() + ch.len_utf8() > MAX_SEARCH_QUERY_BYTES {
                break;
            }
            self.query.push(ch);
            changed = true;
        }
        changed
    }

    /// Replace the query with `query`, clamped to the byte bound at a char boundary.
    pub fn set_query(&mut self, query: &str) {
        self.query.clear();
        for ch in query.chars() {
            let ch = if ch.is_control() { ' ' } else { ch };
            if self.query.len() + ch.len_utf8() > MAX_SEARCH_QUERY_BYTES {
                break;
            }
            self.query.push(ch);
        }
    }

    /// Remove the last grapheme cluster from the query.
    ///
    /// Returns `true` when the query changed.
    pub fn backspace(&mut self) -> bool {
        if !self.active || self.query.is_empty() {
            return false;
        }
        let mut boundaries = self.query.grapheme_indices(true);
        let (last_index, _) = boundaries
            .next_back()
            .expect("non-empty query has a grapheme");
        self.query.truncate(last_index);
        true
    }

    /// Recompute ordered matches for the current query over `transcript`.
    ///
    /// `reset_selection` selects the first match after recomputation (used for
    /// query edits); otherwise the previously selected match is preserved when
    /// it still exists, falling back to clamping the old index.
    pub fn recompute(&mut self, transcript: &Transcript, reset_selection: bool) {
        let previous_selected = self.selected;
        let previous_match = self.matches.get(self.selected).copied();
        self.matches.clear();
        if !self.query.is_empty() {
            let case_sensitive = self.case_sensitive();
            for cell in transcript.cells() {
                let text = cell_search_text(cell);
                for (start, end) in find_match_ranges(&text, &self.query, case_sensitive) {
                    self.matches.push(SearchMatch {
                        cell_id: cell.id(),
                        start,
                        end,
                    });
                }
            }
        }
        if self.matches.is_empty() || reset_selection {
            self.selected = 0;
        } else if let Some(previous) = previous_match
            && let Some(index) = self.matches.iter().position(|matched| *matched == previous)
        {
            self.selected = index;
        } else {
            self.selected = previous_selected.min(self.matches.len() - 1);
        }
    }

    /// Select the next match, wrapping from the last match to the first.
    pub fn select_next(&mut self) {
        if self.matches.is_empty() {
            self.selected = 0;
        } else {
            self.selected = (self.selected + 1) % self.matches.len();
        }
    }

    /// Select the previous match, wrapping from the first match to the last.
    pub fn select_previous(&mut self) {
        if self.matches.is_empty() {
            self.selected = 0;
        } else if self.selected == 0 {
            self.selected = self.matches.len() - 1;
        } else {
            self.selected -= 1;
        }
    }

    /// Select `index`, clamped to the loaded match list.
    pub fn select_index(&mut self, index: usize) {
        if self.matches.is_empty() {
            self.selected = 0;
        } else {
            self.selected = index.min(self.matches.len() - 1);
        }
    }

    /// Index of `target` within the matches belonging to the same cell.
    pub fn ordinal_in_cell(&self, target: &SearchMatch) -> usize {
        self.matches
            .iter()
            .filter(|matched| matched.cell_id == target.cell_id)
            .position(|matched| matched == target)
            .unwrap_or(0)
    }
}

/// Complete searchable text of one cell.
///
/// Includes thinking parts regardless of their visibility and complete tool
/// output regardless of collapse state.
pub(crate) fn cell_search_text(cell: &Cell) -> String {
    match cell.kind() {
        CellKind::User { text, attachments } => join_nonempty(
            std::iter::once(text.as_str()).chain(attachments.iter().map(String::as_str)),
        ),
        CellKind::Assistant { parts, .. } => join_nonempty(parts.iter().map(|part| match part {
            AssistantPart::Text(text) | AssistantPart::Thinking(text) => text.as_str(),
        })),
        CellKind::Tool {
            name,
            arguments,
            output,
            render_text,
            ..
        } => {
            let rendered_arguments = if arguments.is_null() {
                String::new()
            } else {
                arguments.to_string()
            };
            join_nonempty(
                [
                    name.as_str(),
                    rendered_arguments.as_str(),
                    output.as_str(),
                    render_text.as_deref().unwrap_or_default(),
                ]
                .into_iter(),
            )
        }
        CellKind::ActivityGroup {
            active_label,
            done_label,
            entries,
            ..
        } => {
            let mut parts: Vec<String> = vec![active_label.clone(), done_label.clone()];
            for entry in entries {
                match entry {
                    crate::transcript::ActivityEntry::AbsorbedThinking(text) => {
                        parts.push(text.clone());
                    }
                    crate::transcript::ActivityEntry::Tool {
                        item_summary, tool, ..
                    } => {
                        parts.push(item_summary.clone());
                        parts.push(tool.name.clone());
                        if !tool.arguments.is_null() {
                            parts.push(tool.arguments.to_string());
                        }
                        parts.push(tool.output.clone());
                        if let Some(rt) = tool.render_text.as_deref() {
                            parts.push(rt.to_string());
                        }
                    }
                }
            }
            join_nonempty(parts.iter().map(String::as_str))
        }
        CellKind::Rendered {
            title,
            label,
            text,
            slots,
            ..
        } => {
            let slot_header = slots.as_ref().and_then(|s| s.header.as_deref());
            let slot_summary = slots.as_ref().and_then(|s| s.summary.as_deref());
            let slot_body = slots.as_ref().and_then(|s| s.body.as_deref());
            let slot_detail = slots.as_ref().and_then(|s| s.detail.as_deref());
            join_nonempty(
                [
                    slot_header.or(title.as_deref()).unwrap_or_default(),
                    label.as_deref().unwrap_or_default(),
                    slot_summary.unwrap_or_default(),
                    slot_body.unwrap_or(text.as_str()),
                    slot_detail.unwrap_or_default(),
                ]
                .into_iter(),
            )
        }
        CellKind::CompactionSummary { text, .. } | CellKind::BranchSummary { text, .. } => {
            text.clone()
        }
        CellKind::CustomItem {
            header, meta, text, ..
        } => join_nonempty(
            std::iter::once(header.as_str())
                .chain(meta.iter().map(String::as_str))
                .chain(std::iter::once(text.as_str())),
        ),
        CellKind::SubsessionCard { descriptor } => join_nonempty(
            [
                descriptor.label.as_str(),
                descriptor.child_session_id.as_str(),
                descriptor.description.as_str(),
                descriptor.model.as_deref().unwrap_or_default(),
            ]
            .into_iter(),
        ),
        CellKind::Notice { text, .. } => text.clone(),
        CellKind::Error { message, .. } => message.clone(),
    }
}

fn join_nonempty<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    let mut joined = String::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push('\n');
        }
        joined.push_str(part);
    }
    joined
}

/// Find non-overlapping literal matches of `query` within `text`.
///
/// Returns character-offset `(start, end)` ranges snapped outward to grapheme
/// cluster boundaries so renderers never style half of a grapheme.
pub(crate) fn find_match_ranges(
    text: &str,
    query: &str,
    case_sensitive: bool,
) -> Vec<(usize, usize)> {
    if query.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let raw = if case_sensitive {
        find_case_sensitive_ranges(text, query)
    } else {
        find_case_insensitive_ranges(text, query)
    };
    snap_ranges_to_graphemes(text, raw)
}

fn find_case_sensitive_ranges(text: &str, query: &str) -> Vec<(usize, usize)> {
    let text_chars: Vec<char> = text.chars().collect();
    let query_chars: Vec<char> = query.chars().collect();
    let mut ranges = Vec::new();
    if query_chars.is_empty() || query_chars.len() > text_chars.len() {
        return ranges;
    }
    let mut index = 0;
    while index + query_chars.len() <= text_chars.len() {
        if text_chars[index..index + query_chars.len()] == query_chars[..] {
            ranges.push((index, index + query_chars.len()));
            index += query_chars.len();
        } else {
            index += 1;
        }
    }
    ranges
}

fn find_case_insensitive_ranges(text: &str, query: &str) -> Vec<(usize, usize)> {
    // Lowercase expansions can map one source character to several query
    // characters (for example `İ` or `ß`); keep the source char index for each
    // lowered unit so ranges map back to source char offsets.
    let mut lowered_text: Vec<(char, usize)> = Vec::new();
    for (char_index, ch) in text.chars().enumerate() {
        for lowered in ch.to_lowercase() {
            lowered_text.push((lowered, char_index));
        }
    }
    let query_chars: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let mut ranges = Vec::new();
    if query_chars.is_empty() || query_chars.len() > lowered_text.len() {
        return ranges;
    }
    let mut index = 0;
    while index + query_chars.len() <= lowered_text.len() {
        let matched = lowered_text[index..index + query_chars.len()]
            .iter()
            .zip(query_chars.iter())
            .all(|((text_ch, _), query_ch)| text_ch == query_ch);
        if matched {
            let start = lowered_text[index].1;
            let end = lowered_text[index + query_chars.len() - 1].1 + 1;
            ranges.push((start, end));
            index += query_chars.len();
        } else {
            index += 1;
        }
    }
    ranges
}

fn snap_ranges_to_graphemes(text: &str, ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if ranges.is_empty() {
        return ranges;
    }
    // Collect grapheme boundaries as character-index ranges.
    let mut graphemes: Vec<(usize, usize)> = Vec::new();
    let mut char_cursor = 0usize;
    for (_, grapheme) in text.grapheme_indices(true) {
        let count = grapheme.chars().count();
        graphemes.push((char_cursor, char_cursor + count));
        char_cursor += count;
    }
    ranges
        .into_iter()
        .map(|(start, end)| {
            let snap_start = graphemes
                .iter()
                .find(|(g_start, g_end)| start >= *g_start && start < *g_end)
                .map(|(g_start, _)| *g_start)
                .unwrap_or(start);
            let snap_end = graphemes
                .iter()
                .find(|(g_start, g_end)| end > *g_start && end <= *g_end)
                .map(|(_, g_end)| *g_end)
                .unwrap_or(end);
            (snap_start, snap_end.max(snap_start + 1))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges(text: &str, query: &str, case_sensitive: bool) -> Vec<(usize, usize)> {
        find_match_ranges(text, query, case_sensitive)
    }

    #[test]
    fn literal_search_is_smart_case() {
        assert_eq!(
            ranges("Hello hello HELLO", "hello", false),
            vec![(0, 5), (6, 11), (12, 17)]
        );
        assert_eq!(ranges("Hello hello HELLO", "Hello", true), vec![(0, 5)]);
        assert_eq!(ranges("a.b a+b", "a.b", false), vec![(0, 3)]);
    }

    #[test]
    fn backspace_removes_last_grapheme_and_query_is_bounded() {
        let mut search = TranscriptSearch::new();
        search.open();
        assert!(search.push_char('e'));
        assert!(search.push_char('\u{301}'));
        assert_eq!(search.query(), "e\u{301}");
        assert!(search.backspace());
        assert_eq!(search.query(), "");
        assert!(!search.backspace());
        search.open();
        let long = "x".repeat(MAX_SEARCH_QUERY_BYTES + 10);
        assert!(search.push_str(&long));
        assert_eq!(search.query().len(), MAX_SEARCH_QUERY_BYTES);
    }

    #[test]
    fn unicode_case_folding_and_grapheme_ranges_are_safe() {
        assert_eq!(ranges("Straße", "STRASSE", false), vec![]);
        assert_eq!(ranges("STRASSE", "strasse", false), vec![(0, 7)]);
        assert_eq!(ranges("e\u{301}cole", "e", false), vec![(0, 2), (5, 6)]);
        assert_eq!(ranges("你好世界", "世界", false), vec![(2, 4)]);
    }
}
