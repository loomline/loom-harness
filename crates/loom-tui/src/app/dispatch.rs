//! Context-aware key dispatch.
//!
//! Contexts run in fixed precedence order: modal capture, palette completion,
//! then the main composer/transcript/global resolution. A handler that declines
//! (`DispatchOutcome::Declined`) must return before mutating state so the next
//! context sees an unchanged application state.

use std::time::Instant;

use crossterm::event::{KeyCode, KeyModifiers};

use crate::action::{Action, ModalAction};
use crate::input::{DEFAULT_LOOKUP_CONTEXTS, KeyStroke};
use crate::keymap::Context;
use crate::vim::{InsertPrepare, VimMode};

use super::effects::Effect;
use super::modal_keys::ModalKeyOutcome;
use super::state::AppState;

#[path = "dispatch_complete.rs"]
mod complete;

use complete::clamped_page_delta;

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
            effects.extend(self.reset_file_search());
        }
        let clears_or_quits = self.lookup_action(key) == Some(Action::ClearOrQuit);
        if !clears_or_quits {
            self.disarm_quit();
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
        let handlers: [fn(&mut AppState, KeyStroke) -> DispatchOutcome; 10] = [
            Self::dispatch_modal_key,
            Self::dispatch_history_search_key,
            Self::dispatch_palette_key,
            Self::dispatch_command_complete_key,
            Self::dispatch_file_palette_key,
            Self::dispatch_search_key,
            Self::dispatch_select_key,
            Self::dispatch_transcript_pager_key,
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
        let action = self.keymap.resolve_modal(key);
        self.dispatch_modal_action(key, action)
    }

    pub(super) fn dispatch_modal_action(
        &mut self,
        key: KeyStroke,
        action: Option<ModalAction>,
    ) -> DispatchOutcome {
        if let Some(effects) = self.try_quick_switch_approval(key) {
            return DispatchOutcome::Handled(effects);
        }
        let width = self.modal_content_width();
        let approval_recorder = self.capabilities.approval_recorder;
        let now = Instant::now();
        let outcome = {
            let Some(modal) = self.modals.top_mut() else {
                return DispatchOutcome::Declined;
            };
            modal.handle_key_at(key, action, width, approval_recorder, now)
        };
        let mut settings_effects = self.apply_pending_settings_changes();
        match outcome {
            ModalKeyOutcome::None => DispatchOutcome::Handled(settings_effects),
            ModalKeyOutcome::Effect(effect) => {
                let guarded = self.guard_read_only_modal_effects(vec![effect]);
                settings_effects.extend(self.apply_modal_effect_list(guarded));
                DispatchOutcome::Handled(settings_effects)
            }
            ModalKeyOutcome::Effects(more) => {
                let guarded = self.guard_read_only_modal_effects(more);
                settings_effects.extend(self.apply_modal_effect_list(guarded));
                DispatchOutcome::Handled(settings_effects)
            }
            ModalKeyOutcome::Warning(message) => {
                self.status_hint = Some(message.clone());
                self.transcript
                    .push_notice(message, crate::transcript::NoticeLevel::Warning);
                DispatchOutcome::Handled(settings_effects)
            }
            ModalKeyOutcome::Minimize => {
                if let Some(modal) = self.modals.pop() {
                    if let Some(interaction) = modal.interaction() {
                        self.record_child_pending_approval(interaction);
                        self.status_hint = Some(
                            "approval minimized — press a in agent strip to review".to_string(),
                        );
                    }
                    self.cleanup_closed_modal(&modal);
                    self.advance_interaction_queue();
                }
                DispatchOutcome::Handled(Vec::new())
            }
            ModalKeyOutcome::Close => {
                if let Some(modal) = self.modals.pop() {
                    self.cleanup_closed_modal(&modal);
                }
                DispatchOutcome::Handled(Vec::new())
            }
            ModalKeyOutcome::PreviewTheme(name) => {
                self.set_theme_name(name);
                DispatchOutcome::Handled(Vec::new())
            }
            ModalKeyOutcome::CloseWithTheme { name, confirmed } => {
                if let Some(modal) = self.modals.pop() {
                    self.cleanup_closed_modal(&modal);
                }
                self.set_theme_name(name.clone());
                if confirmed {
                    self.mark_preferences_dirty();
                    if let Some(label) = name {
                        self.status_hint = Some(format!("theme: {label}"));
                    }
                }
                DispatchOutcome::Handled(Vec::new())
            }
            ModalKeyOutcome::CloseWith(effect) => {
                let closed_interaction = if let Some(modal) = self.modals.pop() {
                    let was_interaction = modal.interaction().is_some();
                    match &effect {
                        Effect::ResolveInteraction {
                            interaction_id,
                            resolution: loom_app_client::InteractionResolution::Answered { .. },
                            ..
                        } => {
                            self.clear_ask_user_draft(interaction_id);
                        }
                        Effect::ResolveInteraction {
                            resolution: loom_app_client::InteractionResolution::Denied { .. },
                            ..
                        } => {
                            self.preserve_ask_user_draft(&modal);
                        }
                        _ => {}
                    }
                    let keep_pending_ext_ui = match &effect {
                        Effect::ExtensionUiResolve { request_id, .. }
                            if matches!(
                                &modal,
                                super::modals::Modal::ExtensionUi {
                                    request_id: modal_id,
                                    ..
                                } if modal_id == request_id
                            ) =>
                        {
                            if let Some(pending) = self.pending_extension_ui.get_mut(request_id) {
                                pending.cancelling = true;
                            }
                            true
                        }
                        _ => false,
                    };
                    if !keep_pending_ext_ui {
                        self.cleanup_closed_modal(&modal);
                    }
                    was_interaction
                } else {
                    false
                };
                if closed_interaction {
                    self.advance_interaction_queue();
                }
                if self.read_only
                    && let Some(label) = complete::read_only_effect_label(&effect)
                {
                    settings_effects.extend(self.reject_read_only(label));
                    return DispatchOutcome::Handled(settings_effects);
                }
                if let Effect::JumpPendingApproval(target) = effect {
                    return DispatchOutcome::Handled(self.jump_pending_approval(target.as_deref()));
                }
                settings_effects.push(effect);
                DispatchOutcome::Handled(settings_effects)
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
            Some(Action::ScrollUp) => {
                let delta = clamped_page_delta(
                    self.palette.selected_index(),
                    self.palette.matches().len(),
                    false,
                );
                self.palette.move_selection(delta);
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::ScrollDown) => {
                let delta = clamped_page_delta(
                    self.palette.selected_index(),
                    self.palette.matches().len(),
                    true,
                );
                self.palette.move_selection(delta);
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
                let effects = self.complete_palette();
                DispatchOutcome::Handled(effects)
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
            Some(Action::ScrollUp) => {
                let delta = clamped_page_delta(
                    self.command_completion.selected_index(),
                    self.command_completion.items().len(),
                    false,
                );
                self.command_completion.move_selection(delta);
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::ScrollDown) => {
                let delta = clamped_page_delta(
                    self.command_completion.selected_index(),
                    self.command_completion.items().len(),
                    true,
                );
                self.command_completion.move_selection(delta);
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteAccept) => {
                if self.should_submit_exact_mode_completion(key) {
                    self.command_completion.reset();
                    return DispatchOutcome::Declined;
                }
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
                let effects = self.dismiss_file_search();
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
            Some(Action::ScrollUp) if total > 0 => {
                let delta = clamped_page_delta(self.triggers.selected_index(), total, false);
                self.triggers.move_selection(delta, total);
                self.sync_mention_selection();
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::ScrollDown) if total > 0 => {
                let delta = clamped_page_delta(self.triggers.selected_index(), total, true);
                self.triggers.move_selection(delta, total);
                self.sync_mention_selection();
                DispatchOutcome::Handled(Vec::new())
            }
            Some(Action::PaletteAccept) if total > 0 => {
                let effects = if self.file_search.is_unprefixed() {
                    self.accept_unprefixed_path_completion()
                } else {
                    self.accept_unified_mention()
                };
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
        if key.code == KeyCode::Char('?')
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && self.composer.is_empty()
            && self.modals.is_empty()
            && !self.search.is_active()
            && !self.history_search.is_active()
        {
            let effects = self.reset_file_search();
            self.open_help();
            return DispatchOutcome::Handled(effects);
        }
        match self.lookup_action(key) {
            Some(Action::HistorySearch)
                if self.vim.enabled() && self.vim.mode() != VimMode::Insert && is_ctrl_r(key) =>
            {
                let (_, effects) = self.handle_vim_normal_edit(key);
                DispatchOutcome::Handled(effects)
            }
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
            composer.edit_editor(|editor| vim.prepare_insert_key(key, editor))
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
                composer.edit_editor(|editor| vim.insert_newline(editor));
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
        if key.code == KeyCode::Backspace
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && self.composer.is_empty()
            && self.remove_last_attachment()
        {
            return (true, Vec::new());
        }
        let width = self.composer_width();
        let handled = {
            let (vim, composer) = (&mut self.vim, &mut self.composer);
            composer.edit_editor(|editor| vim.handle_insert_key(key, editor, width))
        };
        let mut effects = Vec::new();
        if handled {
            self.record_composer_key_at(Instant::now());
            self.sync_palette();
            effects.extend(self.sync_mentions());
        }
        (handled, effects)
    }

    fn handle_vim_normal_edit(&mut self, key: KeyStroke) -> (bool, Vec<Effect>) {
        let handled = {
            let (vim, composer) = (&mut self.vim, &mut self.composer);
            composer.edit_editor(|editor| vim.handle_normal_key(key, editor).handled)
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
                if !self.composer.is_empty() && self.modals.is_empty() {
                    let del = KeyStroke::new(KeyCode::Delete, KeyModifiers::NONE);
                    if self.vim.enabled() && self.vim.mode() != VimMode::Insert {
                        if self.composer.delete() {
                            self.vim.note_non_vim_edit(self.composer.editor_mut());
                            self.sync_palette();
                            self.sync_mentions()
                        } else {
                            Vec::new()
                        }
                    } else if self.vim.enabled() {
                        self.handle_vim_insert_edit(del).1
                    } else {
                        self.delegate_edit(del).1
                    }
                } else {
                    self.quit = true;
                    vec![Effect::Quit]
                }
            }
            Action::ClearOrQuit => self.handle_ctrl_c(),
            Action::ToggleTools => {
                self.options.tools_expanded = !self.options.tools_expanded;
                self.transcript.clear_tool_overrides();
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
            Action::ToggleFocusedCell => {
                let target = self
                    .select_mode
                    .is_active()
                    .then(|| self.select_mode.cursor().map(|point| point.cell_id))
                    .flatten()
                    .filter(|&id| self.transcript.is_cell_collapsible(id))
                    .or_else(|| self.transcript.last_collapsible_cell());
                if let Some(cell_id) = target {
                    self.transcript.toggle_cell_expanded(cell_id, self.options);
                }
                Vec::new()
            }
            Action::OpenTranscriptPager => self.toggle_transcript_pager(),
            Action::ToggleThinking => {
                self.options.thinking_visible = !self.options.thinking_visible;
                self.transcript.clear_thinking_overrides();
                Vec::new()
            }
            Action::Help => {
                let effects = self.reset_file_search();
                self.open_help();
                effects
            }
            Action::ToggleChildPanel => self.toggle_child_panel(),
            Action::PromoteSidePanel => self.promote_side_panel(),
            Action::JumpPendingApproval => self.jump_pending_approval(None),
            Action::ToggleAgentStrip => self.toggle_or_focus_agent_strip(),
            Action::OpenTasks => self.open_tasks_modal(),
            Action::Cancel => {
                if self.close_side_panel() {
                    Vec::new()
                } else if self.session_busy() && self.read_only {
                    self.reject_read_only("cancel")
                } else if self.session_busy() {
                    vec![Effect::Cancel]
                } else {
                    self.persistent_alert = None;
                    self.palette.reset();
                    self.triggers.reset();
                    self.command_completion.reset();
                    self.reset_file_search()
                }
            }
            Action::Submit => self.submit(false),
            Action::FollowUp => self.submit(true),
            Action::DequeueLastInput => self.request_dequeue_last_input(),
            Action::Newline => {
                if self.vim.enabled() && self.vim.mode() == VimMode::Insert {
                    let (vim, composer) = (&mut self.vim, &mut self.composer);
                    composer.edit_editor(|editor| vim.insert_newline(editor));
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
                    self.maybe_prefetch_history()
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
            Action::Complete => self.handle_complete_key(),
            Action::CyclePermissionMode => {
                if self.read_only {
                    return self.reject_read_only("set permission mode");
                }
                if !self.method_supported(loom_app_client::methods::SESSION_SET_PERMISSION_MODE) {
                    return Vec::new();
                }
                match super::permission_modes::next_cycle_mode(
                    &self.capabilities,
                    self.info.permission_mode.as_deref(),
                ) {
                    Some(next) => vec![Effect::SetPermissionMode {
                        mode: next,
                        quick_switch_id: None,
                    }],
                    None => Vec::new(),
                }
            }
            Action::HistorySearch => self.open_history_search(),
            Action::RemoveLastAttachment if self.composer.is_empty() => {
                self.remove_last_attachment();
                Vec::new()
            }
            Action::RemoveLastAttachment => {
                let alt_bs = KeyStroke::new(KeyCode::Backspace, KeyModifiers::ALT);
                if self.vim.enabled() && self.vim.mode() == VimMode::Insert {
                    self.handle_vim_insert_edit(alt_bs).1
                } else if self.composer.kill_prev_word() {
                    self.record_composer_key_at(Instant::now());
                    self.vim.note_non_vim_edit(self.composer.editor_mut());
                    self.sync_palette();
                    self.sync_mentions()
                } else {
                    Vec::new()
                }
            }
            Action::PasteClipboardImage => {
                if self.read_only {
                    return self.reject_read_only("paste image");
                }
                if !self.capabilities.attachments
                    || !self
                        .capabilities
                        .media
                        .contains(&loom_app_client::MediaKind::Image)
                {
                    self.status_hint =
                        Some("image attachments are not supported by this server".to_string());
                    Vec::new()
                } else {
                    vec![Effect::PasteClipboardImage]
                }
            }
            Action::ToggleVim => {
                let enabled = self.vim.toggle();
                self.mark_preferences_dirty();
                self.status_hint = Some(format!("vim: {}", if enabled { "on" } else { "off" }));
                Vec::new()
            }
            Action::OpenExternalEditor => vec![Effect::OpenExternalEditor],
            Action::EnterSelectMode => self.enter_select_mode(),
            Action::CopySelection => self.copy_selection(),
            Action::QuoteSelection => self.quote_selection(),
            Action::JumpPrevPrompt => {
                self.jump_transcript_cell(false, super::selection::is_user_prompt_cell);
                Vec::new()
            }
            Action::JumpNextPrompt => {
                self.jump_transcript_cell(true, super::selection::is_user_prompt_cell);
                Vec::new()
            }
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
        self.handle_ctrl_c_at(Instant::now())
    }

    pub(crate) fn handle_ctrl_c_at(&mut self, now: Instant) -> Vec<Effect> {
        // Tier 1: copy and clear an active transcript selection.
        if !self.selection.is_empty() {
            let text = self.extract_selection_text();
            self.clear_selection();
            if !text.is_empty() {
                self.disarm_quit();
                self.status_hint = Some("copied selection".to_string());
                return vec![Effect::CopySelection(text)];
            }
        }
        // Tier 2: clear non-empty composer or pending attachments.
        if !self.composer.is_empty() || !self.attachments.is_empty() {
            self.disarm_quit();
            self.composer.clear();
            self.vim.after_external_change(self.composer.editor_mut());
            self.attachments.clear();
            self.palette.reset();
            self.triggers.reset();
            self.command_completion.reset();
            return self.reset_file_search();
        }
        // Tier 3: cancel an active running turn, compaction, or server command.
        if self.session_busy() && !self.read_only {
            self.disarm_quit();
            self.status_hint = Some(if self.running {
                "cancelling turn...".to_string()
            } else {
                "cancelling...".to_string()
            });
            return vec![Effect::Cancel];
        }
        // Tier 4: double-tap quit within QUIT_ARM_TIMEOUT.
        if self.quit_arm_active_at(now) {
            self.quit = true;
            return vec![Effect::Quit];
        }
        self.arm_quit_at(now);
        self.status_hint = Some(if self.session_busy() {
            "read-only: cancel disabled; press Ctrl+C again within 2s to quit".to_string()
        } else {
            super::state::QUIT_ARM_HINT.to_string()
        });
        Vec::new()
    }

    pub(super) fn complete_palette(&mut self) -> Vec<Effect> {
        if let Some(completed) = self.palette.complete() {
            self.composer.set_text(&completed);
            self.vim.note_non_vim_edit(self.composer.editor_mut());
            self.sync_palette();
            return self.sync_mentions();
        }
        Vec::new()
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
            KeyCode::Char(ch) if key.modifiers == KeyModifiers::NONE => {
                let entry = &entries[self.agent_strip.selected];
                match ch.to_ascii_lowercase() {
                    'x' if !entry.is_main
                        && matches!(
                            entry.state,
                            Some(loom_app_client::SubsessionState::Running)
                        ) =>
                    {
                        if self.read_only {
                            return DispatchOutcome::Handled(
                                self.reject_read_only("cancel session"),
                            );
                        }
                        DispatchOutcome::Handled(vec![Effect::CancelSession(
                            entry.session_id.clone(),
                        )])
                    }
                    'a' => {
                        let target = (!entry.is_main).then_some(entry.session_id.as_str());
                        self.agent_strip.unfocus();
                        DispatchOutcome::Handled(self.jump_pending_approval(target))
                    }
                    'p' if !entry.is_main => DispatchOutcome::Handled(
                        self.open_side_panel_for(entry.session_id.clone(), true),
                    ),
                    'd' if !entry.is_main
                        && !matches!(
                            entry.state,
                            Some(loom_app_client::SubsessionState::Running)
                        )
                        && entry.pending_approvals == 0 =>
                    {
                        self.dismiss_subsession(&entry.session_id);
                        DispatchOutcome::Handled(Vec::new())
                    }
                    _ => DispatchOutcome::Declined,
                }
            }
            _ => DispatchOutcome::Declined,
        }
    }

    pub(super) fn delegate_edit(&mut self, key: KeyStroke) -> (bool, Vec<Effect>) {
        if key.code == KeyCode::Backspace
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && self.composer.is_empty()
            && self.remove_last_attachment()
        {
            return (true, Vec::new());
        }
        let width = self.composer_width();
        let handled = self.composer.handle_edit_key(key, width);
        let mut effects = Vec::new();
        if handled {
            self.record_composer_key_at(Instant::now());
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

fn is_ctrl_r(key: KeyStroke) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'r'))
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
