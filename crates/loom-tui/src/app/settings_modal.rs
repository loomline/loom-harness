//! Unified `/settings` modal state, filtering, value cycling, and live
//! application helpers.

use crossterm::event::KeyCode;

use crate::action::ModalAction;
use crate::diff::DiffLayout;
use crate::editor::Composer;
use crate::input::KeyStroke;
use crate::notify::{NotificationCondition, NotificationMode};
use crate::term::TerminalMode;
use crate::transcript::StreamingRevealMode;

use super::effects::Effect;
use super::modal_keys::{
    ModalKeyOutcome, ctrl, handle_single_line_key, move_selection, plain_char,
};
use super::modals::{MODAL_SCROLL_PAGE, Modal};
use super::state::AppState;

/// Logical category grouping items inside `/settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsSection {
    /// Display mode, diff layout, streaming reveal, scrollbar, and theme pair.
    Appearance,
    /// Mermaid diagrams, inline images, and link URL presentation.
    MarkdownMedia,
    /// Composer editing behavior.
    Input,
    /// Transcript expansion and session-tree defaults.
    Transcript,
    /// Terminal notification behavior.
    Notifications,
}

impl SettingsSection {
    /// Canonical display order for sections inside the modal.
    pub const ALL: &[Self] = &[
        Self::Appearance,
        Self::MarkdownMedia,
        Self::Input,
        Self::Transcript,
        Self::Notifications,
    ];

    /// Section heading text shown above its rows.
    pub fn title(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::MarkdownMedia => "Markdown & Media",
            Self::Input => "Input",
            Self::Transcript => "Transcript",
            Self::Notifications => "Notifications",
        }
    }
}

/// Stable identifier for one setting row in `/settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingId {
    DisplayMode,
    DiffLayout,
    StreamingReveal,
    Scrollbar,
    ThemePairInfo,
    MermaidMode,
    InlineImages,
    LinkUrls,
    VimMode,
    ExpandTools,
    ShowThinking,
    TreeDefaultFilter,
    NotifyMode,
}

impl SettingId {
    /// Human-readable label for status hints and displays.
    pub const fn label(self) -> &'static str {
        match self {
            Self::DisplayMode => "display mode",
            Self::DiffLayout => "diff layout",
            Self::StreamingReveal => "streaming reveal",
            Self::Scrollbar => "scrollbar",
            Self::ThemePairInfo => "theme pair",
            Self::MermaidMode => "mermaid",
            Self::InlineImages => "inline images",
            Self::LinkUrls => "link URLs",
            Self::VimMode => "vim",
            Self::ExpandTools => "expand tools",
            Self::ShowThinking => "show thinking",
            Self::TreeDefaultFilter => "tree default filter",
            Self::NotifyMode => "notifications",
        }
    }
}

/// Live change emitted when the user toggles or cycles a setting row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingChange {
    /// Setting modified.
    pub id: SettingId,
    /// Newly selected option value.
    pub value: String,
}

/// One row displayed in the `/settings` modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsItem {
    /// Stable identifier.
    pub id: SettingId,
    /// Category heading this row belongs to.
    pub section: SettingsSection,
    /// Human-readable setting label.
    pub label: &'static str,
    /// Short explanation displayed for the selected row.
    pub description: &'static str,
    /// Selectable canonical values in cycle order (empty when read-only).
    pub options: &'static [&'static str],
    /// Current display/canonical value.
    pub value: String,
    /// Read-only informational row that cannot be toggled directly.
    pub read_only: bool,
}

const OPTS_DISPLAY_MODE: &[&str] = &["fullscreen", "inline"];
const OPTS_DIFF_LAYOUT: &[&str] = &["auto", "unified", "split"];
const OPTS_REVEAL: &[&str] = &["instant", "smooth"];
const OPTS_SCROLLBAR: &[&str] = &["auto", "always"];
const OPTS_MERMAID: &[&str] = &["off", "on", "streaming"];
const OPTS_ON_OFF: &[&str] = &["on", "off"];
const OPTS_LINK_URLS: &[&str] = &["auto", "always"];
const OPTS_TREE_FILTER: &[&str] = &["default", "no-tools", "user-only", "labeled", "all"];
const OPTS_NOTIFY_MODE: &[&str] = &["auto", "always", "off"];

