//! Fullscreen transcript search transitions and lazy history continuation.

use loom_app_client::{ClientError, SessionHistoryResult};

use crate::search::cell_search_text;
use crate::term::TerminalMode;

use super::effects::Effect;
use super::state::AppState;

/// What the search should do when an in-flight older history page arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchResume {
    /// The loaded transcript had no matches; select the first match found.
    FirstMatch,
    /// Previous was pressed at the first match; select the nearest older one.
    PreviousMatch {
        /// Match count before the older page was requested.
        base_matches: usize,
    },
}

impl AppState {
    pub(crate) fn open_search(&mut self) -> Vec<Effect> {
        if self.terminal_mode != TerminalMode::Fullscreen {
            self.status_hint = Some(
                "transcript search is only available in fullscreen mode; use terminal search"
                    .to_string(),
            );
            return Vec::new();
        }
        if self.search.is_active() {
            return Vec::new();
        }
        self.palette.reset();
        let effects = self.file_search.reset();
        self.search.open();
        self.search_resume = None;
        self.clear_selection();
        self.disarm_quit();
        self.status_hint = None;
        effects
    }

    pub(crate) fn close_search(&mut self) {
        self.search.reset();
        self.search_resume = None;
        self.sync_palette();
    }

    pub(crate) fn search_push_char(&mut self, ch: char) -> Vec<Effect> {
        if !self.search.is_active() || !self.search.push_char(ch) {
            return Vec::new();
        }
        self.search_after_query_change()
    }

    pub(crate) fn search_push_str(&mut self, text: &str) -> Vec<Effect> {
        if !self.search.is_active() || !self.search.push_str(text) {
            return Vec::new();
        }
        self.search_after_query_change()
    }

    pub(crate) fn search_backspace(&mut self) -> Vec<Effect> {
        if !self.search.is_active() || !self.search.backspace() {
            return Vec::new();
        }
        self.search_after_query_change()
    }

    pub(crate) fn search_next(&mut self) -> Vec<Effect> {
        if !self.search.is_active() || self.search.query().is_empty() {
            return Vec::new();
        }
        if self.search.matches().is_empty() {
            self.search_resume.get_or_insert(SearchResume::FirstMatch);
            return self.search_continue_if_needed();
        }
        self.search.select_next();
        self.scroll_to_selected_match();
        Vec::new()
    }

    pub(crate) fn search_previous(&mut self) -> Vec<Effect> {
        if !self.search.is_active() || self.search.query().is_empty() {
            return Vec::new();
        }
        if self.search.matches().is_empty() {
            self.search_resume.get_or_insert(SearchResume::FirstMatch);
            return self.search_continue_if_needed();
        }
        if self.search.selected_index() == Some(0)
            && self.history_cursor.is_some()
            && !self.history_loading
        {
            self.search_resume = Some(SearchResume::PreviousMatch {
                base_matches: self.search.matches().len(),
            });
            let effects = self.search_request_history();
            if !effects.is_empty() {
                return effects;
            }
        }
        self.search.select_previous();
        self.scroll_to_selected_match();
        Vec::new()
    }

    fn search_after_query_change(&mut self) -> Vec<Effect> {
        self.search.recompute(&self.transcript, true);
        self.search_resume = if self.search.query().is_empty() || !self.search.matches().is_empty()
        {
            None
        } else {
            Some(SearchResume::FirstMatch)
        };
        if !self.search.matches().is_empty() {
            self.scroll_to_selected_match();
        }
        self.search_continue_if_needed()
    }

    /// Recompute matches after transcript content changed while search is open.
    pub(crate) fn search_refresh_preserving(&mut self) -> Vec<Effect> {
        if !self.search.is_active() || self.search.query().is_empty() {
            return Vec::new();
        }
        let before = self.search.selected_match().copied();
        self.search.recompute(&self.transcript, false);
        let after = self.search.selected_match().copied();
        if after != before && after.is_some() {
            self.scroll_to_selected_match();
        }
        self.search_continue_if_needed()
    }

    fn search_continue_if_needed(&mut self) -> Vec<Effect> {
        if !self.search.is_active()
            || self.search.query().is_empty()
            || !self.search.matches().is_empty()
        {
            return Vec::new();
        }
        if self.history_cursor.is_none() {
            self.search_resume = None;
            return Vec::new();
        }
        self.search_request_history()
    }

    /// Emit `Effect::LoadHistory` for the current `history_cursor` unless a
    /// page is already loading or no older history remains.
    pub(crate) fn request_history(&mut self) -> Vec<Effect> {
        if self.history_loading {
            return Vec::new();
        }
        let Some(cursor) = self.history_cursor.clone() else {
            return Vec::new();
        };
        self.history_loading = true;
        vec![Effect::LoadHistory {
            before_entry_id: Some(cursor),
        }]
    }

    /// Emit `Effect::LoadHistory` when scrolling within one viewport height of
    /// the top of the loaded transcript.
    pub(crate) fn maybe_prefetch_history(&mut self) -> Vec<Effect> {
        let threshold = self.transcript.viewport_height();
        if self.transcript.viewport_offset() <= threshold {
            self.request_history()
        } else {
            Vec::new()
        }
    }

    /// Request older history and set a transient status hint when issued.
    pub(crate) fn request_history_with_hint(&mut self) -> Vec<Effect> {
        let effects = self.request_history();
        if !effects.is_empty() {
            self.status_hint = Some("loading older history…".to_string());
        }
        effects
    }

    fn search_request_history(&mut self) -> Vec<Effect> {
        self.request_history()
    }

