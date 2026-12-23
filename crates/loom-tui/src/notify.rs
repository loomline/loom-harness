//! Terminal notification settings, capability resolution, and trigger policy.
//!
//! Settings are plain serde data so hosts can deserialize them directly from
//! configuration. [`resolve_notifications`] applies the settings to a detected
//! [`CapabilityProfile`] deterministically, and [`NotificationPolicy`] decides
//! whether a caller-supplied event should produce a notification given focus
//! and tab activity context.

use std::collections::BTreeSet;

use loom_app_client::{AgentEndReason, InteractionKind};
use serde::{Deserialize, Serialize};

use crate::term::{CapabilityProfile, Multiplexer, NotificationMethod};

/// Overall notification policy mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotificationMode {
    /// Notifications and focus reporting are completely disabled.
    Off,
    /// Use the detected terminal capabilities plus any explicit overrides.
    #[default]
    Auto,
}

impl NotificationMode {
    /// Parse a mode name, case-insensitively, ignoring surrounding whitespace.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" | "enabled" | "on" => Some(Self::Auto),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// Canonical lowercase name for configuration and display.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
        }
    }
}

/// When notifications are delivered relative to terminal focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotificationCondition {
    /// Only notify when the terminal focus is known lost (or the tab is
    /// inactive). Unknown and focused states suppress notifications.
    #[default]
    Unfocused,
    /// Always notify, regardless of focus state.
    Always,
}

impl NotificationCondition {
    /// Parse a condition name, case-insensitively, ignoring whitespace.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "unfocused" => Some(Self::Unfocused),
            "always" => Some(Self::Always),
            _ => None,
        }
    }

    /// Canonical lowercase name for configuration and display.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unfocused => "unfocused",
            Self::Always => "always",
        }
    }
}

/// Preferred notification method before profile capability resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotificationMethodSetting {
    /// Pick the best method the terminal profile supports.
    #[default]
    Auto,
    /// Force OSC 777 (`notify` title and body) even on conservative profiles.
    Osc777,
    /// Force OSC 9 (single message) even on conservative profiles.
    Osc9,
    /// Force BEL even on conservative profiles.
    Bel,
}

impl NotificationMethodSetting {
    /// Parse a method name, case-insensitively, ignoring surrounding whitespace.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "osc777" | "osc_777" => Some(Self::Osc777),
            "osc9" | "osc_9" => Some(Self::Osc9),
            "bel" => Some(Self::Bel),
            _ => None,
        }
    }

    /// Canonical lowercase name for configuration and display.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Osc777 => "osc777",
            Self::Osc9 => "osc9",
            Self::Bel => "bel",
        }
    }

    fn explicit_method(self) -> Option<NotificationMethod> {
        match self {
            Self::Auto => None,
            Self::Osc777 => Some(NotificationMethod::Osc777),
            Self::Osc9 => Some(NotificationMethod::Osc9),
            Self::Bel => Some(NotificationMethod::Bel),
        }
    }
}

/// Multiplexer DCS passthrough preference for notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotificationPassthrough {
    /// Keep the detected profile (no passthrough unless already confirmed).
    #[default]
    Auto,
    /// Wrap sequences in tmux/screen DCS passthrough (never zellij).
    On,
    /// Never wrap sequences in multiplexer passthrough.
    Off,
}

impl NotificationPassthrough {
    /// Parse a passthrough name, case-insensitively, ignoring whitespace.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "on" | "enabled" | "true" => Some(Self::On),
            "off" | "disabled" | "false" => Some(Self::Off),
            _ => None,
        }
    }

    /// Canonical lowercase name for configuration and display.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// Complete notification settings for the terminal UI.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationSettings {
    /// Overall mode; `off` disables notifications and focus reporting.
    pub mode: NotificationMode,
    /// Focus condition for delivering notifications.
    pub condition: NotificationCondition,
    /// Notification escape sequence selection.
    pub method: NotificationMethodSetting,
    /// Multiplexer passthrough selection.
    pub passthrough: NotificationPassthrough,
    /// Optional host-supplied title prefix; titles are `pipe(label)` when set
    /// and just the label otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_prefix: Option<String>,
}

impl NotificationSettings {
    /// Create settings with the default policy.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the notification mode.
    pub fn with_mode(mut self, mode: NotificationMode) -> Self {
        self.mode = mode;
        self
    }

    /// Set the focus condition.
    pub fn with_condition(mut self, condition: NotificationCondition) -> Self {
        self.condition = condition;
        self
    }

    /// Set the notification method setting.
    pub fn with_method(mut self, method: NotificationMethodSetting) -> Self {
        self.method = method;
        self
    }

