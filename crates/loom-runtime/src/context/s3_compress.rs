//! Formatter-aware truncation and 1-line+handle compression helpers for
//! [`super::s3_budget::S3BudgetGate`].

use loom_artifacts::extract_context_handle_refs;
use loom_compaction::{CHARS_PER_TOKEN_ESTIMATE, estimate_content_tokens, media_token_estimate};
use loom_core::{ContentBlock, Message};

use super::provenance::ProvenanceFormatter;

pub(crate) const S3_TRUNCATION_MARKER: &str = "\n...[s3 truncated]";
const INLINE_TRUNCATION_MARKER: &str = "...[s3 truncated]";

/// Estimate tokens of `message` AFTER applying `formatter` (when configured).
pub(crate) fn formatted_message_tokens(
    message: &Message,
    formatter: Option<&dyn ProvenanceFormatter>,
) -> usize {
    match formatter {
        Some(fmt) => {
            let mut probe = message.clone();
            fmt.format_s3_message(&mut probe);
            estimate_content_tokens(&probe.content)
        }
        None => estimate_content_tokens(&message.content),
    }
}

/// Truncate `blocks` to at most `max_chars` characters across all blocks
/// (UTF-8 safe). Transactional: leaves `blocks` unchanged when returning
/// `false`.
pub(crate) fn truncate_blocks_to_chars(blocks: &mut Vec<ContentBlock>, max_chars: usize) -> bool {
    if max_chars == 0 {
        return false;
    }

    let marker_chars = S3_TRUNCATION_MARKER.chars().count();
    let mut remaining_chars = max_chars;
    let mut out = Vec::with_capacity(blocks.len());

    for block in blocks.iter() {
        if remaining_chars == 0 {
            break;
        }
        match block {
            ContentBlock::Text { text } => {
                let len = text.chars().count();
                if len <= remaining_chars {
                    remaining_chars -= len;
                    out.push(ContentBlock::Text { text: text.clone() });
                } else {
                    out.push(ContentBlock::Text {
                        text: truncate_text(text, remaining_chars, marker_chars),
                    });
                    remaining_chars = 0;
                }
            }
            ContentBlock::Hint { hint } => {
                let len = hint.chars().count();
                if len <= remaining_chars {
                    remaining_chars -= len;
                    out.push(ContentBlock::Hint { hint: hint.clone() });
                } else {
                    out.push(ContentBlock::Hint {
                        hint: truncate_text(hint, remaining_chars, marker_chars),
                    });
                    remaining_chars = 0;
                }
            }
            other => {
                let block_chars = single_block_chars(other);
                if block_chars <= remaining_chars {
                    remaining_chars -= block_chars;
                    out.push(other.clone());
                }
            }
        }
    }

    if out.is_empty() {
        return false;
    }
    *blocks = out;
    true
}

/// Truncate `blocks` so `estimate_content_tokens(blocks) <= target_tokens`
/// without any `.min(target_tokens)` under-reporting. Transactional: leaves
/// `blocks` unchanged when returning `false`.
pub(crate) fn truncate_blocks_to_tokens(
    blocks: &mut Vec<ContentBlock>,
    target_tokens: usize,
) -> bool {
    if target_tokens == 0 {
        return false;
    }
    let max_chars = target_tokens.saturating_mul(CHARS_PER_TOKEN_ESTIMATE);
    let mut candidate = blocks.clone();
    if truncate_blocks_to_chars(&mut candidate, max_chars)
        && estimate_content_tokens(&candidate) <= target_tokens
    {
        *blocks = candidate;
        true
    } else {
        false
    }
}

/// Truncate `message` in place so its post-formatter token count is strictly
/// `<= target_tokens`. Uses binary search over body char budget so closing
/// delimiter escaping (`[/context-item]` -> `[\/context-item]`) and arbitrary
/// custom [`ProvenanceFormatter`] envelopes are accounted for accurately.
/// Transactional: leaves `message` unchanged when returning `false`.
pub(crate) fn truncate_message_to_formatted_tokens(
    message: &mut Message,
    target_tokens: usize,
    formatter: Option<&dyn ProvenanceFormatter>,
) -> bool {
    if target_tokens == 0 {
        return false;
    }
    if formatted_message_tokens(message, formatter) <= target_tokens {
        return !message.content.is_empty();
    }
    let Some(fmt) = formatter else {
        return truncate_blocks_to_tokens(&mut message.content, target_tokens);
    };

    let total_chars: usize = message.content.iter().map(single_block_chars).sum();
    let max_possible_chars =
        total_chars.min(target_tokens.saturating_mul(CHARS_PER_TOKEN_ESTIMATE));
    if max_possible_chars == 0 {
        return false;
    }

    let original = message.content.clone();
    let mut lo = 1usize;
    let mut hi = max_possible_chars;
    let mut best: Option<Vec<ContentBlock>> = None;

    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let mut candidate = message.clone();
        candidate.content = original.clone();
        if !truncate_blocks_to_chars(&mut candidate.content, mid) {
            // `mid` is too small to fit the smallest non-text block: search
            // larger char budgets rather than shrinking `hi`.
            lo = mid + 1;
        } else if formatted_message_tokens(&candidate, Some(fmt)) <= target_tokens {
            best = Some(candidate.content);
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }

    if let Some(content) = best {
        message.content = content;
        true
    } else {
        false
    }
}