    pub(crate) fn scroll_to_selected_match(&mut self) {
        let Some(matched) = self.search.selected_match().copied() else {
            return;
        };
        let fallback_line = self
            .transcript
            .cell(matched.cell_id)
            .map(|cell| {
                cell_search_text(cell)
                    .chars()
                    .take(matched.start)
                    .filter(|ch| *ch == '\n')
                    .count()
            })
            .unwrap_or(0);
        let ordinal_in_cell = self.search.ordinal_in_cell(&matched);
        self.transcript.scroll_to_cell_match(
            matched.cell_id,
            self.search.query().to_string(),
            self.search.case_sensitive(),
            ordinal_in_cell,
            fallback_line,
        );
    }

    pub(crate) fn apply_history_outcome(
        &mut self,
        session_id: &str,
        before_entry_id: Option<String>,
        result: Result<SessionHistoryResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            return Vec::new();
        }
        if !self.history_loading {
            return Vec::new();
        }
        if before_entry_id != self.history_cursor {
            return Vec::new();
        }
        self.history_loading = false;
        match result {
            Err(error) => {
                self.search_resume = None;
                if self.status_hint.as_deref() == Some("loading older history…") {
                    self.status_hint = None;
                }
                self.report_error("load history", &error);
                Vec::new()
            }
            Ok(page) => {
                if page.session_id != self.session_id {
                    return Vec::new();
                }
                let next_cursor = if page.next_cursor == before_entry_id {
                    None
                } else {
                    page.next_cursor
                };
                self.transcript.prepend_snapshot_messages(&page.messages);
                self.prepend_fork_choices(&page.messages);
                self.history_cursor = next_cursor;
                if self.status_hint.as_deref() == Some("loading older history…") {
                    self.status_hint = None;
                }
                if self.terminal_mode == TerminalMode::Inline && !page.messages.is_empty() {
                    self.status_hint =
                        Some(format!("loaded {} older message(s)", page.messages.len()));
                }
                if !self.search.is_active() || self.search.query().is_empty() {
                    self.search_resume = None;
                    return Vec::new();
                }
                let old_count = self.search.matches().len();
                self.search.recompute(&self.transcript, false);
                let new_count = self.search.matches().len();
                let mut effects = Vec::new();
                match self.search_resume.take() {
                    Some(SearchResume::PreviousMatch { base_matches }) => {
                        if new_count > base_matches {
                            self.search.select_index(new_count - base_matches - 1);
                            self.scroll_to_selected_match();
                        } else if self.history_cursor.is_some() {
                            self.search_resume = Some(SearchResume::PreviousMatch { base_matches });
                            effects.extend(self.search_request_history());
                        } else if new_count > 0 {
                            self.search.select_previous();
                            self.scroll_to_selected_match();
                        }
                    }
                    Some(SearchResume::FirstMatch) | None => {
                        if new_count == 0 {
                            if self.history_cursor.is_some() {
                                self.search_resume = Some(SearchResume::FirstMatch);
                                effects.extend(self.search_request_history());
                            }
                        } else if old_count == 0 {
                            self.search.select_index(0);
                            self.scroll_to_selected_match();
                        }
                    }
                }
                effects
            }
        }
    }

    /// Prepend fork choices derived from a newly loaded older history page,
    /// deduplicating by `entry_id` and shifting any open `ForkPicker` selection
    /// so the highlighted entry stays pinned.
    pub(crate) fn prepend_fork_choices(&mut self, messages: &[loom_protocol::SnapshotMessage]) {
        if messages.is_empty() {
            return;
        }
        let item_renderers = self.transcript.item_renderers();
        let existing_ids: std::collections::HashSet<&str> = self
            .fork_choices
            .iter()
            .filter_map(|choice| choice.entry_id.as_deref())
            .collect();
        let mut older = Vec::new();
        for entry in messages {
            if entry.message.role != loom_app_client::Role::User {
                continue;
            }
            if item_renderers.classify(&entry.message).is_some() {
                continue;
            }
            let Some(entry_id) = entry.entry_id.as_ref() else {
                continue;
            };
            if existing_ids.contains(entry_id.as_str()) {
                continue;
            }
            older.push(super::effects::ForkChoice {
                entry_id: Some(entry_id.clone()),
                label: fork_message_preview(&entry.message),
            });
        }
        if older.is_empty() {
            return;
        }
        let added = older.len();
        let mut combined = older.clone();
        combined.append(&mut self.fork_choices);
        self.fork_choices = combined;

        for modal in self.modals.iter_mut() {
            if let super::modals::Modal::ForkPicker { choices, selected } = modal {
                let modal_ids: std::collections::HashSet<String> = choices
                    .iter()
                    .filter_map(|choice| choice.entry_id.clone())
                    .collect();
                let mut prepend: Vec<super::effects::ForkChoice> = older
                    .iter()
                    .filter(|choice| {
                        choice
                            .entry_id
                            .as_deref()
                            .is_some_and(|id| !modal_ids.contains(id))
                    })
                    .cloned()
                    .collect();
                if !prepend.is_empty() {
                    let shift = prepend.len();
                    prepend.append(choices);
                    *choices = prepend;
                    *selected = selected
                        .saturating_add(shift)
                        .min(choices.len().saturating_sub(1));
                }
            }
        }
        let _ = added;
    }
}

fn fork_message_preview(message: &loom_app_client::Message) -> String {
    let mut text = String::new();
    for block in &message.content {
        if let loom_app_client::ContentBlock::Text { text: part } = block {
            if part.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(part);
        }
    }
    let cleaned = crate::width::sanitize_text(&text).replace('\n', " ");
    let trimmed = cleaned.trim();
    let label = if trimmed.is_empty() {
        "(no text)"
    } else {
        trimmed
    };
    crate::width::truncate_with_ellipsis(label, 60)
}
