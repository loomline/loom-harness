//! Context-aware key dispatch.
//!
//! Contexts run in fixed precedence order: modal capture, palette completion,
//! then the main composer/transcript/global resolution. A handler that declines
//! (`DispatchOutcome::Declined`) must return before mutating state so the next
//! context sees an unchanged application state.

use crossterm::event::{KeyCode, KeyModifiers};

use crate::action::Action;
use crate::input::{DEFAULT_LOOKUP_CONTEXTS, KeyStroke};
use crate::keymap::Context;
use crate::vim::{InsertPrepare, VimMode};

use super::effects::Effect;
use super::modal_keys::ModalKeyOutcome;
use super::state::AppState;

/// Lookup contexts while Vim is enabled: configurable Vim overrides sit above
/// the normal composer bindings, which keep reserved global actions working.
const VIM_LOOKUP_CONTEXTS: [Context; 4] = [
    Context::Vim,
    Context::Composer,
    Context::Transcript,
    Context::Global,
];

/// Result of offering one key press to a context handler.
pub(crate) enum DispatchOutcome {
    /// The context consumed the key.
    Handled(Vec<Effect>),
    /// The context did not consume the key and left all state untouched.
    Declined,
}

impl AppState {
    pub(super) fn handle_key(&mut self, key: KeyStroke) -> Vec<Effect> {
        let mut effects = Vec::new();
        if !self.modals.is_empty() {
            effects.extend(self.file_search.reset());
        }
        let clears_or_quits = self.lookup_action(key) == Some(Action::ClearOrQuit);
        if !clears_or_quits {
            self.quit_armed = false;
            self.status_hint = None;
        }
        match self.dispatch_key(key) {
            DispatchOutcome::Handled(mut handled) => {
                effects.append(&mut handled);
                effects
            }
            DispatchOutcome::Declined => effects,
        }
    }