/// Compress a plan / structured-summary item to a concise 1-line summary plus
/// any preserved handle (`blob:<sha256>`, `entry:<id>`, plan path, or handle
/// line) fitting within `max_chars`.
///
/// Single-line items without handles fall back to single-line truncation ending
/// with `S3_TRUNCATION_MARKER`. Transactional: leaves `blocks` unchanged when
/// returning `false`.
pub(crate) fn compress_plan_blocks_to_chars(
    blocks: &mut Vec<ContentBlock>,
    max_chars: usize,
) -> bool {
    if max_chars == 0 {
        return false;
    }

    let mut text_parts = Vec::new();
    let mut non_text = Vec::new();
    for block in blocks.iter() {
        match block {
            ContentBlock::Text { text } => text_parts.push(text.as_str()),
            ContentBlock::Hint { hint } => text_parts.push(hint.as_str()),
            other => non_text.push(other.clone()),
        }
    }
    if text_parts.is_empty() {
        return truncate_blocks_to_chars(blocks, max_chars);
    }

    let full_text = text_parts.join("\n");
    let handles = extract_plan_handles(&full_text);
    let is_multiline = full_text.contains('\n');

    if handles.is_empty() && !is_multiline {
        return truncate_blocks_to_chars(blocks, max_chars);
    }

    let summary_line = extract_headline(&full_text);
    let Some(compressed) = format_compressed_plan_line(&summary_line, &handles, max_chars) else {
        return false;
    };

    let mut remaining = max_chars.saturating_sub(compressed.chars().count());
    let mut out = vec![ContentBlock::text(compressed)];
    for block in non_text {
        let block_chars = single_block_chars(&block);
        if block_chars <= remaining {
            remaining -= block_chars;
            out.push(block);
        }
    }
    *blocks = out;
    true
}

/// Compress a plan / structured-summary `ContextItem` or `Message` blocks to a
/// 1-line summary + preserved handle fitting within `target_tokens` (unformatted).
/// Transactional: leaves `blocks` unchanged when returning `false`.
pub(crate) fn compress_plan_blocks_to_tokens(
    blocks: &mut Vec<ContentBlock>,
    target_tokens: usize,
) -> bool {
    if target_tokens == 0 {
        return false;
    }
    if estimate_content_tokens(blocks) <= target_tokens {
        return !blocks.is_empty();
    }
    let max_chars = target_tokens.saturating_mul(CHARS_PER_TOKEN_ESTIMATE);
    let mut candidate = blocks.clone();
    if compress_plan_blocks_to_chars(&mut candidate, max_chars)
        && estimate_content_tokens(&candidate) <= target_tokens
    {
        *blocks = candidate;
        true
    } else {
        false
    }
}

/// Compress a plan / structured-summary `Message` to a 1-line summary +
/// preserved handle whose post-formatter token count is strictly
/// `<= target_tokens`. Transactional: leaves `message` unchanged when returning
/// `false`.
pub(crate) fn compress_plan_message_to_formatted_tokens(
    message: &mut Message,
    target_tokens: usize,
    formatter: Option<&dyn ProvenanceFormatter>,
) -> bool {
    if target_tokens == 0 {
        return false;
    }
    if formatted_message_tokens(message, formatter) <= target_tokens {
        return !message.content.is_empty();
    }
    let Some(fmt) = formatter else {
        return compress_plan_blocks_to_tokens(&mut message.content, target_tokens);
    };

    let total_chars: usize = message.content.iter().map(single_block_chars).sum();
    let max_possible_chars = total_chars
        .max(256)
        .min(target_tokens.saturating_mul(CHARS_PER_TOKEN_ESTIMATE));
    if max_possible_chars == 0 {
        return false;
    }

    let original = message.content.clone();
    let mut lo = 1usize;
    let mut hi = max_possible_chars;
    let mut best: Option<Vec<ContentBlock>> = None;

    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let mut candidate = message.clone();
        candidate.content = original.clone();
        if !compress_plan_blocks_to_chars(&mut candidate.content, mid) {
            // `mid` is too small to fit even the primary handle: search larger
            // char budgets rather than shrinking `hi`.
            lo = mid + 1;
        } else if formatted_message_tokens(&candidate, Some(fmt)) <= target_tokens {
            best = Some(candidate.content);
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }

    if let Some(content) = best {
        message.content = content;
        true
    } else {
        false
    }
}

