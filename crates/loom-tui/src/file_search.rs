//! `@` workspace file mention token detection and file-search palette state.
//!
//! A token starts with `@` at the composer start or after whitespace and runs
//! to the cursor without whitespace. Query changes cancel an in-flight search
//! and schedule a debounced `files/search` on the tick counter so tests advance
//! ticks instead of sleeping. Accepted paths become plain `@path ` prompt text;
//! the query itself cannot contain spaces, but an accepted path may, because
//! mentions are not re-parsed after insertion and no file content is injected.

use loom_app_client::{ClientError, FileSearchMatch, FileSearchResult};

use crate::app::Effect;
use crate::editor::Atom;

/// Animation ticks between a query change and its `files/search` request.
pub const FILE_SEARCH_DEBOUNCE_TICKS: u64 = 2;

/// One active `@` mention token at the composer cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileToken {
    /// Atom index of the leading `@`.
    pub start: usize,
    /// Atom index just past the query (the cursor position).
    pub end: usize,
    /// Query text after `@` up to the cursor.
    pub query: String,
}

/// Detect the `@` file-search token ending at `cursor`.
///
/// Scans grapheme atoms backward from the cursor: whitespace ends the token,
/// a paste block breaks it, and a preceding `@` must be at the start or after
/// whitespace. Returns `None` when there is no such token.
pub fn detect_file_token(atoms: &[Atom], cursor: usize) -> Option<FileToken> {
    let end = cursor.min(atoms.len());
    let mut index = end;
    let mut start = None;
    while index > 0 {
        index -= 1;
        match &atoms[index] {
            Atom::Paste(_) | Atom::Mention { .. } => return None,
            Atom::Text(text) => {
                if text.chars().all(char::is_whitespace) {
                    return None;
                }
                if text == "@" {
                    let at_boundary = index == 0
                        || match &atoms[index - 1] {
                            Atom::Paste(_) | Atom::Mention { .. } => true,
                            Atom::Text(previous) => previous.chars().all(char::is_whitespace),
                        };
                    if at_boundary {
                        start = Some(index);
                    }
                    break;
                }
            }
        }
    }
    let start = start?;
    let mut query = String::new();
    for atom in &atoms[start + 1..end] {
        match atom {
            Atom::Text(text) => query.push_str(text),
            Atom::Paste(_) | Atom::Mention { .. } => return None,
        }
    }
    Some(FileToken { start, end, query })
}

/// Prompt text inserted when a file match is accepted.
pub fn mention_text(path: &str) -> String {
    format!("@{path} ")
}

/// State of the `@` file-search popup.
#[derive(Debug, Clone, Default)]
pub struct FileSearchState {
    active: bool,
    token: Option<FileToken>,
    query: String,
    matches: Vec<FileSearchMatch>,
    selected: usize,
    loading: bool,
    truncated: bool,
    error: Option<String>,
    active_id: Option<String>,
    in_flight: Option<String>,
    debounce_due: Option<u64>,
    next_id: u64,
    suppressed: Option<(usize, String)>,
}

impl FileSearchState {
    /// Create an inactive file search.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the popup is open for the current token.
    pub fn is_open(&self) -> bool {
        self.active
    }

    /// Query text after the active `@`.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Current ranked matches.
    pub fn matches(&self) -> &[FileSearchMatch] {
        &self.matches
    }

    /// Selected match index (0 when there are no matches).
    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// Selected match, when open with at least one match.
    pub fn selected_match(&self) -> Option<&FileSearchMatch> {
        if self.active {
            self.matches.get(self.selected)
        } else {
            None
        }
    }

    /// Whether a search request is waiting for its response.
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Whether a search is currently debouncing or waiting for its response.
    pub fn is_searching(&self) -> bool {
        self.loading || self.debounce_due.is_some()
    }

    /// Set the selected match index, clamped to the current match list.
    pub fn set_selected(&mut self, index: usize) {
        if self.matches.is_empty() {
            self.selected = 0;
        } else {
            self.selected = index.min(self.matches.len() - 1);
        }
    }

    /// Whether the server truncated the match list.
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Last search error shown in the popup.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Active token range and query.
    pub fn token(&self) -> Option<&FileToken> {
        self.token.as_ref()
    }

    /// Search id of the current query, when one was allocated.
    pub fn active_search_id(&self) -> Option<&str> {
        self.active_id.as_deref()
    }

    /// Move the selection by `delta`, wrapping around the match list.
    pub fn move_selection(&mut self, delta: isize) {
        if self.matches.is_empty() {
            self.selected = 0;
            return;
        }
        let len = self.matches.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
    }