    /// Set the multiplexer passthrough setting.
    pub fn with_passthrough(mut self, passthrough: NotificationPassthrough) -> Self {
        self.passthrough = passthrough;
        self
    }

    /// Set the host-supplied notification title prefix.
    pub fn with_title_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.title_prefix = Some(prefix.into());
        self
    }
}

/// Notifications settings applied to a concrete capability profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedNotifications {
    /// Original settings used for the resolution.
    pub settings: NotificationSettings,
    /// Profile after applying explicit overrides; pass this to [`TerminalOutput`]
    /// and the terminal session.
    ///
    /// [`TerminalOutput`]: crate::term::TerminalOutput
    pub profile: CapabilityProfile,
    /// Effective notification method, or `None` when unsupported/disabled.
    pub method: Option<NotificationMethod>,
    /// Whether the terminal session should enable focus reporting.
    pub focus_reporting: bool,
    /// Whether notifications are enabled at all (`mode != off`).
    pub enabled: bool,
}

/// Apply notification settings to a detected capability profile.
///
/// Deterministic rules:
///
/// - `mode = off` disables notification capabilities, focus reporting, and
///   passthrough.
/// - `method = auto` keeps detected notification capabilities; an explicit
///   method forces only that capability, even on a conservative profile.
/// - `passthrough = auto` keeps the detected profile; `on` enables wrapping for
///   tmux/screen only (never zellij); `off` forces it off.
/// - Focus reporting is never forced; it follows the profile and is off when
///   notifications are off.
pub fn resolve_notifications(
    settings: &NotificationSettings,
    profile: &CapabilityProfile,
) -> ResolvedNotifications {
    let mut profile = profile.clone();
    if settings.mode == NotificationMode::Off {
        profile.notify_osc777 = false;
        profile.notify_osc9 = false;
        profile.notify_bel = false;
        profile.focus_reporting = false;
        profile.passthrough = false;
        return ResolvedNotifications {
            settings: settings.clone(),
            profile,
            method: None,
            focus_reporting: false,
            enabled: false,
        };
    }
    if let Some(method) = settings.method.explicit_method() {
        profile.notify_osc777 = method == NotificationMethod::Osc777;
        profile.notify_osc9 = method == NotificationMethod::Osc9;
        profile.notify_bel = method == NotificationMethod::Bel;
    }
    match settings.passthrough {
        NotificationPassthrough::Auto => {}
        NotificationPassthrough::On => {
            profile.passthrough = matches!(
                profile.multiplexer,
                Some(Multiplexer::Tmux) | Some(Multiplexer::Screen)
            );
        }
        NotificationPassthrough::Off => profile.passthrough = false,
    }
    let method = profile.notification_method();
    let focus_reporting = profile.focus_reporting;
    ResolvedNotifications {
        settings: settings.clone(),
        profile,
        method,
        focus_reporting,
        enabled: true,
    }
}

/// Terminal focus state tracked from focus reporting events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusState {
    /// No focus report has been observed (or focus reporting is unsupported).
    #[default]
    Unknown,
    /// The terminal reported focus gained.
    Focused,
    /// The terminal reported focus lost.
    Unfocused,
}

/// Context used when deciding whether an event should notify.
///
/// Background tabs can reuse [`NotificationPolicy`] by passing
/// `active = false`; an inactive context counts as unfocused for the default
/// condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationContext {
    /// Last known terminal focus state.
    pub focus: FocusState,
    /// Whether this session/tab is the active one on screen.
    pub active: bool,
    /// Workspace shown in notification text.
    pub workspace: String,
    /// Session name when the session has one.
    pub session_name: Option<String>,
}

impl NotificationContext {
    /// Context for the active tab with the given focus state.
    pub fn active(
        workspace: impl Into<String>,
        session_name: Option<String>,
        focus: FocusState,
    ) -> Self {
        Self {
            focus,
            active: true,
            workspace: workspace.into(),
            session_name,
        }
    }

    /// Context for a background tab; counts as unfocused for policy purposes.
    pub fn background(
        workspace: impl Into<String>,
        session_name: Option<String>,
        focus: FocusState,
    ) -> Self {
        Self {
            focus,
            active: false,
            workspace: workspace.into(),
            session_name,
        }
    }

    fn should_deliver(&self, condition: NotificationCondition) -> bool {
        match condition {
            NotificationCondition::Always => true,
            NotificationCondition::Unfocused => !self.active || self.focus == FocusState::Unfocused,
        }
    }

    fn label(&self) -> &str {
        self.session_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(self.workspace.as_str())
    }
}

