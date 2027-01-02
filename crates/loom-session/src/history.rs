//! Pre-compaction canonical session history search and paginated entry reading.

use std::collections::HashSet;

use loom_artifacts::{DEFAULT_CONTEXT_READ_PAGE_BYTES, floor_char_boundary, paginate_utf8};
use loom_compaction::CHARS_PER_TOKEN_ESTIMATE;
use loom_core::{
    ContentBlock, ContextTrust, ErrorKind, LoomError, MediaSource, Message, MessageProvenance,
    Role, tokenize_search_terms,
};
use serde::{Deserialize, Serialize};

use crate::entry::{EntryId, EntryKind, ExtensionContentVisibility, SessionEntry};
use crate::session::{Session, subagent_notification_message};

/// Default output token cap for [`search_session_history`].
pub const DEFAULT_HISTORY_SEARCH_MAX_TOKENS: usize = 1_500;

/// Default maximum number of hits returned by [`search_session_history`].
pub const DEFAULT_HISTORY_SEARCH_MAX_RESULTS: usize = 20;

const DEFAULT_SNIPPET_CHARS: usize = 240;

/// Query and budget controls for searching canonical session history (including
/// entries before the latest compaction boundary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySearchOptions {
    pub query: String,
    pub role_filter: Option<Role>,
    pub before_entry_id: Option<EntryId>,
    pub after_entry_id: Option<EntryId>,
    pub max_results: usize,
    pub max_tokens: usize,
}

impl Default for HistorySearchOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            role_filter: None,
            before_entry_id: None,
            after_entry_id: None,
            max_results: DEFAULT_HISTORY_SEARCH_MAX_RESULTS,
            max_tokens: DEFAULT_HISTORY_SEARCH_MAX_TOKENS,
        }
    }
}

impl HistorySearchOptions {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            ..Self::default()
        }
    }
}

/// One matching session entry returned by [`search_session_history`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySearchHit {
    pub entry_id: EntryId,
    pub handle: String,
    pub role: Option<Role>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<MessageProvenance>,
    pub snippet: String,
}

/// One UTF-8 page of rendered content from a canonical session entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEntryPage {
    pub handle: String,
    pub entry_id: EntryId,
    pub role: Option<Role>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<MessageProvenance>,
    pub content: String,
    pub offset: usize,
    pub next_offset: Option<usize>,
    pub total_bytes: usize,
    pub has_more: bool,
}

fn render_blocks(blocks: &[ContentBlock], out: &mut Vec<String>) {
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    out.push(text.clone());
                }
            }
            ContentBlock::Thinking { thinking, .. } => {
                if !thinking.is_empty() {
                    out.push(thinking.clone());
                }
            }
            ContentBlock::Hint { hint } => {
                if !hint.is_empty() {
                    out.push(hint.clone());
                }
            }
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                ..
            } => {
                out.push(format!("[tool_call:{name} id={id}] {arguments}"));
            }
            ContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                ..
            } => {
                let mut inner = Vec::new();
                render_blocks(content, &mut inner);
                let label = tool_name.as_deref().unwrap_or("tool");
                let status = if *is_error { " error" } else { "" };
                if inner.is_empty() {
                    out.push(format!("[tool_result:{label} id={tool_call_id}{status}]"));
                } else {
                    out.push(format!(
                        "[tool_result:{label} id={tool_call_id}{status}]\n{}",
                        inner.join("\n")
                    ));
                }
            }
            ContentBlock::Media {
                kind,
                media_type,
                source,
                name,
            } => {
                let source_label = match source {
                    MediaSource::Artifact(reference) => {
                        format!("blob:{}", reference.id.to_ascii_lowercase())
                    }
                    MediaSource::Url { url } => url.clone(),
                    MediaSource::Base64 { data } => format!("base64({} bytes)", data.len()),
                };
                match name.as_deref() {
                    Some(name) if !name.is_empty() => out.push(format!(
                        "[media:{kind:?} {media_type} name={name} source={source_label}]"
                    )),
                    _ => out.push(format!(
                        "[media:{kind:?} {media_type} source={source_label}]"
                    )),
                }
            }
            ContentBlock::Custom { kind, data } => {
                out.push(format!("[custom:{kind}] {data}"));
            }
        }
    }
}