    /// Synchronize with the token detected at the composer cursor.
    ///
    /// A query change cancels any in-flight search and schedules a debounced
    /// request; a bare `@` clears results without scheduling. A missing token
    /// resets the state and clears any dismissal suppression.
    pub fn sync(&mut self, token: Option<FileToken>, tick: u64) -> Vec<Effect> {
        let Some(token) = token else {
            return self.reset();
        };
        if let Some((start, query)) = &self.suppressed {
            if *start == token.start && *query == token.query {
                self.token = Some(token);
                return Vec::new();
            }
            self.suppressed = None;
        }
        let same = self.active
            && self
                .token
                .as_ref()
                .is_some_and(|old| old.start == token.start && old.query == token.query);
        if same {
            self.token = Some(token);
            return Vec::new();
        }
        let effects = self.cancel_in_flight();
        self.active = true;
        self.query = token.query.clone();
        self.token = Some(token);
        self.matches.clear();
        self.selected = 0;
        self.loading = false;
        self.truncated = false;
        self.error = None;
        self.active_id = None;
        self.debounce_due = None;
        if !self.query.is_empty() {
            self.next_id = self.next_id.wrapping_add(1).max(1);
            self.active_id = Some(format!("file-search-{}", self.next_id));
            self.debounce_due = Some(tick.wrapping_add(FILE_SEARCH_DEBOUNCE_TICKS));
        }
        effects
    }

    /// Emit the debounced request when its due tick arrives.
    pub fn on_tick(&mut self, tick: u64) -> Vec<Effect> {
        let Some(due) = self.debounce_due else {
            return Vec::new();
        };
        if tick < due {
            return Vec::new();
        }
        self.debounce_due = None;
        if !self.active || self.query.is_empty() {
            return Vec::new();
        }
        let Some(search_id) = self.active_id.clone() else {
            return Vec::new();
        };
        let mut effects = Vec::new();
        if let Some(old) = self.in_flight.replace(search_id.clone())
            && old != search_id
        {
            effects.push(Effect::FileSearchCancel { search_id: old });
        }
        self.loading = true;
        self.error = None;
        effects.push(Effect::FileSearch {
            search_id,
            query: self.query.clone(),
        });
        effects
    }

    /// Apply a search result if its id and query still match the active token.
    ///
    /// Returns whether the result was accepted; stale results and errors are
    /// ignored without mutating state.
    pub fn apply_result(
        &mut self,
        search_id: &str,
        query: &str,
        result: Result<FileSearchResult, ClientError>,
    ) -> bool {
        if !self.active || self.active_id.as_deref() != Some(search_id) || self.query != query {
            return false;
        }
        if self.in_flight.as_deref() == Some(search_id) {
            self.in_flight = None;
        }
        self.loading = false;
        match result {
            Ok(result) => {
                self.matches = result.matches;
                self.truncated = result.truncated;
                self.selected = 0;
                self.error = None;
            }
            Err(error) => {
                self.matches.clear();
                self.truncated = false;
                self.selected = 0;
                self.error = Some(error.to_string());
            }
        }
        true
    }

    /// Close the popup for the current token and suppress reopening until the
    /// token changes or disappears. Cancels any in-flight search.
    pub fn dismiss(&mut self) -> Vec<Effect> {
        let effects = self.cancel_in_flight();
        if let Some(token) = self.token.as_ref() {
            self.suppressed = Some((token.start, token.query.clone()));
        }
        self.active = false;
        self.clear_results();
        effects
    }

    /// Close and clear all state, including dismissal suppression and token.
    /// Cancels any in-flight search. Search ids remain monotonic.
    pub fn reset(&mut self) -> Vec<Effect> {
        let effects = self.cancel_in_flight();
        self.active = false;
        self.token = None;
        self.query.clear();
        self.suppressed = None;
        self.clear_results();
        effects
    }

    fn clear_results(&mut self) {
        self.matches.clear();
        self.selected = 0;
        self.loading = false;
        self.truncated = false;
        self.error = None;
        self.active_id = None;
        self.debounce_due = None;
    }