/// Event that may produce a terminal notification.
///
/// Only pending interactions (approvals, user input, and the reusable
/// extension-UI wait hook) and abnormal agent endings notify; cancellations,
/// state changes, and ordinary stream events are intentionally excluded.
#[derive(Debug, Clone, PartialEq)]
pub enum NotificationTrigger {
    /// A pending approval or user-input interaction; deduplicated by id.
    Interaction {
        /// Pending interaction id.
        id: String,
        /// Interaction kind describing the short reason.
        kind: InteractionKind,
    },
    /// A pending extension UI wait; deduplicated by id. Reserved as the
    /// reusable hook for later extension UI support.
    ExtensionUiWait {
        /// Wait/interaction id.
        id: String,
        /// Short prompt shown to the user.
        prompt: String,
    },
    /// An agent run ended; deduplicated per run id. Cancelled runs never
    /// notify.
    AgentEnd {
        /// Monotonic run id from the UI state.
        run: u64,
        /// Why the agent run ended.
        reason: AgentEndReason,
    },
}

impl NotificationTrigger {
    fn reason(&self) -> Option<String> {
        match self {
            Self::Interaction {
                kind:
                    InteractionKind::ToolApproval {
                        tool_name, reason, ..
                    },
                ..
            } => {
                let reason = reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|reason| !reason.is_empty());
                Some(match reason {
                    Some(reason) => format!("approval needed for {tool_name}: {reason}"),
                    None => format!("approval needed for {tool_name}"),
                })
            }
            Self::Interaction {
                kind: InteractionKind::UserInput { prompt, .. },
                ..
            } => Some(format!("input needed: {prompt}")),
            Self::ExtensionUiWait { prompt, .. } => Some(format!("waiting for input: {prompt}")),
            Self::AgentEnd { reason, .. } => match reason {
                AgentEndReason::Completed => Some("agent completed".to_string()),
                AgentEndReason::Error => Some("agent failed: error".to_string()),
                AgentEndReason::MaxTurns => Some("agent failed: max turns".to_string()),
                AgentEndReason::Suspended => Some("agent waiting for resolution".to_string()),
                AgentEndReason::Cancelled => None,
            },
        }
    }
}

/// Notification ready to be emitted by the runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppNotification {
    /// Notification title.
    pub title: String,
    /// Notification body.
    pub body: String,
}

/// Stateful trigger and dedupe policy for terminal notifications.
#[derive(Debug, Clone)]
pub struct NotificationPolicy {
    settings: NotificationSettings,
    notified_interactions: BTreeSet<String>,
    notified_runs: BTreeSet<u64>,
}

impl NotificationPolicy {
    /// Create a policy with the given settings and empty dedupe state.
    pub fn new(settings: NotificationSettings) -> Self {
        Self {
            settings,
            notified_interactions: BTreeSet::new(),
            notified_runs: BTreeSet::new(),
        }
    }

    /// Current settings.
    pub fn settings(&self) -> NotificationSettings {
        self.settings.clone()
    }

    /// Replace the settings, preserving dedupe state.
    pub fn set_settings(&mut self, settings: NotificationSettings) {
        self.settings = settings;
    }

    /// Clear interaction and run dedupe records, for example on session switch.
    pub fn clear_dedupe(&mut self) {
        self.notified_interactions.clear();
        self.notified_runs.clear();
    }

    /// Decide whether `trigger` should notify in `context`; if so, record its
    /// dedupe key and build the notification.
    pub fn trigger(
        &mut self,
        trigger: &NotificationTrigger,
        context: &NotificationContext,
    ) -> Option<AppNotification> {
        if self.settings.mode == NotificationMode::Off {
            return None;
        }
        if !context.should_deliver(self.settings.condition) {
            return None;
        }
        let reason = trigger.reason()?;
        match trigger {
            NotificationTrigger::Interaction { id, .. }
            | NotificationTrigger::ExtensionUiWait { id, .. } => {
                if self.notified_interactions.contains(id) {
                    return None;
                }
            }
            NotificationTrigger::AgentEnd { run, .. } => {
                if self.notified_runs.contains(run) {
                    return None;
                }
            }
        }
        match trigger {
            NotificationTrigger::Interaction { id, .. }
            | NotificationTrigger::ExtensionUiWait { id, .. } => {
                self.notified_interactions.insert(id.clone());
            }
            NotificationTrigger::AgentEnd { run, .. } => {
                self.notified_runs.insert(*run);
            }
        }
        let title = match self.settings.title_prefix.as_deref() {
            Some(prefix) if !prefix.trim().is_empty() => format!("{prefix}: {}", context.label()),
            _ => context.label().to_string(),
        };
        let body = if context.workspace.is_empty() {
            reason
        } else {
            format!("{reason} ({})", context.workspace)
        };
        Some(AppNotification { title, body })
    }
}

impl Default for NotificationPolicy {
    fn default() -> Self {
        Self::new(NotificationSettings::default())
    }
}