fn render_message(message: &Message) -> String {
    let mut parts = Vec::new();
    render_blocks(&message.content, &mut parts);
    parts.join("\n")
}

struct RenderedEntry {
    role: Option<Role>,
    kind: &'static str,
    provenance: Option<MessageProvenance>,
    content: String,
}

fn extension_input_provenance(
    extension: &str,
    source: &str,
    message: &Message,
) -> Option<MessageProvenance> {
    if let Some(existing) = &message.provenance {
        return Some(existing.clone());
    }
    let source = if source.is_empty() {
        format!("extension:{extension}")
    } else {
        source.to_string()
    };
    Some(MessageProvenance {
        source,
        trust: ContextTrust::Untrusted,
        kind: "extension_input".to_string(),
    })
}

fn render_searchable_entry(entry: &SessionEntry) -> Option<RenderedEntry> {
    match &entry.kind {
        EntryKind::Message { message } => Some(RenderedEntry {
            role: Some(message.role),
            kind: "message",
            provenance: message.provenance.clone(),
            content: render_message(message),
        }),
        EntryKind::Compaction { summary, .. } => Some(RenderedEntry {
            role: None,
            kind: "compaction",
            provenance: None,
            content: summary.clone(),
        }),
        EntryKind::BranchSummary { summary, .. } => Some(RenderedEntry {
            role: Some(Role::User),
            kind: "branch_summary",
            provenance: None,
            content: summary.clone(),
        }),
        EntryKind::SubagentNotification {
            child_session_id,
            kind,
            text,
            definition,
            ..
        } => Some(RenderedEntry {
            role: Some(Role::User),
            kind: "subagent_notification",
            provenance: None,
            content: subagent_notification_message(
                *kind,
                child_session_id,
                definition.as_deref(),
                text,
            ),
        }),
        EntryKind::ExtensionInput {
            extension,
            source,
            message,
            ..
        } => Some(RenderedEntry {
            role: Some(message.role),
            kind: "extension_input",
            provenance: extension_input_provenance(extension, source, message),
            content: render_message(message),
        }),
        EntryKind::ExtensionContent {
            visibility: ExtensionContentVisibility::UserOnly,
            ..
        } => None,
        EntryKind::ExtensionContent {
            provenance,
            content,
            ..
        } => {
            let mut parts = Vec::new();
            render_blocks(content, &mut parts);
            Some(RenderedEntry {
                role: Some(Role::User),
                kind: "extension_content",
                provenance: Some(provenance.clone()),
                content: parts.join("\n"),
            })
        }
        EntryKind::CustomMessage {
            custom_type,
            content,
            display: true,
            ..
        } => {
            let rendered_content = match content {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            Some(RenderedEntry {
                role: Some(Role::User),
                kind: "custom_message",
                provenance: Some(MessageProvenance {
                    source: format!("boundary:{custom_type}"),
                    trust: ContextTrust::Untrusted,
                    kind: "custom_message".to_string(),
                }),
                content: rendered_content,
            })
        }
        _ => None,
    }
}

fn render_any_entry(entry: &SessionEntry) -> Result<RenderedEntry, LoomError> {
    if let Some(rendered) = render_searchable_entry(entry) {
        return Ok(rendered);
    }
    match &entry.kind {
        EntryKind::ExtensionContent {
            visibility: ExtensionContentVisibility::UserOnly,
            ..
        }
        | EntryKind::CustomMessage { display: false, .. } => Err(LoomError::new(
            ErrorKind::Permission,
            format!(
                "session entry is not visible to model history: {}",
                entry.id
            ),
        )),
        EntryKind::Custom { data, namespace } => Ok(RenderedEntry {
            role: None,
            kind: "custom",
            provenance: None,
            content: match namespace.as_deref() {
                Some(ns) => format!("[custom:{ns}] {data}"),
                None => data.to_string(),
            },
        }),
        other => Ok(RenderedEntry {
            role: None,
            kind: "metadata",
            provenance: None,
            content: serde_json::to_string(other).unwrap_or_default(),
        }),
    }
}

fn extract_snippet(content: &str, query_tokens: &[String], max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total_chars = content.chars().count();
    if total_chars <= max_chars {
        return content.to_string();
    }

    let lower = content.to_lowercase();
    let match_byte = query_tokens
        .iter()
        .filter_map(|token| lower.find(token.as_str()))
        .min()
        .unwrap_or(0);

    // Map match_byte safely into `content` (note lowercasing can occasionally
    // change byte length for exotic Unicode; clamp to a valid char boundary).
    let approx_center_byte = floor_char_boundary(content, match_byte.min(content.len()));
    let center_char = content[..approx_center_byte].chars().count();
    let half = max_chars / 2;
    let start_char = center_char.saturating_sub(half);
    let end_char = (start_char + max_chars).min(total_chars);
    let start_char = end_char.saturating_sub(max_chars);

    let slice: String = content
        .chars()
        .skip(start_char)
        .take(end_char - start_char)
        .collect();
    let prefix = if start_char > 0 { "..." } else { "" };
    let suffix = if end_char < total_chars { "..." } else { "" };
    format!("{prefix}{slice}{suffix}")
}

fn estimate_hit_tokens(hit: &HistorySearchHit) -> usize {
    let mut chars = hit.entry_id.chars().count()
        + hit.handle.chars().count()
        + hit.kind.chars().count()
        + hit.snippet.chars().count();
    if let Some(prov) = &hit.provenance {
        chars += prov.source.chars().count() + prov.kind.chars().count() + 16;
    }
    chars.div_ceil(CHARS_PER_TOKEN_ESTIMATE)
}

/// Search canonical session history along `session.current_path()`, including
/// entries that precede the latest compaction boundary.
///
/// Matches case-insensitively across tokenized query terms, honors optional
/// role and `[after_entry_id, before_entry_id]` bounds, and enforces both
/// `max_results` and `max_tokens` (default `1_500`).
pub fn search_session_history(
    session: &Session,
    options: &HistorySearchOptions,
) -> Result<Vec<HistorySearchHit>, LoomError> {
    let path = session.current_path()?;
    if path.is_empty() {
        return Ok(Vec::new());
    }

    let start = match options.after_entry_id.as_deref() {
        Some(after_id) => {
            let pos = path
                .iter()
                .position(|entry| entry.id == after_id)
                .ok_or_else(|| {
                    LoomError::new(
                        ErrorKind::NotFound,
                        format!("after_entry_id not found on current path: {after_id}"),
                    )
                })?;
            pos + 1
        }
        None => 0,
    };

    let end = match options.before_entry_id.as_deref() {
        Some(before_id) => path
            .iter()
            .position(|entry| entry.id == before_id)
            .ok_or_else(|| {
                LoomError::new(
                    ErrorKind::NotFound,
                    format!("before_entry_id not found on current path: {before_id}"),
                )
            })?,
        None => path.len(),
    };

    if start >= end {
        return Ok(Vec::new());
    }

    let mut seen_tokens = HashSet::new();
    let query_tokens: Vec<String> = tokenize_search_terms(&options.query)
        .into_iter()
        .filter(|token| seen_tokens.insert(token.clone()))
        .collect();
    if query_tokens.is_empty() {
        return Ok(Vec::new());
    }

    let needle_lower = options.query.trim().to_lowercase();
    let max_results = if options.max_results == 0 {
        DEFAULT_HISTORY_SEARCH_MAX_RESULTS
    } else {
        options.max_results
    };
    let max_tokens = if options.max_tokens == 0 {
        DEFAULT_HISTORY_SEARCH_MAX_TOKENS
    } else {
        options.max_tokens
    };

    let mut scored: Vec<(usize, usize, HistorySearchHit)> = Vec::new();
    for (offset_idx, entry) in path[start..end].iter().enumerate() {
        let Some(rendered) = render_searchable_entry(entry) else {
            continue;
        };
        if let Some(expected_role) = options.role_filter
            && rendered.role != Some(expected_role)
        {
            continue;
        }
        if rendered.content.is_empty() {
            continue;
        }

        let lower = rendered.content.to_lowercase();
        let entry_tokens: HashSet<String> = tokenize_search_terms(&rendered.content)
            .into_iter()
            .collect();

        let all_match = query_tokens
            .iter()
            .all(|token| entry_tokens.contains(token) || lower.contains(token.as_str()));
        if !all_match {
            continue;
        }

        let mut score = query_tokens
            .iter()
            .map(|token| lower.matches(token.as_str()).count().max(1))
            .sum::<usize>();
        if !needle_lower.is_empty() && lower.contains(&needle_lower) {
            score += 10;
        }

        let snippet = extract_snippet(&rendered.content, &query_tokens, DEFAULT_SNIPPET_CHARS);
        let hit = HistorySearchHit {
            entry_id: entry.id.clone(),
            handle: format!("entry:{}", entry.id),
            role: rendered.role,
            kind: rendered.kind.to_string(),
            provenance: rendered.provenance,
            snippet,
        };
        scored.push((score, start + offset_idx, hit));
    }

    // Highest relevance first; break ties deterministically by canonical order.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut results = Vec::new();
    let mut used_tokens = 0usize;
    for (_, _, mut hit) in scored {
        if results.len() >= max_results {
            break;
        }
        let mut cost = estimate_hit_tokens(&hit);
        if used_tokens + cost > max_tokens {
            if results.is_empty() {
                let overhead_chars = hit.entry_id.chars().count()
                    + hit.handle.chars().count()
                    + hit.kind.chars().count()
                    + hit.provenance.as_ref().map_or(0, |prov| {
                        prov.source.chars().count() + prov.kind.chars().count() + 16
                    });
                let budget_chars = max_tokens.saturating_mul(CHARS_PER_TOKEN_ESTIMATE);
                if budget_chars > overhead_chars {
                    let snippet_budget = budget_chars - overhead_chars;
                    hit.snippet = hit.snippet.chars().take(snippet_budget).collect();
                    cost = estimate_hit_tokens(&hit);
                }
            }
            if used_tokens + cost > max_tokens {
                break;
            }
        }
        used_tokens += cost;
        results.push(hit);
    }

    Ok(results)
}

/// Read a UTF-8 page from a single canonical entry on `session.current_path()`
/// (including entries before a compaction boundary).
///
/// Paginates on UTF-8 character boundaries using `limit` bytes (defaulting to
/// [`DEFAULT_CONTEXT_READ_PAGE_BYTES`] when `limit == 0`).
pub fn read_session_entry_page(
    session: &Session,
    entry_id: &str,
    offset: usize,
    limit: usize,
) -> Result<SessionEntryPage, LoomError> {
    let trimmed = entry_id.trim();
    if trimmed.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "session entry id must not be empty",
        ));
    }
    let path = session.current_path()?;
    let entry = path
        .into_iter()
        .find(|candidate| candidate.id == trimmed)
        .ok_or_else(|| {
            LoomError::new(
                ErrorKind::NotFound,
                format!("session entry not found on current path: {trimmed}"),
            )
        })?;

    let rendered = render_any_entry(entry)?;
    let effective_limit = if limit == 0 {
        DEFAULT_CONTEXT_READ_PAGE_BYTES
    } else {
        limit
    };
    let (content, snapped_offset, next_offset, total_bytes, has_more) =
        paginate_utf8(&rendered.content, offset, effective_limit);

    Ok(SessionEntryPage {
        handle: format!("entry:{}", entry.id),
        entry_id: entry.id.clone(),
        role: rendered.role,
        provenance: rendered.provenance,
        content,
        offset: snapped_offset,
        next_offset,
        total_bytes,
        has_more,
    })
}
