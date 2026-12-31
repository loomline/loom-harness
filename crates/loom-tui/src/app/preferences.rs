//! Optional host-injectable UI preference persistence hook.
//!
//! Captures user-toggled local display settings (`/vim`, `/theme`, `/diff`,
//! `/display`, `/display reflow`, `/verbose`, `/reveal`) without coupling
//! `loom-tui` to any filesystem layout. Secondary hosts can inject a custom
//! [`UiPreferencesStore`] via [`crate::RunOptions::with_preferences_store`] or
//! omit it to keep preferences session-local.

use serde::{Deserialize, Serialize};

use crate::diff::DiffLayout;
use crate::markdown::MermaidRenderMode;
use crate::term::{InlineReflowMode, TerminalMode};
use crate::theme::ThemePair;
use crate::transcript::StreamingRevealMode;

use super::state::AppState;
use super::tree::TreeFilterMode;

/// Canonical values accepted for [`UiPreferences::mermaid_mode`].
pub const VALID_MERMAID_MODES: &[&str] = &["off", "on", "streaming"];

/// Canonical values accepted for [`UiPreferences::tree_default_filter`].
pub const VALID_TREE_DEFAULT_FILTERS: &[&str] =
    &["default", "no-tools", "user-only", "labeled", "all"];

/// Canonical preference/settings string for a [`TreeFilterMode`].
pub(crate) fn tree_filter_as_str(mode: TreeFilterMode) -> &'static str {
    match mode {
        TreeFilterMode::Default => "default",
        TreeFilterMode::NoTools => "no-tools",
        TreeFilterMode::UserOnly => "user-only",
        TreeFilterMode::LabeledOnly => "labeled",
        TreeFilterMode::All => "all",
    }
}

/// Parse a preference/settings string into a [`TreeFilterMode`].
pub(crate) fn parse_tree_filter(value: &str) -> Option<TreeFilterMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "default" => Some(TreeFilterMode::Default),
        "no-tools" => Some(TreeFilterMode::NoTools),
        "user-only" | "user" => Some(TreeFilterMode::UserOnly),
        "labeled" | "labeled-only" => Some(TreeFilterMode::LabeledOnly),
        "all" => Some(TreeFilterMode::All),
        _ => None,
    }
}

/// Serializable bundle of user-selectable local TUI preferences.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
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
    /// Preferred theme name for light terminal backgrounds.
    pub light_theme: Option<String>,
    /// Preferred theme name for dark terminal backgrounds.
    pub dark_theme: Option<String>,
    /// Mermaid diagram rendering mode (`"off"`, `"on"`, or `"streaming"`).
    pub mermaid_mode: Option<String>,
    /// Whether inline raster images are shown when supported by the terminal.
    pub show_inline_images: Option<bool>,
    /// Whether the transcript scrollbar stays visible instead of auto-hiding.
    pub always_show_scrollbar: Option<bool>,
    /// Whether link URLs are always rendered inline.
    pub show_link_urls: Option<bool>,
    /// Default filter mode for the session tree picker.
    pub tree_default_filter: Option<String>,
}