/// State owned by `Modal::Settings`.
#[derive(Debug, Clone)]
pub struct SettingsModalState {
    /// All categorized setting rows in display order.
    pub items: Vec<SettingsItem>,
    /// Live search/filter query editor shown at the top of the modal.
    pub filter: Composer,
    /// Selected index into [`Self::filtered_indices`].
    pub selected: usize,
    /// Top row scroll offset for long lists on compact terminals.
    pub scroll: usize,
    /// True once at least one setting was changed in this modal session.
    pub dirty: bool,
    /// Queued changes awaiting live application to [`AppState`].
    pub pending_changes: Vec<SettingChange>,
}

impl Default for SettingsModalState {
    fn default() -> Self {
        Self::new_with_defaults()
    }
}

impl SettingsModalState {
    /// Build a settings modal populated with baseline defaults.
    pub fn new_with_defaults() -> Self {
        Self {
            items: build_items(
                "fullscreen",
                "auto",
                "smooth",
                "auto",
                "light / dark",
                "off",
                "on",
                "auto",
                "off",
                "off",
                "off",
                "default",
                "auto",
            ),
            filter: Composer::new(),
            selected: 0,
            scroll: 0,
            dirty: false,
            pending_changes: Vec::new(),
        }
    }

    /// Build a settings modal populated from the live state of `app`.
    pub fn from_app_state(app: &AppState) -> Self {
        let notify = match (
            app.notification_settings.mode,
            app.notification_settings.condition,
        ) {
            (NotificationMode::Off, _) => "off",
            (NotificationMode::Auto, NotificationCondition::Always) => "always",
            (NotificationMode::Auto, NotificationCondition::Unfocused) => "auto",
        };
        let scrollbar = if app.always_show_scrollbar {
            "always"
        } else {
            "auto"
        };
        let light = app.light_theme.as_deref().unwrap_or("light");
        let dark = app.dark_theme.as_deref().unwrap_or("dark");
        let theme_pair = app
            .theme_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .map(|name| format!("active: {name} ({light} / {dark})"))
            .unwrap_or_else(|| format!("{light} / {dark}"));
        let link_urls = if app.show_link_urls { "always" } else { "auto" };
        Self {
            items: build_items(
                app.terminal_mode.as_str(),
                app.options.diff_layout.as_str(),
                app.transcript.reveal_mode().as_str(),
                scrollbar,
                &theme_pair,
                app.mermaid_mode.as_str(),
                on_off(app.show_inline_images),
                link_urls,
                on_off(app.vim.enabled()),
                on_off(app.options.tools_expanded),
                on_off(app.options.thinking_visible),
                super::preferences::tree_filter_as_str(app.tree_default_filter),
                notify,
            ),
            filter: Composer::new(),
            selected: 0,
            scroll: 0,
            dirty: false,
            pending_changes: Vec::new(),
        }
    }

