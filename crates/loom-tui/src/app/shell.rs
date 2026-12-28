//! Shell-level tab metadata and per-tab context helpers.
//!
//! The runner owns the list of tabs; each tab owns an independent [`AppState`].
//! Tab bar summaries and the background flag live on the state so the view
//! layer can render tabs without depending on the runner.

use crate::action::Action;
use crate::input::KeyStroke;
use crate::keymap::Context;
use crate::notify::NotificationContext;
use crate::width::{sanitize_text, truncate_with_ellipsis};

use super::effects::Activity;
use super::state::AppState;

/// Rendered tab bar geometry and clickable column spans `(start_col, end_col, tab_index)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TabBarHitMap {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub spans: Vec<(u16, u16, usize)>,
}

/// Display metadata for one tab in the shell tab bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabSummary {
    /// Stable shell tab identifier.
    pub id: String,
    /// Session name or short session id.
    pub label: String,
    /// Connection label shown next to the session label.
    pub connection_label: String,
    /// Whether this tab currently has focus.
    pub active: bool,
    /// Whether significant events arrived while the tab was in the background.
    pub unread: bool,
    /// Whether the tab's connection has disconnected.
    pub disconnected: bool,
    /// Whether the tab's session is running a turn or compacting.
    pub running: bool,
    /// Whether the tab has pending approvals, questions, or extension UI requests.
    pub approval_needed: bool,
    /// Whether a background error arrived while the tab was inactive.
    pub errored: bool,
    /// Whether the tab's connection is currently attempting to reconnect.
    pub reconnecting: bool,
}

/// Tab bar snapshot attached to every tab state before rendering.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TabBarState {
    /// Tabs in display order.
    pub tabs: Vec<TabSummary>,
    /// Show the bar even when only one tab exists (used for remote connections
    /// so the host label stays visible).
    pub show_single: bool,
}

impl TabBarState {
    /// Build a tab bar snapshot from tab summaries.
    pub fn new(tabs: Vec<TabSummary>) -> Self {
        Self {
            tabs,
            show_single: false,
        }
    }

    /// Build a tab bar snapshot that stays visible for a single remote tab.
    pub fn with_single_visible(tabs: Vec<TabSummary>, show_single: bool) -> Self {
        Self { tabs, show_single }
    }
}

/// Whether an action is handled by the shell rather than the active tab.
pub(crate) fn is_tab_action(action: &Action) -> bool {
    matches!(
        action,
        Action::NewTab
            | Action::CloseTab
            | Action::NextTab
            | Action::PreviousTab
            | Action::SelectTab(_)
    )
}

impl AppState {
    /// Mark whether this tab is in the background.
    ///
    /// A background tab treats the terminal as unfocused for notification
    /// purposes and flushes pending interaction and extension waits into the
    /// notification queue.
    pub fn set_background(&mut self, background: bool) {
        if self.background == background {
            return;
        }
        self.background = background;
        if background {
            self.notify_pending_interactions();
            self.notify_pending_extension_ui();
        }
    }

    /// Whether this tab is in the background.
    pub fn is_background(&self) -> bool {
        self.background
    }

    /// Replace the tab bar snapshot; `None` hides the tab bar.
    pub fn set_tab_bar(&mut self, tab_bar: Option<TabBarState>) {
        self.tab_bar = tab_bar;
    }

    /// Tab bar snapshot attached to this tab, if any.
    pub fn tab_bar(&self) -> Option<&TabBarState> {
        self.tab_bar.as_ref()
    }

    /// Display label for this tab: session name or a short session id.
    pub fn tab_label(&self) -> String {
        if let Some(name) = self.info.name.as_deref() {
            let cleaned = sanitize_text(name).replace('\n', " ");
            let trimmed = cleaned.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        let id = sanitize_text(&self.session_id).replace('\n', " ");
        let trimmed = id.trim();
        if trimmed.is_empty() {
            "(session)".to_string()
        } else {
            truncate_with_ellipsis(trimmed, 12)
        }
    }

    /// Whether the session has an active turn or compaction in progress.
    pub fn session_busy(&self) -> bool {
        self.running || matches!(self.activity, Activity::Compacting)
    }

    /// Whether closing this tab should prompt for confirmation: active turn or
    /// compaction, unsent composer draft, pending attachments, or pending
    /// approvals.
    pub fn needs_close_confirm(&self) -> bool {
        self.session_busy()
            || !self.composer.is_empty()
            || !self.attachments.is_empty()
            || !self.pending.is_empty()
            || self.child_pending_approval_count() > 0
    }

    /// Record the rendered tab-bar hit map for mouse click routing.
    pub(crate) fn record_tab_bar_view(&mut self, view: Option<TabBarHitMap>) {
        self.tab_bar_view = view;
    }

    /// Return the tab index hit by a left-click at `(column, row)`, if any.
    pub(crate) fn tab_bar_mouse_click(&self, column: u16, row: u16) -> Option<usize> {
        let map = self.tab_bar_view.as_ref()?;
        if row != map.y || column < map.x || column >= map.x.saturating_add(map.width) {
            return None;
        }
        map.spans
            .iter()
            .find(|(start, end, _)| column >= *start && column < *end)
            .map(|(_, _, index)| *index)
    }

    /// Resolve a key to a shell tab action using the tab's active contexts.
    ///
    /// Returns `None` when select mode or an open modal captures input, or when
    /// a higher-precedence context binds the key to another action or unbinds
    /// it.
    pub fn shell_tab_action(&self, key: KeyStroke) -> Option<Action> {
        if self.select_mode.is_active() || !self.modals.is_empty() {
            return None;
        }
        let mut contexts = Vec::with_capacity(6);
        if (self.palette.is_active() && !self.palette.matches().is_empty())
            || self.file_search.is_open()
        {
            contexts.push(Context::Palette);
        }
        if self.search.is_active() {
            contexts.push(Context::Search);
        }
        if self.vim.enabled() {
            contexts.push(Context::Vim);
        }
        contexts.push(Context::Composer);
        contexts.push(Context::Transcript);
        contexts.push(Context::Global);
        let action = self.keymap.resolve(&contexts, key)?;
        is_tab_action(&action).then_some(action)
    }

    /// Notification context honoring whether this tab is in the background.
    pub(crate) fn tab_notification_context(&self) -> NotificationContext {
        if self.background {
            NotificationContext::background(
                self.workspace_label(),
                self.info.name.clone(),
                self.focus,
            )
        } else {
            NotificationContext::active(self.workspace_label(), self.info.name.clone(), self.focus)
        }
    }
}
