//! Formatting, timestamp, and styled-span helpers shared by the view renderers.

use loom_app_client::ContextUsage;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::Activity;
use crate::theme::Theme;
use crate::width::{display_width, sanitize_text, truncate_to_width, truncate_with_ellipsis};

/// Braille spinner frames indexed by the spinner tick.
pub(crate) const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Sanitize untrusted text and flatten line breaks into single spaces.
pub(crate) fn sanitize_inline(text: &str) -> String {
    sanitize_text(text).replace('\n', " ")
}

/// Compact a token count to at most one decimal place (`64000` becomes `64k`).
pub(crate) fn compact_tokens(count: u64) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    if count < 1_000_000 {
        let whole = count / 1_000;
        let tenth = (count % 1_000) / 100;
        return if tenth == 0 {
            format!("{whole}k")
        } else {
            format!("{whole}.{tenth}k")
        };
    }
    let whole = count / 1_000_000;
    let tenth = (count % 1_000_000) / 100_000;
    if tenth == 0 {
        format!("{whole}M")
    } else {
        format!("{whole}.{tenth}M")
    }
}

/// Context-window usage percentage (floored integer, 0 when window is 0).
pub(crate) fn context_usage_percent(context: &ContextUsage) -> u64 {
    if context.context_window == 0 {
        0
    } else {
        context
            .prompt_tokens
            .saturating_mul(100)
            .checked_div(context.context_window)
            .unwrap_or(0)
    }
}

/// Render context-window usage as `ctx <used>/<window> <percent>%`.
pub(crate) fn format_context_usage(context: &ContextUsage) -> String {
    let percent = context_usage_percent(context);
    format!(
        "ctx {}/{} {}%",
        compact_tokens(context.prompt_tokens),
        compact_tokens(context.context_window),
        percent
    )
}

/// Provider breakpoint alignment jitter at or below this threshold is treated
/// as intact prefix retention rather than a cache miss.
pub(crate) const CACHE_MISS_NOISE_FLOOR_TOKENS: u64 = 1_024;

/// True when the latest main call had a prior prompt baseline and missed at
/// most [`CACHE_MISS_NOISE_FLOOR_TOKENS`] cached tokens (denominator dilution
/// rather than a true cache miss).
pub(crate) fn is_cache_dilution_only(context: &ContextUsage) -> bool {
    context.prev_prompt_tokens.is_some_and(|prev| prev > 0)
        && context
            .missed_cache_tokens
            .is_some_and(|missed| missed <= CACHE_MISS_NOISE_FLOOR_TOKENS)
}

/// True when the latest main call missed more than
/// [`CACHE_MISS_NOISE_FLOOR_TOKENS`] cached tokens from the previous prompt.
pub(crate) fn is_true_cache_miss(context: &ContextUsage) -> bool {
    context
        .missed_cache_tokens
        .is_some_and(|missed| missed > CACHE_MISS_NOISE_FLOOR_TOKENS)
}

/// Render cumulative session prompt cache hit percentage when reported.
pub(crate) fn format_session_cache_hit_percent(context: &ContextUsage) -> Option<u64> {
    let prompt = context.session_prompt_tokens?;
    if prompt == 0 {
        return None;
    }
    let read = context.session_cache_read_tokens.unwrap_or(0);
    Some(
        read.saturating_mul(100)
            .checked_div(prompt)
            .unwrap_or(0)
            .min(100),
    )
}

/// Render prompt cache hit ratio as `cache <percent>%` when the provider
/// reported cache token counters and `prompt_tokens > 0`.
pub(crate) fn format_cache_hit(context: &ContextUsage) -> Option<String> {
    if context.prompt_tokens == 0 {
        return None;
    }
    if context.cache_read_input_tokens.is_none() && context.cache_creation_input_tokens.is_none() {
        return None;
    }
    let cache_read = context.cache_read_input_tokens.unwrap_or(0);
    let percent = cache_read
        .saturating_mul(100)
        .checked_div(context.prompt_tokens)
        .unwrap_or(0)
        .min(100);
    Some(format!("cache {percent}%"))
}

