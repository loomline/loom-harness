//! Asynchronous argument completion state for slash commands with
//! `has_completions == true`.

use loom_app_client::{ClientError, CommandCompleteResult, TriggerItem};

use crate::editor::{Atom, Composer};
use crate::slash::SlashCommand;

/// Cursor-local completion target parsed from line 0 of a [`Composer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCompletionContext {
    /// Command name without the leading `/`.
    pub command: String,
    /// Active argument token prefix before the cursor.
    pub prefix: String,
    /// Start atom index of the active argument token (inclusive).
    pub arg_start_atom: usize,
    /// End atom index of the active argument token (exclusive).
    pub arg_end_atom: usize,
}

fn is_ws_text_atom(atom: &Atom) -> bool {
    matches!(atom, Atom::Text(t) if t.chars().all(char::is_whitespace))
}

/// Parse a cursor-local `/<command> ... <prefix>` completion target on line 0.
///
/// Stops before any newline or [`Atom::Paste`] so expanded large pastes and
/// subsequent lines are never sent as RPC completion prefixes.
pub fn parse_command_completion_from_composer(
    composer: &Composer,
) -> Option<CommandCompletionContext> {
    let atoms = composer.atoms();
    let cursor = composer.cursor().min(atoms.len());
    if cursor == 0 || !matches!(atoms.first(), Some(Atom::Text(t)) if t == "/") {
        return None;
    }
    for atom in &atoms[..cursor] {
        match atom {
            Atom::Text(t) if t.contains('\n') => return None,
            Atom::Paste(_) => return None,
            _ => {}
        }
    }
    let mut ws_idx = None;
    for (idx, atom) in atoms[1..cursor].iter().enumerate() {
        let abs = idx + 1;
        match atom {
            Atom::Text(t) if t.chars().all(char::is_whitespace) => {
                ws_idx = Some(abs);
                break;
            }
            Atom::Text(_) => {}
            Atom::Paste(_) | Atom::Mention { .. } => return None,
        }
    }
    let ws_idx = ws_idx?;
    if ws_idx <= 1 {
        return None;
    }
    let mut command = String::new();
    for atom in &atoms[1..ws_idx] {
        if let Atom::Text(t) = atom {
            command.push_str(t);
        }
    }
    if command.is_empty() {
        return None;
    }
    let mut arg_start_atom = cursor;
    while arg_start_atom > ws_idx + 1 {
        match &atoms[arg_start_atom - 1] {
            atom @ Atom::Text(_) if !is_ws_text_atom(atom) => {
                arg_start_atom -= 1;
            }
            _ => break,
        }
    }
    let mut arg_end_atom = cursor;
    while arg_end_atom < atoms.len() {
        match &atoms[arg_end_atom] {
            atom @ Atom::Text(_) if !is_ws_text_atom(atom) => {
                arg_end_atom += 1;
            }
            _ => break,
        }
    }
    let mut prefix = String::new();
    for atom in &atoms[arg_start_atom..cursor] {
        if let Atom::Text(t) = atom {
            prefix.push_str(t);
        }
    }
    // Empty prefix right after whitespace is valid for listing all candidates.
    Some(CommandCompletionContext {
        command,
        prefix,
        arg_start_atom,
        arg_end_atom,
    })
}

/// Parse `/<command> <prefix>` when the composer contains a slash command
/// followed by whitespace and an argument prefix.
pub fn parse_command_completion_context(text: &str) -> Option<(String, String)> {
    let body = text.strip_prefix('/')?;
    let (ws_idx, ws_ch) = body.char_indices().find(|(_, ch)| ch.is_whitespace())?;
    let command = &body[..ws_idx];
    if command.is_empty() {
        return None;
    }
    let rest = body[ws_idx + ws_ch.len_utf8()..].trim_start();
    Some((command.to_string(), rest.to_string()))
}

