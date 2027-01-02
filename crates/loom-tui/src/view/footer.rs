//! Footer status line composition with 4-tier progressive width degradation.

use loom_app_client::{ActiveBackgroundWork, ExtensionStateLevel};
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::theme::Theme;
use crate::width::truncate_with_ellipsis;

use super::footer_priority::{FooterSegment, FooterTier, compose_prioritized_footer};
use super::format::{
    activity_label, compact_tokens, context_usage_percent, format_cache_hit, format_context_usage,
    format_tok_per_sec, is_cache_dilution_only, is_true_cache_miss, sanitize_inline, spinner_frame,
    truncate_spans,
};

/// Build the footer line for the current state, fitting exactly `width` cells.
#[cfg(test)]
pub(crate) fn footer_line(state: &AppState, width: usize, theme: &Theme) -> Line<'static> {
    footer_line_with_composer(state, width, true, theme)
}

/// Build the footer line knowing whether the composer top border is visible
/// (so busy activity status is never duplicated across both rows).
#[cfg(test)]
pub(crate) fn footer_line_with_composer(
    state: &AppState,
    width: usize,
    composer_visible: bool,
    theme: &Theme,
) -> Line<'static> {
    footer_line_with_composer_layout(state, width, composer_visible, 0, theme)
}

/// Build the footer line knowing composer visibility and how many lines are
/// hidden above the composer window (affecting the `↑ N more` border title).
pub(crate) fn footer_line_with_composer_layout(
    state: &AppState,
    width: usize,
    composer_visible: bool,
    composer_hidden_above: usize,
    theme: &Theme,
) -> Line<'static> {
    if state.history_search.is_active() {
        return history_search_footer_line(state, width, theme);
    }
    if state.search.is_active() {
        return super::search::search_footer_line(state, width, theme);
    }
    let left = footer_left_segments_for_width(
        state,
        composer_visible,
        Some(width),
        composer_hidden_above,
        theme,
    );
    let right = footer_right_segments(state, composer_visible, theme);
    Line::from(compose_prioritized_footer(&left, &right, width, theme))
}

const HISTORY_SEARCH_PREFIX: &str = "reverse-i-search: ";

/// Footer line shown while `Ctrl+R` reverse history search is active.
pub(crate) fn history_search_footer_line(
    state: &AppState,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    use ratatui::style::Modifier;
    let query = sanitize_inline(state.history_search.query());
    let position = match state.history_search.selected_position() {
        Some((selected, total)) => format!("[{selected}/{total}]"),
        None => "[no match]".to_string(),
    };
    let mut spans = vec![
        Span::styled(
            HISTORY_SEARCH_PREFIX.to_string(),
            theme.accent.add_modifier(Modifier::BOLD),
        ),
        Span::styled(query, theme.base),
        Span::styled(format!("  {position}"), theme.footer),
    ];
    if let Some(entry) = state
        .history_search
        .selected_entry(state.composer.history())
    {
        let preview = sanitize_inline(&entry.plain_text());
        spans.push(Span::styled(format!("  {preview}"), theme.dim));
    }
    Line::from(truncate_spans(&spans, width))
}

/// Column of the query cursor within the reverse history-search footer line.
pub(crate) fn history_search_footer_cursor(state: &AppState, width: usize) -> Option<usize> {
    if width == 0 {
        return None;
    }
    let query = sanitize_inline(state.history_search.query());
    let column =
        crate::width::display_width(HISTORY_SEARCH_PREFIX) + crate::width::display_width(&query);
    Some(column.min(width - 1))
}

