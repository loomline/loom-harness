//! Status capsule bar and formatting helpers for subsessions and non-blocking
//! child approvals.

use loom_app_client::{SubsessionDescriptor, SubsessionPhase, SubsessionState};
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
pub(crate) fn status_capsule_visible(state: &AppState) -> bool {
    state.read_only
        || state.subsession.is_some()
        || !state.subsessions.is_empty()
        || !state.child_pending_approvals.is_empty()
}

/// Build the compact one-line status capsule bar summarizing active subsessions,
/// child-tab lifecycle state, read-only status, and bubbled approvals.
pub(crate) fn status_capsule_line(
    state: &AppState,
    width: usize,
    theme: &Theme,
) -> Option<Line<'static>> {
    if width == 0 || !status_capsule_visible(state) {
        return None;
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    let push_sep = |spans: &mut Vec<Span<'static>>| {
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", theme.dim));
        }
    };

    if let Some(label) = state.read_only_label() {
        spans.push(Span::styled(format!("[{label}]"), theme.warning));
    }

    if let Some(desc) = state.subsession.as_ref() {
        push_sep(&mut spans);
        push_descriptor_capsule(&mut spans, desc, theme);
    }

    if !state.subsessions.is_empty() {
        let mut running = 0usize;
        let mut idle = 0usize;
        let mut paused = 0usize;
        let mut errors = 0usize;
        let mut killed = 0usize;
        for desc in &state.subsessions {
            match desc.state {
                SubsessionState::Running => running += 1,
                SubsessionState::Idle => idle += 1,
                SubsessionState::Paused => paused += 1,
                SubsessionState::Failed
                | SubsessionState::TimedOut
                | SubsessionState::Interrupted => errors += 1,
                SubsessionState::Killed => killed += 1,
                _ => {}
            }
        }
        let mut counts = Vec::new();
        if running > 0 {
            counts.push((format!("{running} running"), theme.status));
        }
        if idle > 0 {
            counts.push((format!("{idle} idle"), theme.success));
        }
        if paused > 0 {
            counts.push((format!("{paused} paused"), theme.warning));
        }
        if errors > 0 {
            counts.push((format!("{errors} error"), theme.error));
        }
        if killed > 0 {
            counts.push((format!("{killed} killed"), theme.dim));
        }
        if !counts.is_empty() {
            push_sep(&mut spans);
            for (index, (text, style)) in counts.into_iter().enumerate() {
                if index > 0 {
                    spans.push(Span::styled(" · ", theme.dim));
                }
                spans.push(Span::styled(text, style));
            }
        }
        // Highlight the first active child's phase/model/duration/color when
        // viewing the parent session.
        if state.subsession.is_none()
            && let Some(active) = state
                .subsessions
                .iter()
                .find(|d| d.state == SubsessionState::Running)
                .or_else(|| state.subsessions.first())
        {
            push_sep(&mut spans);
            let accent = map_semantic_color(active.color.as_deref(), theme);
            let label = if active.label.trim().is_empty() {
                &active.child_session_id
            } else {
                &active.label
            };
            spans.push(Span::styled(
                format!("● {}", sanitize_inline(label)),
                accent,
            ));
            spans.push(Span::styled(
                format!(" [{}]", format_subsession_phase(active.phase)),
                theme.dim,
            ));
            if let Some(model) = active.model.as_deref().filter(|m| !m.trim().is_empty()) {
                spans.push(Span::styled(
                    format!(" {}", sanitize_inline(model)),
                    theme.footer,
                ));
            }
            if let Some(ms) = active.duration_ms {
                spans.push(Span::styled(
                    format!(" {}", format_duration_ms(ms)),
                    theme.dim,
                ));
            }
        }
    }

    if let Some(badge) = pending_approval_badge(state.child_pending_approval_count()) {
        push_sep(&mut spans);
        spans.push(Span::styled(format!("! {badge} (Alt+A)"), theme.warning));
    }

    (!spans.is_empty()).then(|| Line::from(truncate_spans(&spans, width)))
}

fn push_descriptor_capsule(
    spans: &mut Vec<Span<'static>>,
    desc: &SubsessionDescriptor,
    theme: &Theme,
) {
    let accent = map_semantic_color(desc.color.as_deref(), theme);
    let label = if desc.label.trim().is_empty() {
        &desc.child_session_id
    } else {
        &desc.label
    };
    spans.push(Span::styled(
        format!("● {}", sanitize_inline(label)),
        accent,
    ));
    spans.push(Span::styled(" ", theme.dim));
    spans.push(Span::styled(
        format_subsession_state(desc.state, desc.pause_reason.as_deref()),
        state_style(desc.state, theme),
    ));
    spans.push(Span::styled(
        format!(" ({})", format_subsession_phase(desc.phase)),
        theme.dim,
    ));
    if let Some(model) = desc.model.as_deref().filter(|m| !m.trim().is_empty()) {
        spans.push(Span::styled(
            format!(" · {}", sanitize_inline(model)),
            theme.footer,
        ));
    }
    if let Some(ms) = desc.duration_ms {
        spans.push(Span::styled(
            format!(" · {}", format_duration_ms(ms)),
            theme.dim,
        ));
    }
}