/// Tracks active async completion results for `/<command> <prefix>`.
#[derive(Debug, Clone, Default)]
pub struct CommandCompletionState {
    open: bool,
    command: String,
    prefix: String,
    items_prefix: Option<String>,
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
        self.items_prefix = None;
        self.last_requested = None;
        self.items.clear();
        self.selected = 0;
        self.truncated = false;
    }

    /// Reconcile completion state against the active line-0 cursor token of a
    /// [`Composer`], avoiding expansion of large paste blocks or other lines.
    pub fn sync_composer(
        &mut self,
        composer: &Composer,
        commands: &[SlashCommand],
        supported: bool,
    ) -> Option<(String, String)> {
        if !supported {
            self.reset();
            return None;
        }
        let Some(ctx) = parse_command_completion_from_composer(composer) else {
            self.reset();
            return None;
        };
        self.reconcile(ctx.command, ctx.prefix, commands)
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
        self.reconcile(command, prefix, commands)
    }

    fn reconcile(
        &mut self,
        command: String,
        prefix: String,
        commands: &[SlashCommand],
    ) -> Option<(String, String)> {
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
        if self.command != command || self.prefix != prefix {
            self.items.clear();
            self.items_prefix = None;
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
        self.items_prefix = (!items.is_empty()).then(|| prefix.to_string());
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
                self.items_prefix = Some(prefix.to_string());
                self.truncated = res.truncated;
                self.selected = self.selected.min(self.items.len().saturating_sub(1));
            }
            Err(_) => {
                self.items.clear();
                self.items_prefix = None;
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

    /// Replace only the active argument token with the selected candidate's
    /// `insert_text`, preserving other arguments, trailing lines, paste/mention
    /// atoms, and undo history.
    pub fn accept_selected(&mut self, composer: &mut Composer) -> bool {
        let Some(item) = self.items.get(self.selected) else {
            return false;
        };
        let Some(ctx) = parse_command_completion_from_composer(composer) else {
            self.reset();
            return false;
        };
        if ctx.command != self.command || self.items_prefix.as_deref() != Some(ctx.prefix.as_str())
        {
            self.reset();
            return false;
        }
        let insert_text = item.insert_text.clone();
        composer.replace_range(ctx.arg_start_atom, ctx.arg_end_atom, &insert_text);
        self.reset();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_item(label: &str, insert_text: &str) -> TriggerItem {
        TriggerItem {
            id: label.to_string(),
            label: label.to_string(),
            insert_text: insert_text.to_string(),
            description: String::new(),
            kind: loom_app_client::TriggerKind::Custom,
            group: None,
            color: None,
            disambiguator: None,
        }
    }

    #[test]
    fn parses_cursor_local_multi_arg_and_stops_at_newline_and_paste() {
        let mut composer = Composer::new();
        composer.set_text("/deploy prod st trailing\nsecond line");
        // Cursor right after "st" (index 15).
        composer.editor_mut().set_cursor(15);
        let ctx = parse_command_completion_from_composer(&composer).expect("ctx");
        assert_eq!(ctx.command, "deploy");
        assert_eq!(ctx.prefix, "st");
        assert_eq!(ctx.arg_start_atom, 13);
        assert_eq!(ctx.arg_end_atom, 15);

        // Moving cursor onto line 1 disables completion.
        let end = composer.atoms().len();
        composer.editor_mut().set_cursor(end);
        assert!(parse_command_completion_from_composer(&composer).is_none());

        // Cursor after a paste block disables completion so pasted text is never sent.
        let mut pasted = Composer::new();
        pasted.insert_str("/deploy ");
        pasted.insert_str("line1\nline2\nline3\nline4\nline5");
        assert!(parse_command_completion_from_composer(&pasted).is_none());

        // Cursor inside a token before a paste block keeps the paste atom untouched.
        let mut before_paste = Composer::new();
        before_paste.insert_str("/deploy st");
        let after_st = before_paste.cursor();
        before_paste.insert_str("line1\nline2\nline3\nline4\nline5");
        before_paste.editor_mut().set_cursor(after_st);
        let ctx = parse_command_completion_from_composer(&before_paste).expect("ctx");
        assert_eq!(ctx.command, "deploy");
        assert_eq!(ctx.prefix, "st");
        assert_eq!(ctx.arg_start_atom, 8);
        assert_eq!(ctx.arg_end_atom, after_st);
    }

    #[test]
    fn accept_selected_replaces_only_active_token_and_preserves_atoms_and_undo() {
        let mut composer = Composer::new();
        composer.insert_str("/deploy prod st");
        let replace_cursor = composer.cursor();
        composer.insert_str("ag ");
        composer.insert_str("line1\nline2\nline3\nline4\nline5");
        composer.insert_str("\nfooter");
        composer.editor_mut().set_cursor(replace_cursor);
        let before_atoms = composer.atoms().to_vec();

        let mut state = CommandCompletionState::new();
        state.apply_local("deploy", "st", vec![test_item("staging", "staging")]);
        assert!(state.accept_selected(&mut composer));
        assert!(
            composer
                .expanded_text()
                .starts_with("/deploy prod staging ")
        );
        assert!(composer.expanded_text().ends_with("\nfooter"));
        assert!(
            composer
                .atoms()
                .iter()
                .any(|atom| matches!(atom, Atom::Paste(_)))
        );
        assert!(composer.undo());
        assert_eq!(composer.atoms(), before_atoms.as_slice());
    }

    #[test]
    fn prefix_change_invalidates_stale_items_and_rejects_stale_accept() {
        let mut cmd = SlashCommand::new("deploy", "", loom_app_client::CommandKind::Extension);
        cmd.has_completions = true;
        let mut state = CommandCompletionState::new();
        let mut composer = Composer::new();
        composer.set_text("/deploy s");
        assert_eq!(
            state.sync_composer(&composer, std::slice::from_ref(&cmd), true),
            Some(("deploy".to_string(), "s".to_string()))
        );
        state.apply_result(
            "deploy",
            "s",
            Ok(CommandCompleteResult {
                items: vec![test_item("staging", "staging")],
                truncated: false,
            }),
        );
        assert_eq!(state.items().len(), 1);

        // Typing another character clears stale items and rejects accept.
        composer.set_text("/deploy sz");
        assert_eq!(
            state.sync_composer(&composer, &[cmd], true),
            Some(("deploy".to_string(), "sz".to_string()))
        );
        assert!(state.items().is_empty());
        assert!(!state.accept_selected(&mut composer));
        assert_eq!(composer.expanded_text(), "/deploy sz");
    }

    #[test]
    fn parse_command_completion_context_skips_all_leading_whitespace() {
        assert_eq!(
            parse_command_completion_context("/deploy  st"),
            Some(("deploy".to_string(), "st".to_string()))
        );
    }
}
