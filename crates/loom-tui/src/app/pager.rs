//! Full-transcript pager state transitions (`Alt+T` / `/transcript`).
//!
//! Opens a temporary alternate-screen viewer in inline mode (or an expanded
//! viewer overlay in fullscreen mode) with all tool outputs and thinking
//! blocks expanded, search enabled, and keyboard selection/copy available.
//! Exiting restores the previous render options and returns cleanly to the
//! inline live region.

use crossterm::event::{KeyCode, KeyModifiers};

use crate::action::Action;
use crate::input::KeyStroke;
use crate::keymap::Context;
use crate::term::TerminalMode;

use super::dispatch::DispatchOutcome;
use super::effects::Effect;
use super::state::AppState;

impl AppState {
    /// True when fullscreen-only transcript capabilities (search, selection,
    /// copy) are available — either in native fullscreen or inside the
    /// temporary alt-screen transcript pager.
    pub(crate) fn has_fullscreen_transcript(&self) -> bool {
        self.terminal_mode == TerminalMode::Fullscreen || self.transcript_pager_active
    }

    /// Enter the temporary transcript pager, expanding tools and thinking.
    pub(crate) fn open_transcript_pager(&mut self, start_search: bool) -> Vec<Effect> {
        let mut effects = Vec::new();
        if !self.transcript_pager_active {
            self.transcript_pager_saved_options = Some(self.options);
            self.options.tools_expanded = true;
            self.options.thinking_visible = true;
            self.transcript.clear_tool_overrides();
            self.transcript.clear_thinking_overrides();
            self.transcript_pager_active = true;
            self.palette.reset();
            self.command_completion.reset();
            effects.extend(self.reset_file_search());
            self.disarm_quit();
            self.status_hint = None;
            if self.terminal_mode == TerminalMode::Inline {
                effects.push(Effect::SetTranscriptPager(true));
            }
        }
        if start_search {
            effects.extend(self.open_search());
        }
        effects
    }

    /// Exit the temporary transcript pager and restore prior render options.
    pub(crate) fn close_transcript_pager(&mut self) -> Vec<Effect> {
        if !self.transcript_pager_active {
            return Vec::new();
        }
        self.transcript_pager_active = false;
        self.close_search();
        self.clear_selection();
        if let Some(saved) = self.transcript_pager_saved_options.take() {
            self.options = saved;
            self.transcript.clear_tool_overrides();
            self.transcript.clear_thinking_overrides();
        }
        if self.terminal_mode == TerminalMode::Inline {
            vec![Effect::SetTranscriptPager(false)]
        } else {
            Vec::new()
        }
    }

    /// Toggle the transcript pager open or closed.
    pub(crate) fn toggle_transcript_pager(&mut self) -> Vec<Effect> {
        if self.transcript_pager_active {
            self.close_transcript_pager()
        } else {
            self.open_transcript_pager(false)
        }
    }

    /// Handle keys while the temporary transcript pager is active.
    ///
    /// Modals, search, and select mode run ahead of this handler, so reaching
    /// it means the user is browsing the expanded transcript directly.
    pub(super) fn dispatch_transcript_pager_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if !self.transcript_pager_active {
            return DispatchOutcome::Declined;
        }
        let action = self
            .keymap
            .resolve_without_extension_hints(&[Context::Transcript, Context::Global], key);
        if matches!(action, Some(Action::OpenTranscriptPager | Action::Cancel)) {
            return DispatchOutcome::Handled(self.close_transcript_pager());
        }
        if matches!(action, Some(Action::FindInTranscript)) {
            return DispatchOutcome::Handled(self.open_search());
        }
        if matches!(action, Some(Action::EnterSelectMode)) {
            return DispatchOutcome::Handled(self.enter_select_mode());
        }
        if matches!(action, Some(Action::CopySelection)) {
            return DispatchOutcome::Handled(self.copy_selection());
        }
        if matches!(action, Some(Action::Quit)) {
            self.quit = true;
            return DispatchOutcome::Handled(vec![Effect::Quit]);
        }
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if no_ctrl_alt => {
                DispatchOutcome::Handled(self.close_transcript_pager())
            }
            KeyCode::Char('v') if no_ctrl_alt => DispatchOutcome::Handled(self.enter_select_mode()),
            KeyCode::Char('y') if no_ctrl_alt => DispatchOutcome::Handled(self.copy_selection()),
            KeyCode::Up | KeyCode::Char('k') if no_ctrl_alt => {
                self.transcript.scroll_up(1);
                DispatchOutcome::Handled(self.maybe_prefetch_history())
            }
            KeyCode::Down | KeyCode::Char('j') if no_ctrl_alt => {
                self.transcript.scroll_down(1);
                DispatchOutcome::Handled(Vec::new())
            }
            KeyCode::PageUp if no_ctrl_alt => {
                let rows = self.page_rows();
                self.transcript.scroll_up(rows);
                DispatchOutcome::Handled(self.maybe_prefetch_history())
            }
            KeyCode::PageDown if no_ctrl_alt => {
                let rows = self.page_rows();
                self.transcript.scroll_down(rows);
                DispatchOutcome::Handled(Vec::new())
            }
            KeyCode::Home | KeyCode::Char('g') if no_ctrl_alt => {
                self.transcript.scroll_top();
                DispatchOutcome::Handled(self.request_history())
            }
            KeyCode::End | KeyCode::Char('G') if no_ctrl_alt => {
                self.transcript.scroll_bottom();
                DispatchOutcome::Handled(Vec::new())
            }
            KeyCode::Char('[') if no_ctrl_alt => {
                self.jump_transcript_cell(false, super::selection::is_user_prompt_cell);
                DispatchOutcome::Handled(Vec::new())
            }
            KeyCode::Char(']') if no_ctrl_alt => {
                self.jump_transcript_cell(true, super::selection::is_user_prompt_cell);
                DispatchOutcome::Handled(Vec::new())
            }
            _ => DispatchOutcome::Handled(Vec::new()),
        }
    }
}