/// Left-aligned footer segments tagged with degradation priority tiers:
/// - `Critical`: select-mode hint, `! N approvals`, reconnect/alert, status hint, pager/paused/read-only.
/// - `High`: `⚠ N` diagnostics badge, Vim mode, host footer descriptors (model/permission/plan/thinking).
/// - `Normal`: footer metadata, extension states, `PgUp: older history`.
/// - `Low`: brand label, session id, scroll percentage.
fn footer_left_segments_for_width(
    state: &AppState,
    composer_visible: bool,
    composer_width: Option<usize>,
    composer_hidden_above: usize,
    theme: &Theme,
) -> Vec<FooterSegment> {
    let mut segs = Vec::new();
    if let Some(brand) = state
        .welcome
        .as_ref()
        .and_then(|welcome| welcome.brand_label.as_deref())
    {
        let brand = sanitize_inline(brand);
        let brand = brand.trim();
        if !brand.is_empty() {
            segs.push(FooterSegment::text(FooterTier::Low, brand, theme.accent));
        }
    }
    if state.transcript_pager_active {
        segs.push(FooterSegment::text(
            FooterTier::Critical,
            "transcript · Esc/q close · Ctrl+F search · v select · y copy",
            theme.accent,
        ));
    }
    if let Some(label) = state.vim.mode_label() {
        segs.push(FooterSegment::text(FooterTier::High, label, theme.accent));
    }
    if state.select_mode.is_active() {
        segs.push(FooterSegment::text(
            FooterTier::Critical,
            "select: arrows move · v select · y copy · q quote · Esc exit",
            theme.accent,
        ));
    }
    if let Some(label) = state.read_only_label() {
        segs.push(FooterSegment::text(
            FooterTier::Critical,
            label,
            theme.warning,
        ));
    }
    if let Some(reason) = trimmed_field(state.pause_reason.as_deref()) {
        segs.push(FooterSegment::text(
            FooterTier::Critical,
            format!("paused: {reason}"),
            theme.warning,
        ));
    } else if state.status == loom_app_client::SessionStatus::Paused {
        segs.push(FooterSegment::text(
            FooterTier::Critical,
            "paused",
            theme.warning,
        ));
    }
    if state.resumable {
        segs.push(FooterSegment::text(
            FooterTier::Critical,
            "resumable",
            theme.warning,
        ));
    }
    if state.terminal_mode == crate::term::TerminalMode::Inline
        && !state.transcript_pager_active
        && state.history_cursor.is_some()
        && !state.history_loading
    {
        segs.push(FooterSegment::text(
            FooterTier::Normal,
            "PgUp: older history",
            theme.footer,
        ));
    }
    if let Some(badge) =
        super::subsessions::pending_approval_badge(state.child_pending_approval_count())
    {
        segs.push(FooterSegment::text(
            FooterTier::Critical,
            format!("! {badge}"),
            theme.warning,
        ));
    }
    if state.connection_lost {
        let label = state.connection_lost_label();
        segs.push(FooterSegment::text(
            FooterTier::Critical,
            label,
            theme.warning,
        ));
    } else if let Some(alert) = state.persistent_alert.as_deref() {
        let alert = sanitize_inline(alert);
        let alert = alert.trim();
        if !alert.is_empty() {
            segs.push(FooterSegment::text(
                FooterTier::Critical,
                alert,
                theme.error,
            ));
        }
    }
    if let Some(hint) = state.status_hint.as_deref() {
        let hint = sanitize_inline(hint);
        let hint = hint.trim();
        if !hint.is_empty() {
            segs.push(FooterSegment::text(
                FooterTier::Critical,
                hint,
                theme.warning,
            ));
        }
    }
    if state.has_fullscreen_transcript() && !state.transcript.is_following() {
        let total = state.transcript.viewport_total();
        let height = state.transcript.viewport_height();
        let max_top = total.saturating_sub(height);
        let indicator = if max_top > 0 {
            let pct = (state.transcript.viewport_offset().min(max_top) as u64)
                .saturating_mul(100)
                .checked_div(max_top as u64)
                .unwrap_or(0);
            Some(format!("↑ {pct}%"))
        } else if state.history_cursor.is_some() {
            Some("↑ older history".to_string())
        } else {
            None
        };
        if let Some(label) = indicator {
            segs.push(FooterSegment::text(FooterTier::Low, label, theme.dim));
        }
    }
    if let Some(badge) = state.diagnostics_badge_label() {
        segs.push(FooterSegment::text(FooterTier::High, badge, theme.warning));
    }
    if state.show_session_id {
        segs.push(FooterSegment::text(
            FooterTier::Low,
            session_label(state),
            theme.footer,
        ));
    }
    for text in footer_metadata(state) {
        segs.push(FooterSegment::text(FooterTier::Normal, text, theme.footer));
    }
    for extension_state in &state.extension_states {
        let Some(status) = extension_state.status.as_ref() else {
            continue;
        };
        let text = sanitize_inline(&status.text);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let key = sanitize_inline(&extension_state.key);
        let key = key.trim();
        let label = if key.is_empty() {
            text.to_string()
        } else {
            format!("{key}: {text}")
        };
        let style = match status.level {
            ExtensionStateLevel::Info => theme.footer,
            ExtensionStateLevel::Warning => theme.warning,
            ExtensionStateLevel::Error => theme.error,
            ExtensionStateLevel::Success => theme.success,
            _ => theme.footer,
        };
        segs.push(FooterSegment::text(FooterTier::Normal, label, style));
    }
    for (label, style) in super::ui_descriptors::footer_descriptor_segments(state, theme) {
        segs.push(FooterSegment::text(FooterTier::High, label, style));
    }
    let has_footer_descriptor = |id: &str| {
        state
            .ui_descriptors
            .values()
            .any(|desc| desc.slot == loom_app_client::UiSlot::Footer && desc.id == id)
    };
    if !has_footer_descriptor("model")
        && let Some(model) = trimmed_field(state.info.model.as_deref())
    {
        segs.push(FooterSegment::text(FooterTier::High, model, theme.footer));
    }
    if !has_footer_descriptor("thinking")
        && let Some(level) = trimmed_field(state.info.thinking_level.as_deref())
    {
        segs.push(FooterSegment::text(
            FooterTier::High,
            format!("thinking: {level}"),
            theme.footer,
        ));
    }
    if let Some(mode_id) = state.info.permission_mode.as_deref()
        && !has_footer_descriptor("permission")
    {
        let risk = state
            .capabilities
            .permission_mode_descriptors
            .iter()
            .find(|desc| desc.id == mode_id)
            .and_then(|desc| desc.risk);
        // When the composer is visible and wide enough to display the high-risk
        // badge (`! <label> · high risk`), avoid duplicating it in the single-row
        // footer where it crowds out extension status and context usage on
        // 80–100 col terminals. If the terminal is too narrow to show the
        // border badge, keep `perm:` visible in the footer.
        let high_risk_on_border = risk == Some(loom_app_client::PermissionModeRisk::High)
            && composer_visible
            && composer_width.is_none_or(|w| {
                super::composer::composer_shows_high_risk_badge(
                    state,
                    theme,
                    w,
                    composer_hidden_above,
                )
            });
        if !high_risk_on_border {
            let mode_label =
                crate::app::permission_modes::mode_display_label(&state.capabilities, mode_id);
            let label = format!("perm: {mode_label}");
            let style = match risk {
                Some(loom_app_client::PermissionModeRisk::High) => theme.error,
                Some(loom_app_client::PermissionModeRisk::Medium) => theme.warning,
                Some(loom_app_client::PermissionModeRisk::Low) | None => theme.footer,
            };
            segs.push(FooterSegment::text(FooterTier::High, label, style));
        }
    }
    segs
}

