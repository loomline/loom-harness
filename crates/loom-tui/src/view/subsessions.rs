//! Status capsule bar and formatting helpers for subsessions and non-blocking
//! child approvals.

use loom_app_client::{SubsessionPhase, SubsessionState};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::theme::Theme;

use super::format::{sanitize_inline, truncate_spans};

/// Map a host-supplied semantic color token cleanly through [`Theme`].
pub(crate) fn map_semantic_color(token: Option<&str>, theme: &Theme) -> Style {
    match token
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("accent" | "blue" | "indigo" | "primary") => theme.accent,
        Some("status" | "cyan" | "teal" | "info") => theme.status,
        Some("success" | "green" | "emerald") => theme.success,
        Some("warning" | "amber" | "yellow" | "orange") => theme.warning,
        Some("error" | "red" | "danger" | "crimson") => theme.error,
        Some("tool" | "purple" | "violet" | "magenta") => theme.tool,
        Some("user") => theme.user,
        Some("dim" | "muted" | "gray" | "grey") => theme.dim,
        _ => theme.status,
    }
}

/// Format elapsed duration in milliseconds compactly (`420ms`, `12.4s`, `2m05s`).
pub(crate) fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        let secs = ms / 1_000;
        let tenth = (ms % 1_000) / 100;
        if tenth == 0 {
            format!("{secs}s")
        } else {
            format!("{secs}.{tenth}s")
        }
    } else {
        let total_secs = ms / 1_000;
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        format!("{mins}m{secs:02}s")
    }
}

/// Human-readable label for a [`SubsessionState`].
pub(crate) fn format_subsession_state(
    state: SubsessionState,
    pause_reason: Option<&str>,
) -> String {
    match state {
        SubsessionState::Running => "running".to_string(),
        SubsessionState::Idle => "idle".to_string(),
        SubsessionState::Paused => match pause_reason.map(str::trim).filter(|r| !r.is_empty()) {
            Some(reason) => format!("paused ({})", sanitize_inline(reason)),
            None => "paused".to_string(),
        },
        SubsessionState::Failed => "failed".to_string(),
        SubsessionState::TimedOut => "timed out".to_string(),
        SubsessionState::Interrupted => "interrupted".to_string(),
        SubsessionState::Killed => "killed".to_string(),
        _ => "unknown".to_string(),
    }
}

/// Style matching a [`SubsessionState`].
pub(crate) fn state_style(state: SubsessionState, theme: &Theme) -> Style {
    match state {
        SubsessionState::Running => theme.status,
        SubsessionState::Idle => theme.success,
        SubsessionState::Paused => theme.warning,
        SubsessionState::Failed | SubsessionState::TimedOut => theme.error,
        SubsessionState::Interrupted => theme.warning,
        SubsessionState::Killed => theme.dim,
        _ => theme.dim,
    }
}

/// Human-readable label for a [`SubsessionPhase`].
pub(crate) fn format_subsession_phase(phase: SubsessionPhase) -> &'static str {
    match phase {
        SubsessionPhase::Starting => "starting",
        SubsessionPhase::Running => "running",
        SubsessionPhase::Returning => "returning",
        SubsessionPhase::Finished => "finished",
        _ => "active",
    }
}

/// Non-blocking approval badge text for bubbled child approvals.
pub(crate) fn pending_approval_badge(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 approval needed".to_string()),
        n => Some(format!("{n} approvals needed")),
    }
}

/// True when the status capsule strip should be rendered above the transcript.
/// Subagent lists and approval counts live in the unified bottom vertical agent
/// strip; this row stays reserved for read-only session notices.
pub(crate) fn status_capsule_visible(state: &AppState) -> bool {
    state.read_only
}

/// Build the compact one-line status capsule bar for non-subagent notices.
pub(crate) fn status_capsule_line(
    state: &AppState,
    width: usize,
    theme: &Theme,
) -> Option<Line<'static>> {
    if width == 0 || !status_capsule_visible(state) {
        return None;
    }
    let label = state.read_only_label()?;
    let spans = vec![Span::styled(format!("[{label}]"), theme.warning)];
    Some(Line::from(truncate_spans(&spans, width)))
}