    /// Indices into [`Self::items`] matching the current filter query.
    pub fn filtered_indices(&self) -> Vec<usize> {
        let query = self.filter.display_text().trim().to_ascii_lowercase();
        if query.is_empty() {
            return (0..self.items.len()).collect();
        }
        self.items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                item.label.to_ascii_lowercase().contains(&query)
                    || item.description.to_ascii_lowercase().contains(&query)
                    || item.section.title().to_ascii_lowercase().contains(&query)
                    || item.value.to_ascii_lowercase().contains(&query)
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Currently highlighted setting item, if the filtered list is non-empty.
    pub fn selected_item(&self) -> Option<&SettingsItem> {
        let indices = self.filtered_indices();
        let item_index = *indices.get(self.selected)?;
        self.items.get(item_index)
    }

    /// Clamp `selected` into the current filtered range.
    pub fn clamp_selection(&mut self) {
        let len = self.filtered_indices().len();
        self.selected = if len == 0 {
            0
        } else {
            self.selected.min(len - 1)
        };
    }

    /// Cycle the selected setting forward or backward, queuing a live change.
    pub fn cycle_selected(&mut self, forward: bool) -> Option<SettingChange> {
        let indices = self.filtered_indices();
        let item_index = *indices.get(self.selected)?;
        let item = self.items.get_mut(item_index)?;
        if item.read_only || item.options.is_empty() {
            return None;
        }
        let len = item.options.len();
        let current_pos = item
            .options
            .iter()
            .position(|opt| opt.eq_ignore_ascii_case(&item.value))
            .unwrap_or(0);
        let next_pos = if forward {
            (current_pos + 1) % len
        } else {
            (current_pos + len - 1) % len
        };
        let next_value = item.options[next_pos].to_string();
        item.value = next_value.clone();
        let change = SettingChange {
            id: item.id,
            value: next_value,
        };
        self.dirty = true;
        self.pending_changes.push(change.clone());
        Some(change)
    }

    /// Drain queued setting changes in emission order.
    pub fn drain_pending_changes(&mut self) -> Vec<SettingChange> {
        std::mem::take(&mut self.pending_changes)
    }
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

#[allow(clippy::too_many_arguments)]
fn build_items(
    display_mode: &str,
    diff_layout: &str,
    reveal_mode: &str,
    scrollbar: &str,
    theme_pair: &str,
    mermaid_mode: &str,
    inline_images: &str,
    link_urls: &str,
    vim_mode: &str,
    expand_tools: &str,
    show_thinking: &str,
    tree_filter: &str,
    notify_mode: &str,
) -> Vec<SettingsItem> {
    vec![
        SettingsItem {
            id: SettingId::DisplayMode,
            section: SettingsSection::Appearance,
            label: "Display Mode",
            description: "Switch between fullscreen alternate screen and inline scrollback.",
            options: OPTS_DISPLAY_MODE,
            value: display_mode.to_string(),
            read_only: false,
        },
        SettingsItem {
            id: SettingId::DiffLayout,
            section: SettingsSection::Appearance,
            label: "Diff Layout",
            description: "Choose automatic, unified, or side-by-side split diffs.",
            options: OPTS_DIFF_LAYOUT,
            value: diff_layout.to_string(),
            read_only: false,
        },
        SettingsItem {
            id: SettingId::StreamingReveal,
            section: SettingsSection::Appearance,
            label: "Streaming Reveal",
            description: "Reveal assistant tokens immediately or smoothly across frames.",
            options: OPTS_REVEAL,
            value: reveal_mode.to_string(),
            read_only: false,
        },
        SettingsItem {
            id: SettingId::Scrollbar,
            section: SettingsSection::Appearance,
            label: "Scrollbar",
            description: "Auto-hide the transcript scrollbar when idle or keep it visible.",
            options: OPTS_SCROLLBAR,
            value: scrollbar.to_string(),
            read_only: false,
        },
        SettingsItem {
            id: SettingId::ThemePairInfo,
            section: SettingsSection::Appearance,
            label: "Light/Dark Theme Pair",
            description: "Theme pair used in auto mode (configured via light_theme / dark_theme).",
            options: &[],
            value: theme_pair.to_string(),
            read_only: true,
        },
        SettingsItem {
            id: SettingId::MermaidMode,
            section: SettingsSection::MarkdownMedia,
            label: "Mermaid",
            description: "Control Mermaid diagram rendering: off, on, or while streaming.",
            options: OPTS_MERMAID,
            value: mermaid_mode.to_string(),
            read_only: false,
        },
        SettingsItem {
            id: SettingId::InlineImages,
            section: SettingsSection::MarkdownMedia,
            label: "Inline Images",
            description: "Render inline raster images when the terminal supports them.",
            options: OPTS_ON_OFF,
            value: inline_images.to_string(),
            read_only: false,
        },
        SettingsItem {
            id: SettingId::LinkUrls,
            section: SettingsSection::MarkdownMedia,
            label: "Link URLs",
            description: "Show link URLs automatically or always inline next to link text.",
            options: OPTS_LINK_URLS,
            value: link_urls.to_string(),
            read_only: false,
        },
        SettingsItem {
            id: SettingId::VimMode,
            section: SettingsSection::Input,
            label: "Vim Mode",
            description: "Enable modal Vim keybindings inside the prompt composer.",
            options: OPTS_ON_OFF,
            value: vim_mode.to_string(),
            read_only: false,
        },
        SettingsItem {
            id: SettingId::ExpandTools,
            section: SettingsSection::Transcript,
            label: "Expand Tools",
            description: "Expand tool output blocks by default in the transcript.",
            options: OPTS_ON_OFF,
            value: expand_tools.to_string(),
            read_only: false,
        },
        SettingsItem {
            id: SettingId::ShowThinking,
            section: SettingsSection::Transcript,
            label: "Show Thinking",
            description: "Show model reasoning/thinking blocks in the transcript.",
            options: OPTS_ON_OFF,
            value: show_thinking.to_string(),
            read_only: false,
        },
        SettingsItem {
            id: SettingId::TreeDefaultFilter,
            section: SettingsSection::Transcript,
            label: "Tree Default Filter",
            description: "Initial visibility filter when opening the session entry tree.",
            options: OPTS_TREE_FILTER,
            value: tree_filter.to_string(),
            read_only: false,
        },
        SettingsItem {
            id: SettingId::NotifyMode,
            section: SettingsSection::Notifications,
            label: "Notify Mode",
            description: "Send notifications when unfocused (auto), always, or never (off).",
            options: OPTS_NOTIFY_MODE,
            value: notify_mode.to_string(),
            read_only: false,
        },
    ]
}

/// Format a canonical option string for compact display badges.
pub fn format_setting_value(value: &str) -> String {
    let mut parts = Vec::new();
    for segment in value.split('-') {
        let mut chars = segment.chars();
        if let Some(first) = chars.next() {
            let mut word = first.to_ascii_uppercase().to_string();
            word.push_str(chars.as_str());
            parts.push(word);
        }
    }
    parts.join("-")
}

/// Route keys for `Modal::Settings`.
pub(crate) fn settings_modal_key(
    state: &mut SettingsModalState,
    key: KeyStroke,
    action: Option<ModalAction>,
    width: usize,
) -> ModalKeyOutcome {
    if matches!(action, Some(ModalAction::Cancel)) || key.code == KeyCode::Esc {
        return ModalKeyOutcome::Close;
    }

    let len = state.filtered_indices().len();
    match (action, key.code) {
        (Some(ModalAction::Up), _) | (_, KeyCode::Up) => {
            state.selected = move_selection(state.selected, -1, len);
            return ModalKeyOutcome::None;
        }
        (Some(ModalAction::Down), _) | (_, KeyCode::Down) => {
            state.selected = move_selection(state.selected, 1, len);
            return ModalKeyOutcome::None;
        }
        (Some(ModalAction::PageUp), _) | (_, KeyCode::PageUp) => {
            state.selected = move_selection(state.selected, -(MODAL_SCROLL_PAGE as isize), len);
            return ModalKeyOutcome::None;
        }
        (Some(ModalAction::PageDown), _) | (_, KeyCode::PageDown) => {
            state.selected = move_selection(state.selected, MODAL_SCROLL_PAGE as isize, len);
            return ModalKeyOutcome::None;
        }
        (Some(ModalAction::Top), _) | (_, KeyCode::Home) => {
            state.selected = 0;
            return ModalKeyOutcome::None;
        }
        (Some(ModalAction::Bottom), _) | (_, KeyCode::End) => {
            state.selected = len.saturating_sub(1);
            return ModalKeyOutcome::None;
        }
        (Some(ModalAction::Confirm), _) | (_, KeyCode::Enter | KeyCode::Char(' '))
            if !ctrl(key) =>
        {
            state.cycle_selected(true);
            return ModalKeyOutcome::None;
        }
        (Some(ModalAction::Next), _) | (_, KeyCode::Right) => {
            state.cycle_selected(true);
            return ModalKeyOutcome::None;
        }
        (Some(ModalAction::Prev), _) | (_, KeyCode::Left) => {
            state.cycle_selected(false);
            return ModalKeyOutcome::None;
        }
        _ => {}
    }

    // Typing updates the live filter bar.
    let before = state.filter.display_text();
    if handle_single_line_key(&mut state.filter, key, width) || plain_char(key).is_some() {
        let after = state.filter.display_text();
        if before != after {
            state.selected = 0;
            state.scroll = 0;
        }
    }
    ModalKeyOutcome::None
}

impl AppState {
    /// Open the unified `/settings` modal seeded from current live preferences.
    pub(crate) fn open_settings_modal(&mut self) -> Vec<Effect> {
        let modal_state = SettingsModalState::from_app_state(self);
        self.modals.push(Modal::Settings(modal_state));
        self.reset_file_search()
    }

    /// Apply any queued changes from the topmost `Modal::Settings` onto this
    /// state and mark preferences dirty.
    ///
    /// Returns runner effects emitted by settings changes (for example
    /// [`Effect::SetTerminalMode`]).
    pub fn apply_pending_settings_changes(&mut self) -> Vec<Effect> {
        let changes = match self.modals.top_mut() {
            Some(Modal::Settings(state)) => state.drain_pending_changes(),
            _ => return Vec::new(),
        };
        let mut effects = Vec::new();
        for change in &changes {
            if let Some(effect) = self.apply_setting_change(change) {
                effects.push(effect);
            }
        }
        effects
    }

    /// Synchronize any open `/settings` modal's Display Mode row with the
    /// live [`Self::terminal_mode`] after the runner applies or rejects a switch.
    pub(crate) fn sync_settings_display_mode(&mut self) {
        let value = self.terminal_mode.as_str().to_string();
        for modal in self.modals.iter_mut() {
            if let Modal::Settings(settings) = modal
                && let Some(item) = settings
                    .items
                    .iter_mut()
                    .find(|i| i.id == SettingId::DisplayMode)
            {
                item.value = value.clone();
            }
        }
    }

    /// Apply a single [`SettingChange`] directly to this [`AppState`] and mark
    /// `preferences_dirty = true`.
    pub fn apply_setting_change(&mut self, change: &SettingChange) -> Option<Effect> {
        let val = change.value.as_str();
        let mut effect = None;
        match change.id {
            SettingId::DisplayMode => {
                // Defer mutating `terminal_mode` and `preferences_dirty` until
                // the runner confirms `TerminalSession::set_mode` succeeded.
                if let Some(mode) = TerminalMode::parse(val) {
                    effect = Some(Effect::SetTerminalMode(mode));
                }
            }
            SettingId::DiffLayout => {
                if let Some(layout) = DiffLayout::parse(val) {
                    if self.options.diff_layout != layout {
                        self.options.diff_layout = layout;
                        self.transcript.invalidate_all();
                    }
                    self.mark_preferences_dirty();
                    self.status_hint = Some(format!("diff layout: {}", layout.as_str()));
                }
            }
            SettingId::StreamingReveal => {
                if let Some(mode) = StreamingRevealMode::parse(val) {
                    self.transcript.set_reveal_mode(mode);
                    self.mark_preferences_dirty();
                    self.status_hint = Some(format!("streaming reveal: {}", mode.as_str()));
                }
            }
            SettingId::Scrollbar => {
                let always = val.eq_ignore_ascii_case("always");
                self.always_show_scrollbar = always;
                if always {
                    self.scrollbar_timer_armed = false;
                }
                self.mark_preferences_dirty();
                self.status_hint = Some(format!(
                    "scrollbar: {}",
                    if always { "always" } else { "auto" }
                ));
            }
            SettingId::ThemePairInfo => {}
            SettingId::VimMode => {
                let enabled = val.eq_ignore_ascii_case("on");
                self.vim.set_enabled(enabled);
                self.vim.reconcile(self.composer.editor_mut());
                self.mark_preferences_dirty();
                self.status_hint = Some(format!("vim: {}", on_off(enabled)));
            }
            SettingId::ExpandTools => {
                let expanded = val.eq_ignore_ascii_case("on");
                self.options.tools_expanded = expanded;
                self.transcript.clear_tool_overrides();
                self.mark_preferences_dirty();
                self.status_hint = Some(format!("expand tools: {}", on_off(expanded)));
            }
            SettingId::ShowThinking => {
                let visible = val.eq_ignore_ascii_case("on");
                self.options.thinking_visible = visible;
                self.transcript.clear_thinking_overrides();
                self.mark_preferences_dirty();
                self.status_hint = Some(format!("show thinking: {}", on_off(visible)));
            }
            SettingId::NotifyMode => {
                let mut settings = self.notification_settings.clone();
                match val.to_ascii_lowercase().as_str() {
                    "auto" => {
                        settings.mode = NotificationMode::Auto;
                        settings.condition = NotificationCondition::Unfocused;
                    }
                    "always" => {
                        settings.mode = NotificationMode::Auto;
                        settings.condition = NotificationCondition::Always;
                    }
                    "off" => {
                        settings.mode = NotificationMode::Off;
                    }
                    _ => return None,
                }
                self.set_notification_settings(settings);
                self.mark_preferences_dirty();
                self.status_hint = Some(format!("notifications: {val}"));
            }
            SettingId::MermaidMode => {
                if let Some(mode) = crate::markdown::MermaidRenderMode::parse(val) {
                    let next = self.markdown_transforms().clone().with_mermaid(mode);
                    self.set_markdown_transforms(next);
                    self.mermaid_mode = mode;
                    self.mark_preferences_dirty();
                    self.status_hint = Some(format!("{}: {}", change.id.label(), mode.as_str()));
                }
            }
            SettingId::InlineImages => {
                let enabled = val.eq_ignore_ascii_case("on");
                self.show_inline_images = enabled;
                self.mark_preferences_dirty();
                self.status_hint = Some(format!("{}: {}", change.id.label(), on_off(enabled)));
            }
            SettingId::LinkUrls => {
                let always = val.eq_ignore_ascii_case("always");
                self.show_link_urls = always;
                self.mark_preferences_dirty();
                self.status_hint = Some(format!(
                    "{}: {}",
                    change.id.label(),
                    if always { "always" } else { "auto" }
                ));
            }
            SettingId::TreeDefaultFilter => {
                if let Some(filter) = super::preferences::parse_tree_filter(val) {
                    self.tree_default_filter = filter;
                    self.mark_preferences_dirty();
                    self.status_hint = Some(format!(
                        "{}: {}",
                        change.id.label(),
                        super::preferences::tree_filter_as_str(filter)
                    ));
                }
            }
        }
        effect
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use loom_app_client::{SessionInfo, SessionStatus, Snapshot};

    fn test_state() -> AppState {
        AppState::from_snapshot(&Snapshot {
            session_id: "s-settings".to_string(),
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
    fn settings_and_config_commands_open_modal_with_live_state() {
        let mut state = test_state();
        state.vim.set_enabled(true);
        state.always_show_scrollbar = true;
        state.options.diff_layout = DiffLayout::Split;

        state.submit_command("/settings");
        match state.modals.top() {
            Some(Modal::Settings(modal)) => {
                let vim = modal
                    .items
                    .iter()
                    .find(|i| i.id == SettingId::VimMode)
                    .unwrap();
                let scroll = modal
                    .items
                    .iter()
                    .find(|i| i.id == SettingId::Scrollbar)
                    .unwrap();
                let diff = modal
                    .items
                    .iter()
                    .find(|i| i.id == SettingId::DiffLayout)
                    .unwrap();
                assert_eq!(vim.value, "on");
                assert_eq!(scroll.value, "always");
                assert_eq!(diff.value, "split");
            }
            other => panic!("expected Modal::Settings, got {other:?}"),
        }

        state.modals.clear();
        state.submit_command("/config");
        assert!(matches!(state.modals.top(), Some(Modal::Settings(_))));
    }

    #[test]
    fn filter_and_navigation_restrict_and_cycle_matching_items() {
        let mut modal = SettingsModalState::new_with_defaults();
        let total = modal.items.len();
        assert_eq!(modal.filtered_indices().len(), total);

        // Type "vim" to filter down to Vim Mode.
        for ch in ['v', 'i', 'm'] {
            let outcome = settings_modal_key(
                &mut modal,
                KeyStroke::new(KeyCode::Char(ch), KeyModifiers::NONE),
                None,
                60,
            );
            assert!(matches!(outcome, ModalKeyOutcome::None));
        }
        assert_eq!(modal.filtered_indices().len(), 1);
        assert_eq!(modal.selected_item().unwrap().id, SettingId::VimMode);
        assert_eq!(modal.selected_item().unwrap().value, "off");

        // Space toggles Vim Mode on.
        settings_modal_key(
            &mut modal,
            KeyStroke::new(KeyCode::Char(' '), KeyModifiers::NONE),
            None,
            60,
        );
        assert_eq!(modal.selected_item().unwrap().value, "on");
        assert!(modal.dirty);
        assert_eq!(modal.pending_changes.len(), 1);

        // Clear filter with Backspace x3 and verify Home/End/PageUp/PageDown/Left/Right.
        for _ in 0..3 {
            settings_modal_key(
                &mut modal,
                KeyStroke::new(KeyCode::Backspace, KeyModifiers::NONE),
                None,
                60,
            );
        }
        assert_eq!(modal.filtered_indices().len(), total);

        settings_modal_key(
            &mut modal,
            KeyStroke::new(KeyCode::End, KeyModifiers::NONE),
            None,
            60,
        );
        assert_eq!(modal.selected, total - 1);
        assert_eq!(modal.selected_item().unwrap().id, SettingId::NotifyMode);

        // Left cycles backward: auto -> off.
        settings_modal_key(
            &mut modal,
            KeyStroke::new(KeyCode::Left, KeyModifiers::NONE),
            None,
            60,
        );
        assert_eq!(modal.selected_item().unwrap().value, "off");

        // Right cycles forward: off -> auto.
        settings_modal_key(
            &mut modal,
            KeyStroke::new(KeyCode::Right, KeyModifiers::NONE),
            None,
            60,
        );
        assert_eq!(modal.selected_item().unwrap().value, "auto");

        settings_modal_key(
            &mut modal,
            KeyStroke::new(KeyCode::Home, KeyModifiers::NONE),
            None,
            60,
        );
        assert_eq!(modal.selected, 0);

        let close = settings_modal_key(
            &mut modal,
            KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE),
            Some(ModalAction::Cancel),
            60,
        );
        assert!(matches!(close, ModalKeyOutcome::Close));
    }

    #[test]
    fn applying_pending_changes_updates_app_state_and_marks_preferences_dirty() {
        let mut state = test_state();
        state.submit_command("/settings");

        // Toggle DisplayMode (index 0): fullscreen -> inline.
        if let Some(Modal::Settings(modal)) = state.modals.top_mut() {
            settings_modal_key(
                modal,
                KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE),
                Some(ModalAction::Confirm),
                60,
            );
            // Move to Scrollbar (index 3): auto -> always.
            for _ in 0..3 {
                settings_modal_key(
                    modal,
                    KeyStroke::new(KeyCode::Down, KeyModifiers::NONE),
                    Some(ModalAction::Down),
                    60,
                );
            }
            settings_modal_key(
                modal,
                KeyStroke::new(KeyCode::Char(' '), KeyModifiers::NONE),
                None,
                60,
            );
            // Move to ThemePairInfo (index 4): read-only, must not emit a change.
            settings_modal_key(
                modal,
                KeyStroke::new(KeyCode::Down, KeyModifiers::NONE),
                Some(ModalAction::Down),
                60,
            );
            let before = modal.pending_changes.len();
            settings_modal_key(
                modal,
                KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE),
                Some(ModalAction::Confirm),
                60,
            );
            assert_eq!(modal.pending_changes.len(), before);
        }

        let effects = state.apply_pending_settings_changes();
        assert_eq!(effects, vec![Effect::SetTerminalMode(TerminalMode::Inline)]);
        // DisplayMode stays unchanged until the runner confirms `set_mode`.
        assert_eq!(state.terminal_mode, TerminalMode::Fullscreen);
        assert!(state.always_show_scrollbar);
        assert!(state.take_preferences_dirty());

        // NotifyMode cycles auto -> always -> off.
        let eff = state.apply_setting_change(&SettingChange {
            id: SettingId::NotifyMode,
            value: "always".to_string(),
        });
        assert!(eff.is_none());
        assert_eq!(state.notification_settings.mode, NotificationMode::Auto);
        assert_eq!(
            state.notification_settings.condition,
            NotificationCondition::Always
        );
        assert!(state.take_preferences_dirty());

        state.apply_setting_change(&SettingChange {
            id: SettingId::NotifyMode,
            value: "off".to_string(),
        });
        assert_eq!(state.notification_settings.mode, NotificationMode::Off);
        assert!(state.take_preferences_dirty());
    }

    #[test]
    fn media_and_tree_settings_persist_across_reopen_with_human_labels() {
        use crate::app::TreeFilterMode;
        use crate::markdown::MermaidRenderMode;

        let mut state = test_state();
        state.light_theme = Some("day".to_string());
        state.dark_theme = Some("night".to_string());
        state.apply_setting_change(&SettingChange {
            id: SettingId::MermaidMode,
            value: "streaming".to_string(),
        });
        assert_eq!(state.status_hint.as_deref(), Some("mermaid: streaming"));
        assert_eq!(state.mermaid_mode, MermaidRenderMode::Streaming);
        assert_eq!(
            state.markdown_transforms().mermaid_mode(),
            MermaidRenderMode::Streaming
        );

        state.apply_setting_change(&SettingChange {
            id: SettingId::InlineImages,
            value: "off".to_string(),
        });
        assert_eq!(state.status_hint.as_deref(), Some("inline images: off"));
        assert!(!state.show_inline_images);

        state.apply_setting_change(&SettingChange {
            id: SettingId::LinkUrls,
            value: "always".to_string(),
        });
        assert_eq!(state.status_hint.as_deref(), Some("link URLs: always"));
        assert!(state.show_link_urls);

        state.apply_setting_change(&SettingChange {
            id: SettingId::TreeDefaultFilter,
            value: "no-tools".to_string(),
        });
        assert_eq!(
            state.status_hint.as_deref(),
            Some("tree default filter: no-tools")
        );
        assert_eq!(state.tree_default_filter, TreeFilterMode::NoTools);

        state.modals.clear();
        state.submit_command("/settings");
        let modal = match state.modals.top() {
            Some(Modal::Settings(m)) => m,
            other => panic!("expected Modal::Settings, got {other:?}"),
        };
        let get = |id: SettingId| {
            modal
                .items
                .iter()
                .find(|i| i.id == id)
                .unwrap()
                .value
                .as_str()
        };
        assert_eq!(get(SettingId::ThemePairInfo), "day / night");
        assert_eq!(get(SettingId::MermaidMode), "streaming");
        assert_eq!(get(SettingId::InlineImages), "off");
        assert_eq!(get(SettingId::LinkUrls), "always");
        assert_eq!(get(SettingId::TreeDefaultFilter), "no-tools");
    }

    #[test]
    fn expand_tools_and_show_thinking_settings_clear_per_cell_overrides() {
        use crate::theme::Theme;
        use loom_app_client::{ContentBlock, Message, Role, SnapshotMessage};

        let mut state = test_state();
        let snap = Snapshot {
            session_id: "s-settings".to_string(),
            log_epoch: 1,
            seq: 1,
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
            messages: vec![
                SnapshotMessage {
                    entry_id: None,
                    message: Message::new(
                        Role::Assistant,
                        vec![
                            ContentBlock::Thinking {
                                thinking: "first line\nDEEP_THOUGHT_MARKER".to_string(),
                                signature: None,
                            },
                            ContentBlock::ToolCall {
                                id: "t1".to_string(),
                                name: "read".to_string(),
                                arguments: serde_json::json!({}),
                                arguments_error: None,
                            },
                        ],
                    ),
                },
                SnapshotMessage {
                    entry_id: None,
                    message: Message::tool_results(vec![ContentBlock::ToolResult {
                        tool_call_id: "t1".to_string(),
                        tool_name: Some("read".to_string()),
                        content: vec![ContentBlock::Text {
                            text: (0..20)
                                .map(|i| format!("line {i}"))
                                .chain(std::iter::once("TOOL_BODY_MARKER".to_string()))
                                .collect::<Vec<_>>()
                                .join("\n"),
                        }],
                        is_error: false,
                        synthetic: false,
                        failure: None,
                    }]),
                },
            ],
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
        };
        state.transcript.replace_snapshot(&snap);

        // Pin per-cell overrides to expanded while global options are off.
        let cell_ids: Vec<_> = state.transcript.cells().iter().map(|c| c.id()).collect();
        for id in &cell_ids {
            let _ = state.transcript.toggle_cell_expanded(*id, state.options);
        }
        let render_text = |s: &mut AppState| {
            let rows = s.transcript.render_rows(80, 40, &Theme::dark(), s.options);
            rows.into_iter()
                .map(|r| {
                    r.line
                        .spans
                        .into_iter()
                        .map(|sp| sp.content.into_owned())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let before = render_text(&mut state);
        assert!(before.contains("DEEP_THOUGHT_MARKER"), "{before}");
        assert!(before.contains("TOOL_BODY_MARKER"), "{before}");

        // Toggling global settings off must clear per-cell overrides so both hide.
        state.options.tools_expanded = true;
        state.options.thinking_visible = true;
        state.apply_setting_change(&SettingChange {
            id: SettingId::ExpandTools,
            value: "off".to_string(),
        });
        state.apply_setting_change(&SettingChange {
            id: SettingId::ShowThinking,
            value: "off".to_string(),
        });
        assert!(!state.options.tools_expanded);
        assert!(!state.options.thinking_visible);
        let after = render_text(&mut state);
        assert!(!after.contains("DEEP_THOUGHT_MARKER"), "{after}");
        assert!(!after.contains("TOOL_BODY_MARKER"), "{after}");
    }
}