/// Right-aligned footer segments tagged with degradation priority tiers.
/// USD `$cost` is intentionally omitted from the single-row footer (kept in
/// `/cost` and `/status`); live/recent `tok/s` appears alongside `cache XX.X%`.
pub(crate) fn footer_right_segments(
    state: &AppState,
    composer_visible: bool,
    theme: &Theme,
) -> Vec<FooterSegment> {
    let mut segs = Vec::new();
    let dim_activity = state.status_hint.is_some() || state.persistent_alert.is_some();
    if let Some(context) = &state.context {
        let percent = context_usage_percent(context);
        let ctx_style = if percent >= 90 {
            theme.error
        } else if percent >= 70 {
            theme.warning
        } else {
            theme.footer
        };
        if state.context_window_pending_usage.is_some() {
            segs.push(FooterSegment::text(
                FooterTier::High,
                format!("ctx ?/{}", compact_tokens(context.context_window)),
                theme.footer,
            ));
        } else {
            segs.push(FooterSegment::text(
                FooterTier::High,
                format_context_usage(context),
                ctx_style,
            ));
            if let Some(cache) = format_cache_hit(context) {
                let cache_style = if is_true_cache_miss(context) && !is_cache_dilution_only(context)
                {
                    theme.warning
                } else {
                    theme.footer
                };
                segs.push(FooterSegment::text(FooterTier::Normal, cache, cache_style));
            }
        }
    }
    if let Some(tok_s) = state.output_tokens_per_sec.and_then(format_tok_per_sec) {
        segs.push(FooterSegment::text(FooterTier::Normal, tok_s, theme.footer));
    }
    // While busy and composer is visible, active work is embedded in the
    // composer top border alongside the spinner; show it here when idle or
    // when the composer box is collapsed on tiny viewports.
    if (!state.activity.is_busy() || !composer_visible)
        && let Some(label) = state.active_work.as_ref().and_then(format_active_work)
    {
        segs.push(FooterSegment::text(FooterTier::Normal, label, theme.status));
    }
    if state.is_waiting_for_input() {
        segs.push(FooterSegment::text(
            FooterTier::Critical,
            "waiting for input",
            theme.warning,
        ));
    } else if !composer_visible
        && state.activity.is_busy()
        && let Some(label) = activity_label(state.activity)
    {
        let spinner_style = if dim_activity {
            theme.dim
        } else {
            theme.status
        };
        let label_style = if dim_activity {
            theme.dim
        } else {
            theme.footer
        };
        segs.push(FooterSegment::spans(
            FooterTier::Critical,
            vec![
                Span::styled(spinner_frame(state.spinner_tick).to_string(), spinner_style),
                Span::styled(format!(" {label}"), label_style),
            ],
        ));
    }
    if state.transcript.has_unseen_output() {
        segs.push(FooterSegment::text(
            FooterTier::Critical,
            "↓ new output",
            theme.warning,
        ));
    }
    segs
}