/// Render an estimated USD cost with four decimals.
#[cfg(test)]
pub(crate) fn format_cost(cost: f64) -> String {
    if !cost.is_finite() {
        return "$?".to_string();
    }
    format!("${cost:.4}")
}

/// Render live or recent output token generation throughput as `<N> tok/s`.
pub(crate) fn format_tok_per_sec(rate: f64) -> Option<String> {
    if !rate.is_finite() || rate <= 0.0 {
        return None;
    }
    if rate >= 10.0 {
        Some(format!("{rate:.0} tok/s"))
    } else {
        Some(format!("{rate:.1} tok/s"))
    }
}

/// Spinner glyph for the current tick.
pub(crate) fn spinner_frame(tick: u64) -> &'static str {
    let index = (tick % SPINNER_FRAMES.len() as u64) as usize;
    SPINNER_FRAMES[index]
}

/// Short label for a busy activity; `None` for [`Activity::Idle`].
pub(crate) fn activity_label(activity: Activity) -> Option<String> {
    activity_label_at(activity, std::time::Instant::now())
}

/// Short label for a busy activity evaluated at `now` for live retry countdowns.
pub(crate) fn activity_label_at(activity: Activity, now: std::time::Instant) -> Option<String> {
    match activity {
        Activity::Idle => None,
        Activity::Working => Some("working".to_string()),
        Activity::Retrying {
            attempt,
            delay_ms,
            started_at,
            status_code,
        } => {
            let elapsed_ms = now.saturating_duration_since(started_at).as_millis() as u64;
            let remaining_ms = delay_ms.saturating_sub(elapsed_ms);
            let remaining_secs = remaining_ms.saturating_add(999) / 1_000;
            match status_code {
                Some(code) => Some(format!(
                    "retrying {attempt} in {remaining_secs}s · HTTP {code}"
                )),
                None => Some(format!("retrying {attempt} in {remaining_secs}s")),
            }
        }
        Activity::Compacting => Some("compacting".to_string()),
    }
}

/// Format Unix milliseconds as UTC `YYYY-MM-DD HH:MM`.
pub(crate) fn format_timestamp(ms: u64) -> String {
    let total_secs = ms / 1000;
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

/// Total terminal-cell width of a span sequence.
pub(crate) fn spans_width(spans: &[Span<'static>]) -> usize {
    spans
        .iter()
        .map(|span| display_width(span.content.as_ref()))
        .sum()
}

/// Truncate a span sequence to `width` cells, appending an ellipsis when cut.
pub(crate) fn truncate_spans(spans: &[Span<'static>], width: usize) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    if spans_width(spans) <= width {
        return spans.to_vec();
    }
    let target = width.saturating_sub(1);
    let mut out = Vec::new();
    let mut used = 0usize;
    let mut last_style = Style::default();
    for span in spans {
        let span_width = display_width(span.content.as_ref());
        if used + span_width <= target {
            used += span_width;
            last_style = span.style;
            out.push(span.clone());
            continue;
        }
        let remaining = target - used;
        let piece = truncate_to_width(span.content.as_ref(), remaining);
        if !piece.is_empty() {
            last_style = span.style;
            out.push(Span::styled(piece.to_string(), span.style));
        }
        break;
    }
    out.push(Span::styled("…".to_string(), last_style));
    out
}

/// Build a single truncated list row, padding selected rows with selection style.
pub(crate) fn styled_row(text: &str, selected: bool, width: usize, theme: &Theme) -> Line<'static> {
    let cleaned = sanitize_inline(text);
    let truncated = truncate_with_ellipsis(&cleaned, width);
    if selected {
        let used = display_width(&truncated);
        let mut spans = vec![Span::styled(truncated, theme.selection)];
        if used < width {
            spans.push(Span::styled(" ".repeat(width - used), theme.selection));
        }
        Line::from(spans)
    } else {
        Line::from(Span::styled(truncated, theme.base))
    }
}
