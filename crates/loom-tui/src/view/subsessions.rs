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

/// Threshold (ms) after which a running subsession with no recorded activity
/// shows a subtle stalled indicator.
pub(crate) const STALLED_THRESHOLD_MS: u64 = 60_000;

/// Current Unix epoch time in milliseconds, when the system clock is valid.
pub(crate) fn now_epoch_ms() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
}

/// True when a running subsession's last activity timestamp is older than
/// [`STALLED_THRESHOLD_MS`].
pub(crate) fn is_stalled_ms(
    state: SubsessionState,
    last_activity_at_ms: Option<u64>,
    now_ms: Option<u64>,
) -> bool {
    matches!(state, SubsessionState::Running)
        && matches!(
            (last_activity_at_ms, now_ms),
            (Some(last), Some(now)) if now.saturating_sub(last) > STALLED_THRESHOLD_MS
        )
}

/// Effective elapsed duration in milliseconds, falling back to live elapsed
/// time since `started_at_ms` while running.
pub(crate) fn effective_duration_ms(
    state: SubsessionState,
    duration_ms: Option<u64>,
    started_at_ms: Option<u64>,
    now_ms: Option<u64>,
) -> Option<u64> {
    if let Some(ms) = duration_ms {
        return Some(ms);
    }
    if matches!(state, SubsessionState::Running)
        && let (Some(start), Some(now)) = (started_at_ms, now_ms)
    {
        return Some(now.saturating_sub(start));
    }
    None
}

/// Compact token/cost summary (for example `1.2k tok · $0.0042`).
pub(crate) fn format_usage_compact(usage: &loom_app_client::SessionUsageSummary) -> String {
    let total = usage
        .input_tokens
        .saturating_add(usage.output_tokens)
        .saturating_add(usage.cache_read_input_tokens)
        .saturating_add(usage.cache_creation_input_tokens);
    let tok = if total >= 1_000_000 {
        format!("{:.1}M tok", total as f64 / 1_000_000.0)
    } else if total >= 1_000 {
        format!("{:.1}k tok", total as f64 / 1_000.0)
    } else {
        format!("{total} tok")
    };
    match usage.cost_usd {
        Some(cost) if cost >= 0.01 => format!("{tok} · ${cost:.2}"),
        Some(cost) => format!("{tok} · ${cost:.4}"),
        None => tok,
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
/// strip; this row stays reserved for read-only and interrupted-session notices.
pub(crate) fn status_capsule_visible(state: &AppState) -> bool {
    state.read_only || (state.resumable && !state.running)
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
    let mut spans = Vec::new();
    if state.read_only
        && let Some(label) = state.read_only_label()
    {
        spans.push(Span::styled(format!("[{label}]"), theme.warning));
    }
    if state.resumable && !state.running {
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", theme.dim));
        }
        spans.push(Span::styled(
            "Session interrupted — run /continue [note] to resume",
            theme.warning,
        ));
    }
    (!spans.is_empty()).then(|| Line::from(truncate_spans(&spans, width)))
}

#[cfg(test)]
mod tests {
    use super::format_usage_compact;
    use loom_app_client::SessionUsageSummary;

    #[test]
    fn subsession_token_summary_includes_cached_and_cache_write_tokens() {
        let summary = SessionUsageSummary {
            input_tokens: 5_000,
            output_tokens: 5_000,
            cache_read_input_tokens: 880_000,
            cache_creation_input_tokens: 20_000,
            reasoning_tokens: None,
            cost_usd: None,
        };
        assert_eq!(format_usage_compact(&summary), "910.0k tok");
    }
}