    fn cancel_in_flight(&mut self) -> Vec<Effect> {
        match self.in_flight.take() {
            Some(search_id) => vec![Effect::FileSearchCancel { search_id }],
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atoms(text: &str) -> Vec<Atom> {
        text.chars().map(|c| Atom::Text(c.to_string())).collect()
    }

    #[test]
    fn detects_at_start_after_whitespace_and_stops_before_cursor() {
        let list = atoms("@src li");
        assert_eq!(
            detect_file_token(&list, 4),
            Some(FileToken {
                start: 0,
                end: 4,
                query: "src".to_string()
            })
        );
        let list = atoms("see @src/lib");
        assert_eq!(
            detect_file_token(&list, 10),
            Some(FileToken {
                start: 4,
                end: 10,
                query: "src/l".to_string()
            })
        );
        // Cursor before the `@` or after whitespace has no token.
        assert_eq!(detect_file_token(&list, 3), None);
        let later = atoms("see @src/lib tail");
        assert_eq!(detect_file_token(&later, later.len()), None);
    }

    #[test]
    fn rejects_email_style_at_and_whitespace_queries() {
        let list = atoms("mail a@b");
        assert_eq!(detect_file_token(&list, 8), None);
        let list = atoms("@src ");
        assert_eq!(detect_file_token(&list, 5), None);
        let list = atoms("@src file");
        assert_eq!(detect_file_token(&list, 9), None);
    }

    #[test]
    fn handles_bare_at_unicode_and_paste_boundaries() {
        let list = atoms("é @café/日本");
        let token = detect_file_token(&list, list.len()).expect("unicode token");
        assert_eq!(token.start, 2);
        assert_eq!(token.query, "café/日本");
        let bare = atoms("hi @");
        assert_eq!(
            detect_file_token(&bare, bare.len()),
            Some(FileToken {
                start: 3,
                end: 4,
                query: String::new()
            })
        );
        let mut pasted = atoms("@src");
        pasted.push(Atom::Paste(crate::editor::PasteBlock::new(
            1,
            "a\nb\nc\nd\ne",
        )));
        assert_eq!(detect_file_token(&pasted, pasted.len()), None);
    }

    #[test]
    fn unicode_whitespace_boundaries_and_end_clamping() {
        let list = atoms("x\u{00a0}@日本");
        let token = detect_file_token(&list, 200).expect("clamped");
        assert_eq!(token.start, 2);
        assert_eq!(token.query, "日本");
        assert_eq!(token.end, list.len());
    }

    #[test]
    fn debounce_emits_unique_ids_and_stale_results_are_ignored() {
        let mut state = FileSearchState::new();
        let token = FileToken {
            start: 0,
            end: 2,
            query: "ma".to_string(),
        };
        assert!(state.sync(Some(token), 10).is_empty());
        let id1 = state.active_search_id().expect("id").to_string();
        assert!(state.on_tick(11).is_empty());
        let effects = state.on_tick(12);
        assert_eq!(
            effects,
            vec![Effect::FileSearch {
                search_id: id1.clone(),
                query: "ma".to_string()
            }]
        );
        assert!(state.is_loading());

        // Query change cancels the in-flight search and allocates a new id.
        let token = FileToken {
            start: 0,
            end: 3,
            query: "mai".to_string(),
        };
        let cancel = state.sync(Some(token), 12);
        assert_eq!(
            cancel,
            vec![Effect::FileSearchCancel {
                search_id: id1.clone()
            }]
        );
        assert!(!state.is_loading());
        let id2 = state.active_search_id().expect("id2").to_string();
        assert_ne!(id1, id2);
        assert!(!state.apply_result(
            &id1,
            "ma",
            Ok(FileSearchResult {
                search_id: id1.clone(),
                query: "ma".to_string(),
                matches: vec![FileSearchMatch {
                    path: "stale.rs".to_string(),
                    score: 1,
                    indices: vec![],
                }],
                truncated: false,
            })
        ));
        assert!(state.matches().is_empty());

        let effects = state.on_tick(14);
        assert_eq!(
            effects,
            vec![Effect::FileSearch {
                search_id: id2.clone(),
                query: "mai".to_string()
            }]
        );
        assert!(state.apply_result(
            &id2,
            "mai",
            Ok(FileSearchResult {
                search_id: id2.clone(),
                query: "mai".to_string(),
                matches: vec![FileSearchMatch {
                    path: "main.rs".to_string(),
                    score: 10,
                    indices: vec![0, 1],
                }],
                truncated: true,
            })
        ));
        assert_eq!(state.matches().len(), 1);
        assert!(state.is_truncated());
        assert!(!state.is_loading());
    }

    #[test]
    fn bare_at_clears_without_scheduling_and_dismiss_suppresses_until_change() {
        let mut state = FileSearchState::new();
        let token = FileToken {
            start: 0,
            end: 2,
            query: "ma".to_string(),
        };
        state.sync(Some(token), 0);
        state.on_tick(2);
        let bare = FileToken {
            start: 0,
            end: 1,
            query: String::new(),
        };
        let effects = state.sync(Some(bare.clone()), 3);
        assert_eq!(
            effects,
            vec![Effect::FileSearchCancel {
                search_id: "file-search-1".to_string()
            }]
        );
        assert!(state.is_open());
        assert!(state.query().is_empty());
        assert!(state.active_search_id().is_none());

        assert!(state.sync(Some(bare.clone()), 3).is_empty());
        assert!(state.dismiss().is_empty());
        assert!(!state.is_open());
        // Same token stays dismissed across syncs.
        assert!(state.sync(Some(bare), 3).is_empty());
        assert!(!state.is_open());
        // A changed query reopens with a fresh id.
        let next = FileToken {
            start: 0,
            end: 2,
            query: "li".to_string(),
        };
        assert!(state.sync(Some(next), 3).is_empty());
        assert!(state.is_open());
        assert_eq!(state.active_search_id(), Some("file-search-2"));
    }

    #[test]
    fn errors_are_kept_only_for_active_search() {
        let mut state = FileSearchState::new();
        let token = FileToken {
            start: 0,
            end: 2,
            query: "ma".to_string(),
        };
        state.sync(Some(token), 0);
        state.on_tick(2);
        assert!(!state.apply_result("file-search-9", "ma", Err(ClientError::Disconnected)));
        assert!(state.error().is_none());
        assert!(state.apply_result(
            "file-search-1",
            "ma",
            Err(ClientError::Rpc(loom_app_client::RpcError::new(
                -32000, "boom"
            )))
        ));
        assert_eq!(
            state.error(),
            Some("rpc error (-32000): boom"),
            "error formatting"
        );
        assert!(state.matches().is_empty());
        assert!(!state.is_loading());
    }
}