impl UiPreferences {
    /// Resolve the configured light/dark [`ThemePair`], falling back to
    /// `"light"` and `"dark"` when absent or blank.
    pub fn theme_pair(&self) -> ThemePair {
        ThemePair::from_options(self.light_theme.as_deref(), self.dark_theme.as_deref())
    }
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
            light_theme: self.light_theme.clone(),
            dark_theme: self.dark_theme.clone(),
            mermaid_mode: Some(self.mermaid_mode.as_str().to_string()),
            show_inline_images: Some(self.show_inline_images),
            always_show_scrollbar: Some(self.always_show_scrollbar),
            show_link_urls: Some(self.show_link_urls),
            tree_default_filter: Some(tree_filter_as_str(self.tree_default_filter).to_string()),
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
        if let Some(always) = prefs.always_show_scrollbar {
            self.always_show_scrollbar = always;
        }
        if let Some(light) = prefs.light_theme.as_deref()
            && !light.trim().is_empty()
        {
            self.light_theme = Some(light.trim().to_string());
        }
        if let Some(dark) = prefs.dark_theme.as_deref()
            && !dark.trim().is_empty()
        {
            self.dark_theme = Some(dark.trim().to_string());
        }
        if let Some(mode) = prefs
            .mermaid_mode
            .as_deref()
            .and_then(MermaidRenderMode::parse)
        {
            let next = self.markdown_transforms().clone().with_mermaid(mode);
            self.set_markdown_transforms(next);
            self.mermaid_mode = mode;
        }
        if let Some(show) = prefs.show_inline_images {
            self.show_inline_images = show;
        }
        if let Some(show) = prefs.show_link_urls {
            self.show_link_urls = show;
        }
        if let Some(filter) = prefs
            .tree_default_filter
            .as_deref()
            .and_then(parse_tree_filter)
        {
            self.tree_default_filter = filter;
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
            light_theme: Some("solarized-light".to_string()),
            dark_theme: Some("tokyo-night".to_string()),
            mermaid_mode: Some("streaming".to_string()),
            show_inline_images: Some(false),
            always_show_scrollbar: Some(true),
            show_link_urls: Some(true),
            tree_default_filter: Some("user-only".to_string()),
        });
        assert!(state.vim.enabled());
        assert_eq!(state.theme_name.as_deref(), Some("light"));
        assert_eq!(state.options.diff_layout, DiffLayout::Split);
        assert_eq!(state.terminal_mode, TerminalMode::Inline);
        assert_eq!(state.inline_reflow_mode, InlineReflowMode::NonMux);
        assert!(state.options.thinking_visible);
        assert!(state.options.tools_expanded);
        assert_eq!(state.transcript.reveal_mode(), StreamingRevealMode::Instant);
        assert_eq!(state.light_theme.as_deref(), Some("solarized-light"));
        assert_eq!(state.dark_theme.as_deref(), Some("tokyo-night"));
        assert_eq!(state.mermaid_mode, MermaidRenderMode::Streaming);
        assert_eq!(
            state.markdown_transforms().mermaid_mode(),
            MermaidRenderMode::Streaming
        );
        assert!(!state.show_inline_images);
        assert!(state.always_show_scrollbar);
        assert!(state.show_link_urls);
        assert_eq!(state.tree_default_filter, TreeFilterMode::UserOnly);

        let snap = state.snapshot_preferences();
        assert_eq!(snap.vim, Some(true));
        assert_eq!(snap.theme.as_deref(), Some("light"));
        assert_eq!(snap.diff_layout.as_deref(), Some("split"));
        assert_eq!(snap.terminal_mode.as_deref(), Some("inline"));
        assert_eq!(snap.inline_reflow.as_deref(), Some("nonmux"));
        assert_eq!(snap.verbose, Some(true));
        assert_eq!(snap.reveal_mode.as_deref(), Some("instant"));
        assert_eq!(snap.light_theme.as_deref(), Some("solarized-light"));
        assert_eq!(snap.dark_theme.as_deref(), Some("tokyo-night"));
        assert_eq!(snap.mermaid_mode.as_deref(), Some("streaming"));
        assert_eq!(snap.show_inline_images, Some(false));
        assert_eq!(snap.always_show_scrollbar, Some(true));
        assert_eq!(snap.show_link_urls, Some(true));
        assert_eq!(snap.tree_default_filter.as_deref(), Some("user-only"));

        state.apply_preferences(&UiPreferences {
            diff_layout: Some("invalid".to_string()),
            terminal_mode: Some("bogus".to_string()),
            inline_reflow: Some("maybe".to_string()),
            reveal_mode: Some("unknown".to_string()),
            mermaid_mode: Some("invalid".to_string()),
            tree_default_filter: Some("bogus".to_string()),
            ..UiPreferences::default()
        });
        assert_eq!(state.options.diff_layout, DiffLayout::Split);
        assert_eq!(state.terminal_mode, TerminalMode::Inline);
        assert_eq!(state.inline_reflow_mode, InlineReflowMode::NonMux);
        assert_eq!(state.transcript.reveal_mode(), StreamingRevealMode::Instant);
        assert_eq!(state.mermaid_mode, MermaidRenderMode::Streaming);
        assert_eq!(state.tree_default_filter, TreeFilterMode::UserOnly);
        assert!(state.always_show_scrollbar);
    }

    #[test]
    fn preferences_serde_roundtrip_is_backward_compatible_with_legacy_and_extended_fields() {
        let legacy_json = r#"{
            "vim": true,
            "theme": "dark",
            "diff_layout": "unified"
        }"#;
        let legacy: UiPreferences = serde_json::from_str(legacy_json).expect("legacy prefs");
        assert_eq!(legacy.vim, Some(true));
        assert_eq!(legacy.theme.as_deref(), Some("dark"));
        assert_eq!(legacy.diff_layout.as_deref(), Some("unified"));
        assert_eq!(legacy.light_theme, None);
        assert_eq!(legacy.dark_theme, None);
        assert_eq!(legacy.mermaid_mode, None);
        assert_eq!(legacy.show_inline_images, None);
        assert_eq!(legacy.always_show_scrollbar, None);
        assert_eq!(legacy.show_link_urls, None);
        assert_eq!(legacy.tree_default_filter, None);
        let default_pair = legacy.theme_pair();
        assert_eq!(
            default_pair.theme_for(crate::theme::Background::Light),
            "light"
        );
        assert_eq!(
            default_pair.theme_for(crate::theme::Background::Dark),
            "dark"
        );

        let extended = UiPreferences {
            vim: Some(false),
            theme: Some("system".to_string()),
            diff_layout: Some("split".to_string()),
            terminal_mode: Some("fullscreen".to_string()),
            inline_reflow: Some("always".to_string()),
            verbose: Some(false),
            reveal_mode: Some("smooth".to_string()),
            light_theme: Some("solarized-light".to_string()),
            dark_theme: Some("tokyo-night".to_string()),
            mermaid_mode: Some("streaming".to_string()),
            show_inline_images: Some(true),
            always_show_scrollbar: Some(true),
            show_link_urls: Some(false),
            tree_default_filter: Some("no-tools".to_string()),
        };
        let encoded = serde_json::to_string(&extended).expect("serialize extended prefs");
        let decoded: UiPreferences = serde_json::from_str(&encoded).expect("deserialize extended");
        assert_eq!(decoded, extended);
        let pair = decoded.theme_pair();
        assert_eq!(
            pair.theme_for(crate::theme::Background::Light),
            "solarized-light"
        );
        assert_eq!(
            pair.theme_for(crate::theme::Background::Dark),
            "tokyo-night"
        );
    }
}