    fn dispatch_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        let handlers: [fn(&mut AppState, KeyStroke) -> DispatchOutcome; 8] = [
            Self::dispatch_modal_key,
            Self::dispatch_palette_key,
            Self::dispatch_command_complete_key,
            Self::dispatch_file_palette_key,
            Self::dispatch_search_key,
            Self::dispatch_select_key,
            Self::dispatch_agent_strip_key,
            Self::dispatch_main_key,
        ];
        for handler in handlers {
            if let DispatchOutcome::Handled(effects) = handler(self, key) {
                return DispatchOutcome::Handled(effects);
            }
        }
        DispatchOutcome::Declined
    }

    fn dispatch_modal_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if self.modals.is_empty() {
            return DispatchOutcome::Declined;
        }
        let action = self.keymap.resolve(&[Context::Modal], key);
        self.dispatch_modal_action(key, action)
    }

    pub(super) fn dispatch_modal_action(
        &mut self,
        key: KeyStroke,
        action: Option<Action>,
    ) -> DispatchOutcome {
        let width = self.modal_content_width();
        let approval_recorder = self.capabilities.approval_recorder;
        let outcome = {
            let Some(modal) = self.modals.top_mut() else {
                return DispatchOutcome::Declined;
            };
            modal.handle_key(key, action, width, approval_recorder)
        };
        match outcome {
            ModalKeyOutcome::None => DispatchOutcome::Handled(Vec::new()),
            ModalKeyOutcome::Effect(effect) => DispatchOutcome::Handled(vec![effect]),
            ModalKeyOutcome::Close => {
                if let Some(modal) = self.modals.pop() {
                    self.cleanup_closed_modal(&modal);
                }
                DispatchOutcome::Handled(Vec::new())
            }
            ModalKeyOutcome::CloseWith(effect) => {
                let closed_interaction = if let Some(modal) = self.modals.pop() {
                    let was_interaction = modal.interaction().is_some();
                    self.cleanup_closed_modal(&modal);
                    was_interaction
                } else {
                    false
                };
                if closed_interaction {
                    self.advance_interaction_queue();
                }
                if let Effect::JumpPendingApproval(target) = effect {
                    return DispatchOutcome::Handled(self.jump_pending_approval(target.as_deref()));
                }
                DispatchOutcome::Handled(vec![effect])
            }
        }
    }

    fn dispatch_palette_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if !(self.palette.is_active() && !self.palette.matches().is_empty()) {
            return DispatchOutcome::Declined;
        }
        match self.keymap.resolve(&[Context::Palette], key) {
            Some(Action::PalettePrev) => {
                self.palette.move_selection(-1);
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteNext) => {
                self.palette.move_selection(1);
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteAccept) => {
                let exact_enter = key.code == crossterm::event::KeyCode::Enter
                    && key.modifiers.is_empty()
                    && self
                        .palette
                        .selected()
                        .is_some_and(|cmd| cmd.name.eq_ignore_ascii_case(self.palette.query()));
                if exact_enter {
                    self.palette.reset();
                    return DispatchOutcome::Handled(self.submit(false));
                }
                self.complete_palette();
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteDismiss) => {
                self.palette.reset();
                DispatchOutcome::Handled(Vec::new())
            }
            _ => DispatchOutcome::Declined,
        }
    }

    fn dispatch_command_complete_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if !(self.command_completion.is_open() && !self.command_completion.items().is_empty()) {
            return DispatchOutcome::Declined;
        }
        match self.keymap.resolve(&[Context::Palette], key) {
            Some(Action::PalettePrev) => {
                self.command_completion.move_selection(-1);
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteNext) => {
                self.command_completion.move_selection(1);
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteAccept) => {
                if self.command_completion.accept_selected(&mut self.composer) {
                    self.vim.note_non_vim_edit(self.composer.editor_mut());
                    self.sync_palette();
                }
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteDismiss) => {
                self.command_completion.reset();
                DispatchOutcome::Handled(Vec::new())
            }
            _ => DispatchOutcome::Declined,
        }
    }

    fn dispatch_file_palette_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if !self.file_search.is_open() {
            return DispatchOutcome::Declined;
        }
        let total = self.unified_mention_count();
        match self.keymap.resolve(&[Context::Palette], key) {
            Some(Action::PaletteDismiss) => {
                let effects = self.file_search.dismiss();
                self.triggers.reset();
                DispatchOutcome::Handled(effects)
            }
            Some(Action::PalettePrev) if total > 0 => {
                self.triggers.move_selection(-1, total);
                self.sync_mention_selection();
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteNext) if total > 0 => {
                self.triggers.move_selection(1, total);
                self.sync_mention_selection();
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteAccept) if total > 0 => {
                let effects = self.accept_unified_mention();
                DispatchOutcome::Handled(effects)
            }
            _ => DispatchOutcome::Declined,
        }
    }

    fn dispatch_search_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if !self.search.is_active() {
            return DispatchOutcome::Declined;
        }
        let action = self
            .keymap
            .resolve_without_extension_hints(&[Context::Search, Context::Global], key);
        match action {
            Some(Action::FindNext) => DispatchOutcome::Handled(self.search_next()),
            Some(Action::FindPrevious) => DispatchOutcome::Handled(self.search_previous()),
            Some(Action::Cancel | Action::ClearOrQuit | Action::FindInTranscript) => {
                if matches!(action, Some(Action::Cancel | Action::ClearOrQuit)) {
                    self.close_search();
                }
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::RunCommand(_)) => DispatchOutcome::Handled(Vec::new()),
            Some(action) => DispatchOutcome::Handled(self.perform_action(action, key)),
            None => {
                if plain_escape(key) {
                    self.close_search();
                    return DispatchOutcome::Handled(Vec::new());
                }
                if key.code == KeyCode::Backspace && !key.modifiers.contains(KeyModifiers::ALT) {
                    return DispatchOutcome::Handled(self.search_backspace());
                }
                if let KeyCode::Char(ch) = key.code
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    return DispatchOutcome::Handled(self.search_push_char(ch));
                }
                DispatchOutcome::Handled(Vec::new())
            }
        }
    }

    fn lookup_action(&self, key: KeyStroke) -> Option<Action> {
        if self.vim.enabled() {
            self.keymap.resolve(&VIM_LOOKUP_CONTEXTS, key)
        } else {
            self.keymap.resolve(&DEFAULT_LOOKUP_CONTEXTS, key)
        }
    }

    fn lookup_action_without_extension_hints(&self, key: KeyStroke) -> Option<Action> {
        if self.vim.enabled() {
            self.keymap
                .resolve_without_extension_hints(&VIM_LOOKUP_CONTEXTS, key)
        } else {
            self.keymap
                .resolve_without_extension_hints(&DEFAULT_LOOKUP_CONTEXTS, key)
        }
    }

    fn dispatch_main_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if self.vim.enabled() {
            match self.vim.mode() {
                VimMode::Insert => return self.dispatch_vim_insert_key(key),
                VimMode::Visual | VimMode::VisualLine => {
                    if plain_escape(key) {
                        let (vim, composer) = (&mut self.vim, &mut self.composer);
                        vim.escape(composer.editor_mut());
                        self.sync_palette();
                        let effects = self.sync_mentions();
                        return DispatchOutcome::Handled(effects);
                    }
                }
                VimMode::Normal => {
                    if plain_escape(key) && self.vim.has_pending() {
                        let (vim, composer) = (&mut self.vim, &mut self.composer);
                        vim.escape(composer.editor_mut());
                        return DispatchOutcome::Handled(Vec::new());
                    }
                }
            }
        }
        match self.lookup_action(key) {
            Some(action) => {
                let effects = self.perform_action(action, key);
                if self.vim.enabled() {
                    self.vim.reconcile(self.composer.editor_mut());
                }
                DispatchOutcome::Handled(effects)
            }
            None => {
                if self.vim.enabled() {
                    let (handled, effects) = self.handle_vim_normal_edit(key);
                    if handled {
                        DispatchOutcome::Handled(effects)
                    } else {
                        DispatchOutcome::Declined
                    }
                } else {
                    let (handled, effects) = self.delegate_edit(key);
                    if handled {
                        DispatchOutcome::Handled(effects)
                    } else {
                        DispatchOutcome::Declined
                    }
                }
            }
        }
    }

    fn dispatch_vim_insert_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        let prepare = {
            let (vim, composer) = (&mut self.vim, &mut self.composer);
            vim.prepare_insert_key(key, composer.editor_mut())
        };
        match prepare {
            InsertPrepare::Buffered => return DispatchOutcome::Handled(Vec::new()),
            InsertPrepare::Exit => {
                self.sync_palette();
                let effects = self.sync_mentions();
                return DispatchOutcome::Handled(effects);
            }
            InsertPrepare::Continue => {}
        }
        // Insert Enter inserts a newline; Normal Enter keeps the Submit action.
        if key.code == KeyCode::Enter && key.modifiers == KeyModifiers::NONE {
            {
                let (vim, composer) = (&mut self.vim, &mut self.composer);
                vim.insert_newline(composer.editor_mut());
            }
            self.sync_palette();
            let effects = self.sync_mentions();
            return DispatchOutcome::Handled(effects);
        }
        if let Some(action) = self.lookup_action_without_extension_hints(key) {
            let effects = self.perform_action(action, key);
            if self.vim.enabled() {
                self.vim.reconcile(self.composer.editor_mut());
            }
            return DispatchOutcome::Handled(effects);
        }
        let (_handled, effects) = self.handle_vim_insert_edit(key);
        DispatchOutcome::Handled(effects)
    }

    fn handle_vim_insert_edit(&mut self, key: KeyStroke) -> (bool, Vec<Effect>) {
        let width = self.composer_width();
        let handled = {
            let (vim, composer) = (&mut self.vim, &mut self.composer);
            vim.handle_insert_key(key, composer.editor_mut(), width)
        };
        let mut effects = Vec::new();
        if handled {
            self.sync_palette();
            effects.extend(self.sync_mentions());
        }
        (handled, effects)
    }

    fn handle_vim_normal_edit(&mut self, key: KeyStroke) -> (bool, Vec<Effect>) {
        let handled = {
            let (vim, composer) = (&mut self.vim, &mut self.composer);
            vim.handle_normal_key(key, composer.editor_mut()).handled
        };
        let mut effects = Vec::new();
        if handled {
            self.sync_palette();
            effects.extend(self.sync_mentions());
        }
        (handled, effects)
    }

    fn perform_action(&mut self, action: Action, key: KeyStroke) -> Vec<Effect> {
        match action {
            Action::FindInTranscript => self.open_search(),
            Action::Quit => {
                self.quit = true;
                vec![Effect::Quit]
            }
            Action::ClearOrQuit => self.handle_ctrl_c(),
            Action::ToggleTools => {
                self.options.tools_expanded = !self.options.tools_expanded;
                if self.terminal_mode == crate::term::TerminalMode::Inline {
                    let state = if self.options.tools_expanded {
                        "expanded"
                    } else {
                        "collapsed"
                    };
                    self.status_hint = Some(format!(
                        "tools {state} (new output only; Alt+I or /display fullscreen for history)"
                    ));
                }
                Vec::new()
            }
            Action::ToggleThinking => {
                self.options.thinking_visible = !self.options.thinking_visible;
                Vec::new()
            }
            Action::Help => {
                let effects = self.file_search.reset();
                self.open_help();
                effects
            }
            Action::ToggleChildPanel => self.toggle_child_panel(),
            Action::PromoteSidePanel => self.promote_side_panel(),
            Action::JumpPendingApproval => self.jump_pending_approval(None),
            Action::ToggleAgentStrip => self.toggle_or_focus_agent_strip(),
            Action::Cancel => {
                if self.close_side_panel() {
                    Vec::new()
                } else if self.running {
                    vec![Effect::Cancel]
                } else {
                    self.palette.reset();
                    self.triggers.reset();
                    self.command_completion.reset();
                    self.file_search.reset()
                }
            }
            Action::Submit => self.submit(false),
            Action::FollowUp => self.submit(true),
            Action::Newline => {
                if self.vim.enabled() && self.vim.mode() == VimMode::Insert {
                    let (vim, composer) = (&mut self.vim, &mut self.composer);
                    vim.insert_newline(composer.editor_mut());
                } else {
                    self.composer.newline();
                    self.vim.note_non_vim_edit(self.composer.editor_mut());
                }
                self.sync_palette();
                self.sync_mentions()
            }
            Action::ScrollUp => {
                let rows = self.page_rows();
                if self.side_panel_visible() {
                    if let Some(panel) = self.side_panel.as_mut() {
                        panel.transcript.scroll_up(rows);
                    }
                    Vec::new()
                } else if self.terminal_mode == crate::term::TerminalMode::Inline {
                    if self.transcript.viewport_total() <= self.transcript.viewport_height() {
                        self.request_history_with_hint()
                    } else {
                        self.transcript.scroll_up(rows);
                        if self.transcript.viewport_offset() == 0 {
                            self.request_history_with_hint()
                        } else {
                            Vec::new()
                        }
                    }
                } else {
                    self.transcript.scroll_up(rows);
                    if self.transcript.viewport_offset() == 0 {
                        self.request_history()
                    } else {
                        Vec::new()
                    }
                }
            }
            Action::ScrollDown => {
                let rows = self.page_rows();
                if self.side_panel_visible() {
                    if let Some(panel) = self.side_panel.as_mut() {
                        panel.transcript.scroll_down(rows);
                    }
                } else {
                    self.transcript.scroll_down(rows);
                }
                Vec::new()
            }
            Action::ScrollTop => {
                if self.composer.is_empty() {
                    if self.side_panel_visible() {
                        if let Some(panel) = self.side_panel.as_mut() {
                            panel.transcript.scroll_top();
                        }
                        Vec::new()
                    } else if self.terminal_mode == crate::term::TerminalMode::Inline {
                        self.request_history_with_hint()
                    } else {
                        self.transcript.scroll_top();
                        self.request_history()
                    }
                } else {
                    self.perform_edit_fallback(action, key).1
                }
            }
            Action::InspectToolArtifact => self.open_truncated_tool_artifact(None),
            Action::ScrollBottom => {
                if self.composer.is_empty() {
                    if self.side_panel_visible() {
                        if let Some(panel) = self.side_panel.as_mut() {
                            panel.transcript.scroll_bottom();
                        }
                    } else {
                        self.transcript.scroll_bottom();
                    }
                    Vec::new()
                } else {
                    self.perform_edit_fallback(action, key).1
                }
            }
            Action::HistoryPrev => {
                if self.composer.is_empty() || self.composer.history_index().is_some() {
                    let mut effects = Vec::new();
                    if self.composer.history_prev() {
                        self.vim.note_non_vim_edit(self.composer.editor_mut());
                        self.sync_palette();
                        effects.extend(self.sync_mentions());
                    }
                    effects
                } else {
                    self.perform_edit_fallback(action, key).1
                }
            }
            Action::HistoryNext => {
                if self.composer.is_empty() || self.composer.history_index().is_some() {
                    let mut effects = Vec::new();
                    if self.composer.history_next() {
                        self.vim.note_non_vim_edit(self.composer.editor_mut());
                        self.sync_palette();
                        effects.extend(self.sync_mentions());
                        return effects;
                    }
                    if self.composer.is_empty() && self.agent_strip_visible() {
                        self.focus_agent_strip();
                    }
                    effects
                } else if key.code == KeyCode::Down
                    && key.modifiers == KeyModifiers::NONE
                    && self.agent_strip_visible()
                    && self.composer_on_last_line()
                {
                    self.focus_agent_strip();
                    Vec::new()
                } else {
                    self.perform_edit_fallback(action, key).1
                }
            }
            Action::Complete => Vec::new(),
            Action::ToggleVim => {
                let enabled = self.vim.toggle();
                self.status_hint = Some(format!("vim: {}", if enabled { "on" } else { "off" }));
                Vec::new()
            }
            Action::OpenExternalEditor => vec![Effect::OpenExternalEditor],
            Action::EnterSelectMode => self.enter_select_mode(),
            Action::CopySelection => self.copy_selection(),
            Action::QuoteSelection => self.quote_selection(),
            Action::Suspend => {
                if self.composer.is_empty() {
                    vec![Effect::Suspend]
                } else {
                    self.perform_edit_fallback(action, key).1
                }
            }
            Action::RunCommand(name) => self.dispatch_slash(&name, ""),
            // Context-specific palette and modal actions are consumed by their
            // own context handlers.
            _ => Vec::new(),
        }
    }

    /// Route action fallbacks that delegate to editing through the active Vim
    /// mode so arrows/Home/End stay motions in Normal mode and Insert capture
    /// stays consistent.
    fn perform_edit_fallback(&mut self, action: Action, key: KeyStroke) -> (bool, Vec<Effect>) {
        if !self.vim.enabled() {
            return self.delegate_edit(key);
        }
        match (self.vim.mode(), action) {
            (VimMode::Insert, _) => self.handle_vim_insert_edit(key),
            // Ctrl+Z keeps its existing undo fallback when the composer is
            // non-empty instead of being swallowed as an unbound Vim key.
            (_, Action::Suspend) => self.delegate_edit(key),
            _ => self.handle_vim_normal_edit(key),
        }
    }

    fn handle_ctrl_c(&mut self) -> Vec<Effect> {
        if !self.composer.is_empty() || !self.attachments.is_empty() {
            self.composer.clear();
            self.vim.after_external_change(self.composer.editor_mut());
            self.attachments.clear();
            self.palette.reset();
            self.triggers.reset();
            self.command_completion.reset();
            return self.file_search.reset();
        }
        if self.quit_armed {
            self.quit = true;
            return vec![Effect::Quit];
        }
        self.quit_armed = true;
        self.status_hint = Some("press Ctrl+C again to quit".to_string());
        Vec::new()
    }

    fn complete_palette(&mut self) {
        if let Some(completed) = self.palette.complete() {
            self.composer.set_text(&completed);
            self.vim.note_non_vim_edit(self.composer.editor_mut());
            self.sync_palette();
        }
    }

    fn dispatch_agent_strip_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if !self.agent_strip.focused {
            return DispatchOutcome::Declined;
        }
        let entries = self.agent_strip_entries();
        if entries.is_empty() {
            self.agent_strip.unfocus();
            return DispatchOutcome::Declined;
        }
        self.agent_strip.clamp(entries.len());
        if self.lookup_action(key) == Some(Action::ToggleAgentStrip) {
            self.agent_strip.unfocus();
            return DispatchOutcome::Handled(Vec::new());
        }
        match key.code {
            KeyCode::Esc => {
                self.agent_strip.unfocus();
                DispatchOutcome::Handled(Vec::new())
            }
            KeyCode::Up | KeyCode::Char('k') if key.modifiers == KeyModifiers::NONE => {
                if self.agent_strip.selected == 0 {
                    self.agent_strip.unfocus();
                } else {
                    self.agent_strip.selected -= 1;
                    self.agent_strip.sync_scroll(entries.len());
                }
                DispatchOutcome::Handled(Vec::new())
            }
            KeyCode::Down | KeyCode::Char('j') if key.modifiers == KeyModifiers::NONE => {
                if self.agent_strip.selected + 1 < entries.len() {
                    self.agent_strip.selected += 1;
                    self.agent_strip.sync_scroll(entries.len());
                }
                DispatchOutcome::Handled(Vec::new())
            }
            KeyCode::Enter if key.modifiers == KeyModifiers::NONE => {
                let selected = self.agent_strip.selected;
                DispatchOutcome::Handled(self.activate_agent_strip_index(selected))
            }
            _ => DispatchOutcome::Declined,
        }
    }

    pub(super) fn delegate_edit(&mut self, key: KeyStroke) -> (bool, Vec<Effect>) {
        let width = self.composer_width();
        let handled = self.composer.handle_edit_key(key, width);
        let mut effects = Vec::new();
        if handled {
            self.vim.reconcile(self.composer.editor_mut());
            self.sync_palette();
            effects.extend(self.sync_mentions());
        }
        (handled, effects)
    }

    pub(super) fn page_rows(&self) -> usize {
        self.viewport_height.saturating_sub(1).max(1)
    }
}

fn plain_escape(key: KeyStroke) -> bool {
    key.code == KeyCode::Esc && key.modifiers == KeyModifiers::NONE
}
