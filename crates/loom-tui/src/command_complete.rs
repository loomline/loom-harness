//! Asynchronous argument completion state for slash commands with
//! `has_completions == true`.

use loom_app_client::{ClientError, CommandCompleteResult, TriggerItem};

use crate::editor::Composer;
use crate::slash::SlashCommand;

/// Parse `/<command> <prefix>` when the composer contains a slash command
/// followed by whitespace and an argument prefix.
pub fn parse_command_completion_context(text: &str) -> Option<(String, String)> {
    let body = text.strip_prefix('/')?;
    let (ws_idx, ws_ch) = body.char_indices().find(|(_, ch)| ch.is_whitespace())?;
    let command = &body[..ws_idx];
    if command.is_empty() {
        return None;
    }
    let rest = &body[ws_idx + ws_ch.len_utf8()..];
    Some((command.to_string(), rest.to_string()))
}

/// Tracks active async completion results for `/<command> <prefix>`.
#[derive(Debug, Clone, Default)]
pub struct CommandCompletionState {
    open: bool,
    command: String,
    prefix: String,
    last_requested: Option<(String, String)>,
    items: Vec<TriggerItem>,
    selected: usize,
    truncated: bool,
}

impl CommandCompletionState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn items(&self) -> &[TriggerItem] {
        &self.items
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn reset(&mut self) {
        self.open = false;
        self.command.clear();
        self.prefix.clear();
        self.last_requested = None;
        self.items.clear();
        self.selected = 0;
        self.truncated = false;
    }

    /// Reconcile completion state against current composer text.
    ///
    /// Returns `Some((command, prefix))` when the caller should issue a new
    /// non-blocking `command/complete` request.
    pub fn sync(
        &mut self,
        text: &str,
        commands: &[SlashCommand],
        supported: bool,
    ) -> Option<(String, String)> {
        if !supported {
            self.reset();
            return None;
        }
        let Some((command, prefix)) = parse_command_completion_context(text) else {
            self.reset();
            return None;
        };
        let has_completions = commands.iter().any(|cmd| {
            cmd.has_completions
                && (cmd.name.eq_ignore_ascii_case(&command)
                    || cmd
                        .aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(&command)))
        });
        if !has_completions {
            self.reset();
            return None;
        }
        let key = (command.clone(), prefix.clone());
        if self.open && self.last_requested.as_ref() == Some(&key) {
            return None;
        }
        if self.command != command {
            self.items.clear();
            self.selected = 0;
            self.truncated = false;
        }
        self.open = true;
        self.command = command.clone();
        self.prefix = prefix.clone();
        self.last_requested = Some(key.clone());
        Some(key)
    }

    /// Populate completion results locally without issuing an RPC request.
    pub fn apply_local(&mut self, command: &str, prefix: &str, items: Vec<TriggerItem>) {
        self.open = !items.is_empty();
        self.command = command.to_string();
        self.prefix = prefix.to_string();
        self.last_requested = Some((command.to_string(), prefix.to_string()));
        self.items = items;
        self.truncated = false;
        self.selected = 0;
    }

    /// Apply an async `command/complete` response, discarding stale responses.
    pub fn apply_result(
        &mut self,
        command: &str,
        prefix: &str,
        result: Result<CommandCompleteResult, ClientError>,
    ) {
        if !self.open || self.command != command || self.prefix != prefix {
            return;
        }
        match result {
            Ok(res) => {
                self.items = res.items;
                self.truncated = res.truncated;
                self.selected = self.selected.min(self.items.len().saturating_sub(1));
            }
            Err(_) => {
                self.items.clear();
                self.truncated = false;
                self.selected = 0;
            }
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            self.selected = 0;
            return;
        }
        let len = self.items.len() as isize;
        self.selected = ((self.selected as isize + delta).rem_euclid(len)) as usize;
    }

    /// Replace the argument prefix with the selected candidate's `insert_text`.
    pub fn accept_selected(&mut self, composer: &mut Composer) -> bool {
        let Some(item) = self.items.get(self.selected) else {
            return false;
        };
        let next = format!("/{} {}", self.command, item.insert_text);
        composer.set_text(&next);
        self.reset();
        true
    }
}
