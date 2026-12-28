//! Optional host-injectable UI preference persistence hook.
//!
//! Captures user-toggled local display settings (`/vim`, `/theme`, `/diff`,
//! `/display`, `/display reflow`, `/verbose`, `/reveal`) without coupling
//! `loom-tui` to any filesystem layout. Secondary hosts can inject a custom
//! [`UiPreferencesStore`] via [`crate::RunOptions::with_preferences_store`] or
//! omit it to keep preferences session-local.

use crate::diff::DiffLayout;
use crate::term::{InlineReflowMode, TerminalMode};
use crate::transcript::StreamingRevealMode;

use super::state::AppState;

/// Serializable bundle of user-selectable local TUI preferences.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiPreferences {
    /// Whether composer Vim modal editing is enabled (`/vim`).
    pub vim: Option<bool>,
    /// Selected theme name (`/theme`).
    pub theme: Option<String>,
    /// Selected diff layout mode (`/diff`).
    pub diff_layout: Option<String>,
    /// Selected display mode (`/display fullscreen|inline`).
    pub terminal_mode: Option<String>,
    /// Selected inline reflow mode (`/display reflow off|nonmux|always`).
    pub inline_reflow: Option<String>,
    /// Whether verbose view (thinking & tools expanded) is enabled (`/verbose`).
    pub verbose: Option<bool>,
    /// Selected streaming reveal mode (`/reveal`).
    pub reveal_mode: Option<String>,
}

/// Host-injectable storage for persistent local TUI preferences.
pub trait UiPreferencesStore: Send + Sync {
    /// Load saved preferences on startup.
    fn load(&self) -> UiPreferences;
    /// Persist updated preferences after a user-initiated display change.
    fn save(&self, prefs: &UiPreferences);
}

impl AppState {
    /// Snapshot the current user-selectable display preferences.
    pub fn snapshot_preferences(&self) -> UiPreferences {
        UiPreferences {
            vim: Some(self.vim.enabled()),
            theme: self.theme_name.clone(),
            diff_layout: Some(self.options.diff_layout.as_str().to_string()),
            terminal_mode: Some(self.terminal_mode.as_str().to_string()),
            inline_reflow: Some(self.inline_reflow_mode.as_str().to_string()),
            verbose: Some(self.options.thinking_visible && self.options.tools_expanded),
            reveal_mode: Some(self.transcript.reveal_mode().as_str().to_string()),
        }
    }

    /// Apply loaded preferences to this state, ignoring unknown values cleanly.
    pub fn apply_preferences(&mut self, prefs: &UiPreferences) {
        if let Some(enabled) = prefs.vim {
            self.vim.set_enabled(enabled);
            self.vim.reconcile(self.composer.editor_mut());
        }
        if let Some(theme) = prefs.theme.as_deref()
            && !theme.trim().is_empty()
        {
            self.set_theme_name(Some(theme.trim().to_string()));
        }
        if let Some(layout) = prefs.diff_layout.as_deref().and_then(DiffLayout::parse) {
            self.options.diff_layout = layout;
            self.transcript.invalidate_all();
        }
        if let Some(mode) = prefs.terminal_mode.as_deref().and_then(TerminalMode::parse) {
            self.terminal_mode = mode;
        }
        if let Some(reflow) = prefs
            .inline_reflow
            .as_deref()
            .and_then(InlineReflowMode::parse)
        {
            self.inline_reflow_mode = reflow;
        }
        if let Some(verbose) = prefs.verbose {
            self.options.thinking_visible = verbose;
            self.options.tools_expanded = verbose;
        }
        if let Some(reveal) = prefs
            .reveal_mode
            .as_deref()
            .and_then(StreamingRevealMode::parse)
        {
            self.transcript.set_reveal_mode(reveal);
        }
    }

    /// Mark preferences dirty so the runner persists them after this turn.
    pub(crate) fn mark_preferences_dirty(&mut self) {
        self.preferences_dirty = true;
    }

    /// Consume the dirty flag if preferences changed since the last save.
    pub(crate) fn take_preferences_dirty(&mut self) -> bool {
        std::mem::take(&mut self.preferences_dirty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_app_client::{SessionInfo, SessionStatus, Snapshot};

    fn test_state() -> AppState {
        AppState::from_snapshot(&Snapshot {
            session_id: "s1".to_string(),
            log_epoch: 1,
            seq: 0,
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
            messages: Vec::new(),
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
        })
    }

    #[test]
    fn preferences_roundtrip_and_ignore_unknown_values() {
        let mut state = test_state();
        state.apply_preferences(&UiPreferences {
            vim: Some(true),
            theme: Some("light".to_string()),
            diff_layout: Some("split".to_string()),
            terminal_mode: Some("inline".to_string()),
            inline_reflow: Some("nonmux".to_string()),
            verbose: Some(true),
            reveal_mode: Some("instant".to_string()),
        });
        assert!(state.vim.enabled());
        assert_eq!(state.theme_name.as_deref(), Some("light"));
        assert_eq!(state.options.diff_layout, DiffLayout::Split);
        assert_eq!(state.terminal_mode, TerminalMode::Inline);
        assert_eq!(state.inline_reflow_mode, InlineReflowMode::NonMux);
        assert!(state.options.thinking_visible);
        assert!(state.options.tools_expanded);
        assert_eq!(state.transcript.reveal_mode(), StreamingRevealMode::Instant);

        let snap = state.snapshot_preferences();
        assert_eq!(snap.vim, Some(true));
        assert_eq!(snap.theme.as_deref(), Some("light"));
        assert_eq!(snap.diff_layout.as_deref(), Some("split"));
        assert_eq!(snap.terminal_mode.as_deref(), Some("inline"));
        assert_eq!(snap.inline_reflow.as_deref(), Some("nonmux"));
        assert_eq!(snap.verbose, Some(true));
        assert_eq!(snap.reveal_mode.as_deref(), Some("instant"));

        state.apply_preferences(&UiPreferences {
            diff_layout: Some("invalid".to_string()),
            terminal_mode: Some("bogus".to_string()),
            inline_reflow: Some("maybe".to_string()),
            reveal_mode: Some("unknown".to_string()),
            ..UiPreferences::default()
        });
        assert_eq!(state.options.diff_layout, DiffLayout::Split);
        assert_eq!(state.terminal_mode, TerminalMode::Inline);
        assert_eq!(state.inline_reflow_mode, InlineReflowMode::NonMux);
        assert_eq!(state.transcript.reveal_mode(), StreamingRevealMode::Instant);
    }
}