fn extract_plan_handles(text: &str) -> Vec<String> {
    let mut handles = Vec::new();
    for handle_ref in extract_context_handle_refs(text) {
        let canonical = handle_ref.canonical();
        if !handles.contains(&canonical) {
            handles.push(canonical);
        }
    }
    if !handles.is_empty() {
        return handles;
    }

    // Fall back to explicit handle/ref lines or `Current plan (<path>):` headers.
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        for prefix in [
            "handle:",
            "plan handle:",
            "plan_handle:",
            "artifact:",
            "ref:",
        ] {
            if lower.starts_with(prefix) {
                let value = line[prefix.len()..].trim();
                if !value.is_empty() && !handles.contains(&value.to_string()) {
                    handles.push(value.to_string());
                }
            }
        }
        if let Some(after) = line.strip_prefix("Current plan (")
            && let Some(end) = after.find(')')
        {
            let path = after[..end].trim();
            if !path.is_empty() && !handles.contains(&path.to_string()) {
                handles.push(path.to_string());
            }
        }
    }
    handles
}

fn is_handle_only_line(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    lower.starts_with("handle:")
        || lower.starts_with("plan handle:")
        || lower.starts_with("plan_handle:")
        || lower.starts_with("artifact:")
        || lower.starts_with("ref:")
        || lower.starts_with("blob:")
        || lower.starts_with("entry:")
}

fn extract_headline(text: &str) -> String {
    let preferred = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !is_handle_only_line(line))
        .or_else(|| text.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("");
    preferred.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn format_compressed_plan_line(
    headline: &str,
    handles: &[String],
    max_chars: usize,
) -> Option<String> {
    if handles.is_empty() {
        let marker = format!(" {INLINE_TRUNCATION_MARKER}");
        let marker_chars = marker.chars().count();
        if max_chars == 0 {
            return None;
        }
        if max_chars <= marker_chars {
            let trimmed: String = headline.chars().take(max_chars).collect();
            return (!trimmed.is_empty()).then_some(trimmed);
        }
        let head_budget = max_chars - marker_chars;
        let head: String = headline.chars().take(head_budget).collect();
        let head = head.trim_end();
        return Some(if head.is_empty() {
            INLINE_TRUNCATION_MARKER.to_string()
        } else {
            format!("{head}{marker}")
        });
    }

    // Greedily include as many handles (at least `handles[0]`) as fit within
    // `max_chars` instead of dropping the entire plan when multiple handles
    // together exceed the budget.
    let mut handle_str = String::new();
    let mut handle_chars = 0usize;
    for (idx, handle) in handles.iter().enumerate() {
        let sep_chars = if idx == 0 { 0 } else { 2 }; // ", "
        let h_chars = handle.chars().count();
        if handle_chars + sep_chars + h_chars > max_chars {
            break;
        }
        if idx > 0 {
            handle_str.push_str(", ");
        }
        handle_str.push_str(handle);
        handle_chars += sep_chars + h_chars;
    }
    if handle_chars == 0 {
        return None;
    }

    let suffix = format!(" {INLINE_TRUNCATION_MARKER} {handle_str}");
    let suffix_chars = suffix.chars().count();
    if max_chars >= suffix_chars {
        let head_budget = max_chars - suffix_chars;
        let head: String = headline.chars().take(head_budget).collect();
        let head = head.trim_end();
        if head.is_empty() {
            let compact = format!("{INLINE_TRUNCATION_MARKER} {handle_str}");
            if compact.chars().count() <= max_chars {
                return Some(compact);
            }
            return Some(handle_str);
        }
        return Some(format!("{head}{suffix}"));
    }

    // Tight budget where the full handle fits, with optional shortened headline.
    if max_chars > handle_chars + 1 {
        let head_budget = max_chars - handle_chars - 1;
        let head: String = headline.chars().take(head_budget).collect();
        let head = head.trim_end();
        if !head.is_empty() {
            return Some(format!("{head} {handle_str}"));
        }
    }
    Some(handle_str)
}

fn truncate_text(text: &str, max_chars: usize, marker_chars: usize) -> String {
    if max_chars <= marker_chars {
        return text.chars().take(max_chars).collect();
    }
    let head_chars = max_chars - marker_chars;
    let mut out: String = text.chars().take(head_chars).collect();
    out.push_str(S3_TRUNCATION_MARKER);
    out
}

pub(crate) fn single_block_chars(block: &ContentBlock) -> usize {
    match block {
        ContentBlock::Text { text } => text.chars().count(),
        ContentBlock::Thinking { thinking, .. } => thinking.chars().count(),
        ContentBlock::ToolCall {
            name, arguments, ..
        } => name.chars().count() + arguments.to_string().chars().count(),
        ContentBlock::ToolResult { content, .. } => content.iter().map(single_block_chars).sum(),
        ContentBlock::Media { kind, .. } => {
            media_token_estimate(kind).saturating_mul(CHARS_PER_TOKEN_ESTIMATE)
        }
        ContentBlock::Hint { hint } => hint.chars().count(),
        ContentBlock::Custom { kind, data } => {
            kind.chars().count() + data.to_string().chars().count()
        }
    }
}