fn format_active_work(work: &ActiveBackgroundWork) -> Option<String> {
    let mut parts = Vec::new();
    if work.background_tasks > 0 {
        let noun = if work.background_tasks == 1 {
            "task"
        } else {
            "tasks"
        };
        parts.push(format!("{} {noun}", work.background_tasks));
    }
    if work.subagents > 0 {
        let noun = if work.subagents == 1 {
            "agent"
        } else {
            "agents"
        };
        parts.push(format!("{} {noun}", work.subagents));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Generic footer metadata supplied through `SessionInfo.metadata["footer"]`.
///
/// Accepts a string or an array of strings; control characters are sanitized
/// and empty entries are skipped.
fn footer_metadata(state: &AppState) -> Vec<String> {
    let Some(value) = state.info.metadata.get("footer") else {
        return Vec::new();
    };
    let items: Vec<&str> = match value {
        serde_json::Value::String(text) => vec![text.as_str()],
        serde_json::Value::Array(values) => values
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect(),
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|text| trimmed_field(Some(text)))
        .collect()
}

fn trimmed_field(value: Option<&str>) -> Option<String> {
    let value = sanitize_inline(value?);
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn session_label(state: &AppState) -> String {
    if let Some(name) = trimmed_field(state.info.name.as_deref()) {
        return name;
    }
    let id = sanitize_inline(&state.session_id);
    let id = id.trim();
    if id.is_empty() {
        "(session)".to_string()
    } else {
        truncate_with_ellipsis(id, 12)
    }
}

/// Place left and right spans on one row of `width` cells.
///
/// The right side is kept intact when it fits; the left side is truncated
/// first. Very narrow widths truncate both sides so the result never exceeds
/// `width`.
pub(crate) fn compose_footer(
    left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    width: usize,
) -> Vec<Span<'static>> {
    use super::format::spans_width;
    if width == 0 {
        return Vec::new();
    }
    if right.is_empty() {
        return truncate_spans(&left, width);
    }
    if left.is_empty() {
        let right = truncate_spans(&right, width);
        let used = spans_width(&right);
        let mut out = Vec::new();
        let pad = width.saturating_sub(used);
        if pad > 0 {
            out.push(Span::raw(" ".repeat(pad)));
        }
        out.extend(right);
        return out;
    }

    let left_width = spans_width(&left);
    let right_width = spans_width(&right);
    if left_width + right_width < width {
        let mut out = left;
        out.push(Span::raw(" ".repeat(width - left_width - right_width)));
        out.extend(right);
        return out;
    }
    if right_width < width {
        let left_budget = width - right_width - 1;
        let mut out = truncate_spans(&left, left_budget);
        let used = spans_width(&out);
        let gap = width.saturating_sub(used + right_width).max(1);
        out.push(Span::raw(" ".repeat(gap)));
        out.extend(right);
        return out;
    }

    let right_budget = width / 2;
    let left_budget = width.saturating_sub(right_budget + 1);
    let left = truncate_spans(&left, left_budget);
    let right = truncate_spans(&right, right_budget);
    let used = spans_width(&left) + spans_width(&right);
    let mut out = left;
    let gap = width.saturating_sub(used);
    if gap > 0 {
        out.push(Span::raw(" ".repeat(gap)));
    }
    out.extend(right);
    out
}
