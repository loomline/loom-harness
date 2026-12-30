//! Bounded, provenance-split S3 error evidence contributor.
//!
//! Surfaces recent durable [`FailureRecord`]s (from `InvocationEnded.error`),
//! recent real tool errors (`is_error && !synthetic`), and compaction failure
//! summaries in S3 (`ephemeral_tail`) so the model sees actionable failure
//! facts without mutating historical transcript messages or leaking secrets.
//!
//! Security & budgeting invariants:
//! - Priority is [`PRIORITY_ERROR_EVIDENCE`] (`PRIORITY_GOAL - 10 = 90`): inside
//!   `S3Category::GoalOrError`, strictly below real user goals (`100`) and goal
//!   reminders (`95`) so `ext:goal` survives tight S3 budgets without trimming.
//! - Host/provider/runtime failure summaries emit as `ContextTrust::Trusted`
//!   (`source: "runtime:error_evidence"`).
//! - Untrusted tool/MCP/extension error text and hints emit as **separate**
//!   `ContextItem`s with `ContextTrust::Untrusted` (`source: "tool:<name>"` /
//!   `"mcp:<server>"` / `"ext:<id>"`) so provenance formatters wrap them in
//!   `trust="untrusted"` envelopes and escape literal `[/context-item]`.
//! - Buffered records decay after `retain_turns` successful turns and are
//!   purged immediately on `erase_for_security`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_compaction::estimate_content_tokens;
use loom_core::observability::redact_text;
use loom_core::{
    ContentBlock, ContextItem, ContextTrust, FailureOrigin, FailureRecord, Hook, LoomError,
    Message, MessageProvenance, RequestContext, Role, ToolFailure, ToolOrigin,
};
use loom_session::{EntryKind, Session};
use serde::{Deserialize, Serialize};

/// S3 priority assigned to error-evidence items.
///
/// Strictly below [`ContextItem::PRIORITY_GOAL`] (`100`) and goal reminders
/// (`95`) so active goals survive tight S3 budgets without trimming, while
/// staying inside `S3Category::GoalOrError` (`>= 90`).
pub const PRIORITY_ERROR_EVIDENCE: u8 = ContextItem::PRIORITY_GOAL - 10;

/// Provenance `kind` used for error-evidence S3 items.
pub const ERROR_EVIDENCE_KIND: &str = "error_evidence";
/// Provenance `source` used for trusted host/provider/runtime summaries.
pub const ERROR_EVIDENCE_SOURCE_TRUSTED: &str = "runtime:error_evidence";

const MAX_TAIL_CHARS: usize = 240;
const MAX_CONTEXT_HANDLE_CHARS: usize = 128;
const TRUSTED_DEDUPE_KEY: &str = "runtime:error_evidence:trusted";

/// Configuration for [`RuntimeErrorEvidenceHook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorEvidenceConfig {
    /// When `false`, [`RuntimeErrorEvidenceHook`] emits nothing.
    pub enabled: bool,
    /// Maximum number of S3 [`ContextItem`]s emitted per request (default `2`).
    pub max_items: usize,
    /// Approximate token cap across all emitted error-evidence items
    /// (default `400`).
    pub max_tokens: usize,
    /// Number of successful turns to retain buffered failure records before
    /// decaying them (default `2`).
    pub retain_turns: usize,
}

impl Default for ErrorEvidenceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_items: 2,
            max_tokens: 400,
            retain_turns: 2,
        }
    }
}

impl ErrorEvidenceConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_max_items(mut self, max_items: usize) -> Self {
        self.max_items = max_items;
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: usize) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn with_retain_turns(mut self, retain_turns: usize) -> Self {
        self.retain_turns = retain_turns;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UntrustedDetail {
    source: String,
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BufferedEvidence {
    trusted_summary: String,
    untrusted_detail: Option<UntrustedDetail>,
    turns_remaining: usize,
}

#[derive(Debug, Default)]
struct ErrorEvidenceState {
    entries: VecDeque<BufferedEvidence>,
}

/// Shared, thread-safe error evidence state updated by turn finalization,
/// compaction, session lifecycle resets, and security erasure.
#[derive(Clone)]
pub struct ErrorEvidenceStore {
    config: Arc<Mutex<ErrorEvidenceConfig>>,
    state: Arc<Mutex<ErrorEvidenceState>>,
    tool_origins: Arc<Mutex<HashMap<String, ToolOrigin>>>,
}

impl Default for ErrorEvidenceStore {
    fn default() -> Self {
        Self::new(ErrorEvidenceConfig::default())
    }
}

impl ErrorEvidenceStore {
    pub fn new(config: ErrorEvidenceConfig) -> Self {
        Self {
            config: Arc::new(Mutex::new(config)),
            state: Arc::new(Mutex::new(ErrorEvidenceState::default())),
            tool_origins: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn config(&self) -> ErrorEvidenceConfig {
        *self.config.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_config(&self, config: ErrorEvidenceConfig) {
        *self.config.lock().unwrap_or_else(|e| e.into_inner()) = config;
        if !config.enabled {
            self.clear();
        }
    }

    /// Update the tool-origin lookup used to attribute tool errors as
    /// `"mcp:<server>"`, `"ext:<id>"`, or `"tool:<name>"`.
    pub fn set_tool_origins(&self, origins: HashMap<String, ToolOrigin>) {
        *self.tool_origins.lock().unwrap_or_else(|e| e.into_inner()) = origins;
    }

    /// Record a durable [`FailureRecord`] (for example from
    /// `InvocationEnded.error`).
    pub fn record_failure(&self, record: &FailureRecord) {
        self.record_failure_with_source(record, record.source.as_deref());
    }

    /// Record a durable [`FailureRecord`] with an optional origin-specific
    /// source identifier (tool name, extension id, delegation id, or provider
    /// name) so untrusted provenance attributes as `tool:<name>`, `ext:<id>`,
    /// `delegation:<id>`, or `provider:<name>` instead of `*:unknown`.
    pub fn record_failure_with_source(&self, record: &FailureRecord, source_name: Option<&str>) {
        let cfg = self.config();
        if !cfg.enabled || cfg.retain_turns == 0 {
            return;
        }
        let evidence = evidence_from_failure_record(record, source_name, cfg.retain_turns);
        self.push_evidence(evidence, cfg.max_items.max(1));
    }

    /// Record a compaction failure with a static trusted summary and an
    /// untrusted detail carrying the redacted error tail.
    pub fn record_compaction_error(&self, message: &str) {
        let cfg = self.config();
        if !cfg.enabled || cfg.retain_turns == 0 {
            return;
        }
        let tail = redacted_tail(message, MAX_TAIL_CHARS);
        let handle = extract_context_handle(message);
        let mut trusted_summary = "compaction failed".to_string();
        if let Some(handle) = handle {
            trusted_summary.push_str(&format!(" [handle: {handle}]"));
        }
        let untrusted_detail = (!tail.is_empty()).then(|| UntrustedDetail {
            source: "compaction:error".to_string(),
            text: tail,
        });
        self.push_evidence(
            BufferedEvidence {
                trusted_summary,
                untrusted_detail,
                turns_remaining: cfg.retain_turns,
            },
            cfg.max_items.max(1),
        );
    }

    /// Decay buffered records after one successful turn completes, removing
    /// any record whose `turns_remaining` reaches zero.
    pub fn record_successful_turn(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.retain_mut(|entry| {
            entry.turns_remaining = entry.turns_remaining.saturating_sub(1);
            entry.turns_remaining > 0
        });
    }

    /// Clear all buffered error evidence (called on `new_session` and
    /// Tier 4 `erase_for_security`).
    pub fn clear(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .clear();
    }

    /// Replace buffered error evidence with the latest `InvocationEnded.error`
    /// found on `session`'s active branch (called on resume, `switch_session`,
    /// `switch_leaf`, and `fork`).
    pub fn reload_from_session(&self, session: &Session) {
        self.clear();
        let cfg = self.config();
        if !cfg.enabled || cfg.retain_turns == 0 {
            return;
        }
        let Ok(path) = session.current_path() else {
            return;
        };
        let mut trailing_ok_turns = 0usize;
        let mut latest_failure: Option<&FailureRecord> = None;
        for entry in path.into_iter().rev() {
            if let EntryKind::InvocationEnded { status, error, .. } = &entry.kind {
                if let Some(record) = error {
                    latest_failure = Some(record);
                    break;
                }
                if *status == loom_session::InvocationEndStatus::Completed {
                    trailing_ok_turns = trailing_ok_turns.saturating_add(1);
                    if trailing_ok_turns >= cfg.retain_turns {
                        break;
                    }
                }
            }
        }
        if let Some(record) = latest_failure {
            let remaining = cfg.retain_turns.saturating_sub(trailing_ok_turns);
            if remaining > 0 {
                let evidence =
                    evidence_from_failure_record(record, record.source.as_deref(), remaining);
                self.push_evidence(evidence, cfg.max_items.max(1));
            }
        }
    }

    fn push_evidence(&self, evidence: BufferedEvidence, cap: usize) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.push_back(evidence);
        while state.entries.len() > cap {
            state.entries.pop_front();
        }
    }

    fn build_items(&self, messages: &[Message]) -> Vec<ContextItem> {
        let cfg = self.config();
        if !cfg.enabled || cfg.max_items == 0 || cfg.max_tokens == 0 {
            return Vec::new();
        }

        let mut trusted_lines = Vec::new();
        let mut untrusted_items: Vec<UntrustedDetail> = Vec::new();
        let mut seen_untrusted_sources: HashSet<String> = HashSet::new();

        // Surface the current transcript's latest trailing tool error ahead of
        // buffered prior-turn failures so default `max_items` cannot starve
        // active tool error details behind an older buffered entry.
        let origins = self
            .tool_origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some((meta_line, detail)) = latest_real_tool_error(messages, &origins, cfg) {
            trusted_lines.push(meta_line);
            seen_untrusted_sources.insert(detail.source.clone());
            untrusted_items.push(detail);
        }

        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for entry in state.entries.iter().rev() {
                if !entry.trusted_summary.is_empty()
                    && !trusted_lines
                        .iter()
                        .any(|existing| existing == &entry.trusted_summary)
                {
                    trusted_lines.push(entry.trusted_summary.clone());
                }
                if let Some(detail) = &entry.untrusted_detail
                    && seen_untrusted_sources.insert(detail.source.clone())
                {
                    untrusted_items.push(detail.clone());
                }
            }
        }

        let mut items = Vec::new();
        let mut remaining_tokens = cfg.max_tokens;

        if !trusted_lines.is_empty() && items.len() < cfg.max_items {
            let text = trusted_lines.join("\n");
            let bounded = truncate_to_token_budget(&text, remaining_tokens);
            if let Some(bounded) = bounded {
                let item = ContextItem::new(
                    vec![ContentBlock::text(bounded)],
                    MessageProvenance {
                        source: ERROR_EVIDENCE_SOURCE_TRUSTED.to_string(),
                        trust: ContextTrust::Trusted,
                        kind: ERROR_EVIDENCE_KIND.to_string(),
                    },
                )
                .with_priority(PRIORITY_ERROR_EVIDENCE)
                .with_dedupe_key(TRUSTED_DEDUPE_KEY);
                let tokens = estimate_content_tokens(&item.content);
                remaining_tokens = remaining_tokens.saturating_sub(tokens);
                items.push(item);
            }
        }

        for detail in untrusted_items {
            if items.len() >= cfg.max_items || remaining_tokens == 0 {
                break;
            }
            let Some(bounded) = truncate_to_token_budget(&detail.text, remaining_tokens) else {
                break;
            };
            let dedupe_key = format!("{}:{ERROR_EVIDENCE_KIND}:untrusted", detail.source);
            let item = ContextItem::new(
                vec![ContentBlock::text(bounded)],
                MessageProvenance {
                    source: detail.source,
                    trust: ContextTrust::Untrusted,
                    kind: ERROR_EVIDENCE_KIND.to_string(),
                },
            )
            .with_priority(PRIORITY_ERROR_EVIDENCE)
            .with_dedupe_key(dedupe_key);
            let tokens = estimate_content_tokens(&item.content);
            remaining_tokens = remaining_tokens.saturating_sub(tokens);
            items.push(item);
        }

        items
    }
}

/// S3 [`Hook`] emitting bounded, provenance-split error evidence for recent
/// durable run failures, real tool errors, and compaction failures.
#[derive(Clone, Default)]
pub struct RuntimeErrorEvidenceHook {
    store: ErrorEvidenceStore,
}

impl RuntimeErrorEvidenceHook {
    pub fn new(config: ErrorEvidenceConfig) -> Self {
        Self {
            store: ErrorEvidenceStore::new(config),
        }
    }

    pub fn from_store(store: ErrorEvidenceStore) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &ErrorEvidenceStore {
        &self.store
    }

    pub fn collect(&self, messages: &[Message]) -> Vec<ContextItem> {
        self.store.build_items(messages)
    }
}

#[async_trait]
impl Hook for RuntimeErrorEvidenceHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Ok(self.collect(context.messages))
    }
}

fn evidence_from_failure_record(
    record: &FailureRecord,
    source_name: Option<&str>,
    turns_remaining: usize,
) -> BufferedEvidence {
    let kind = error_kind_label(record.kind);
    let retryable = if record.retryable { "yes" } else { "no" };
    let handle = extract_context_handle(&record.message)
        .or_else(|| record.hint.as_deref().and_then(extract_context_handle));
    let code_part = record
        .code
        .as_deref()
        .map(sanitize_code_segment)
        .filter(|c| !c.is_empty())
        .map(|c| format!("/{c}"))
        .unwrap_or_default();

    let name = source_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(sanitize_source_segment)
        .unwrap_or_else(|| "unknown".to_string());
    let untrusted_source = match record.origin {
        FailureOrigin::Tool => Some(format!("tool:{name}")),
        FailureOrigin::Extension => Some(format!("ext:{name}")),
        FailureOrigin::Delegation => Some(format!("delegation:{name}")),
        FailureOrigin::Provider => Some(format!("provider:{name}")),
        _ => None,
    };

    if let Some(source) = untrusted_source {
        let mut trusted_summary = format!(
            "recent error[{kind}{code_part}] (origin: {}, retryable: {retryable}, side_effect: {})",
            origin_label(record.origin),
            side_effect_label(record.side_effect)
        );
        if let Some(handle) = handle {
            trusted_summary.push_str(&format!(" [handle: {handle}]"));
        }
        let mut detail_text = redacted_tail(&record.message, MAX_TAIL_CHARS);
        if let Some(hint) = record.hint.as_deref().filter(|h| !h.trim().is_empty()) {
            detail_text.push_str(&format!("\nnext: {}", redacted_tail(hint, 120)));
        }
        BufferedEvidence {
            trusted_summary,
            untrusted_detail: Some(UntrustedDetail {
                source,
                text: detail_text,
            }),
            turns_remaining,
        }
    } else {
        let tail = redacted_tail(&record.message, MAX_TAIL_CHARS);
        let mut summary = format!(
            "recent error[{kind}{code_part}] (origin: {}, retryable: {retryable}, side_effect: {}): {tail}",
            origin_label(record.origin),
            side_effect_label(record.side_effect)
        );
        if let Some(hint) = record.hint.as_deref().filter(|h| !h.trim().is_empty()) {
            summary.push_str(&format!("\nnext: {}", redacted_tail(hint, 120)));
        }
        if let Some(handle) = handle {
            summary.push_str(&format!(" [handle: {handle}]"));
        }
        BufferedEvidence {
            trusted_summary: summary,
            untrusted_detail: None,
            turns_remaining,
        }
    }
}

fn latest_real_tool_error(
    messages: &[Message],
    origins: &HashMap<String, ToolOrigin>,
    cfg: ErrorEvidenceConfig,
) -> Option<(String, UntrustedDetail)> {
    if cfg.retain_turns == 0 {
        return None;
    }
    // Restrict strictly to the trailing contiguous `Role::Tool` batch so
    // resolved errors from earlier tool rounds or prior user turns are never
    // re-injected into S3.
    for message in messages.iter().rev() {
        if message.role != Role::Tool {
            break;
        }
        for block in message.content.iter().rev() {
            let ContentBlock::ToolResult {
                tool_name,
                content,
                is_error: true,
                synthetic: false,
                failure,
                ..
            } = block
            else {
                continue;
            };
            let name = tool_name.as_deref().unwrap_or("unknown");
            let source = source_for_tool(name, origins.get(name), failure.as_ref());
            let raw_text = blocks_text(content);
            let handle = extract_context_handle(&raw_text).or_else(|| {
                failure
                    .as_ref()
                    .and_then(|f| f.hint.as_deref())
                    .and_then(extract_context_handle)
            });
            let (kind, code, retryable, side_effect) = match failure.as_ref() {
                Some(f) => (
                    error_kind_label(f.kind),
                    f.code.as_deref().unwrap_or(""),
                    if f.retryable { "yes" } else { "no" },
                    side_effect_label(f.side_effect),
                ),
                None => ("internal", "", "no", "unknown"),
            };
            let code_part = {
                let sanitized = sanitize_code_segment(code);
                if sanitized.is_empty() {
                    String::new()
                } else {
                    format!("/{sanitized}")
                }
            };
            let mut meta_line = format!(
                "tool error[{kind}{code_part}] (source: {source}, retryable: {retryable}, side_effect: {side_effect})"
            );
            if let Some(handle) = handle {
                meta_line.push_str(&format!(" [handle: {handle}]"));
            }
            let mut detail_text = redacted_tail(&raw_text, MAX_TAIL_CHARS);
            if let Some(hint) = failure
                .as_ref()
                .and_then(|f| f.hint.as_deref())
                .filter(|h| !h.trim().is_empty())
            {
                let redacted_hint = redacted_tail(hint, 120);
                if !detail_text.contains(&redacted_hint) {
                    detail_text.push_str(&format!("\nnext: {redacted_hint}"));
                }
            }
            return Some((
                meta_line,
                UntrustedDetail {
                    source,
                    text: detail_text,
                },
            ));
        }
    }
    None
}

fn source_for_tool(
    tool_name: &str,
    origin: Option<&ToolOrigin>,
    failure: Option<&ToolFailure>,
) -> String {
    match origin {
        Some(ToolOrigin::Mcp(server)) => format!("mcp:{}", sanitize_source_segment(server)),
        Some(ToolOrigin::Extension(ext)) => format!("ext:{}", sanitize_source_segment(ext)),
        _ => match failure.map(|f| f.origin) {
            Some(FailureOrigin::Extension) => format!("ext:{}", sanitize_source_segment(tool_name)),
            _ => format!("tool:{}", sanitize_source_segment(tool_name)),
        },
    }
}

fn sanitize_code_segment(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

fn sanitize_source_segment(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

fn blocks_text(blocks: &[ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => parts.push(text.clone()),
            ContentBlock::ToolResult { content, .. } => {
                let nested = blocks_text(content);
                if !nested.is_empty() {
                    parts.push(nested);
                }
            }
            _ => {}
        }
    }
    parts.join("\n")
}

/// Extract the first `blob:<id>` or `entry:<id>` handle from `text`, if any.
pub fn extract_context_handle(text: &str) -> Option<String> {
    for prefix in ["blob:", "entry:"] {
        if let Some(pos) = text.find(prefix) {
            let rest = &text[pos..];
            let token: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.'))
                .take(MAX_CONTEXT_HANDLE_CHARS + 1)
                .collect();
            if token.len() > prefix.len() && token.len() <= MAX_CONTEXT_HANDLE_CHARS {
                return Some(token);
            }
        }
    }
    None
}

/// Redact inline secrets first, then keep the trailing `max_chars` Unicode
/// scalar values so the root cause at the end of stack traces/logs survives.
pub fn redacted_tail(text: &str, max_chars: usize) -> String {
    let redacted = redact_text(text.trim());
    if redacted.chars().count() <= max_chars {
        return redacted;
    }
    const PREFIX: &str = "...";
    if max_chars <= PREFIX.len() {
        return redacted.chars().take(max_chars).collect();
    }
    let keep = max_chars - PREFIX.len();
    let total = redacted.chars().count();
    let tail: String = redacted.chars().skip(total - keep).collect();
    format!("{PREFIX}{tail}")
}

fn truncate_to_token_budget(text: &str, max_tokens: usize) -> Option<String> {
    if max_tokens == 0 || text.is_empty() {
        return None;
    }
    let block = vec![ContentBlock::text(text)];
    if estimate_content_tokens(&block) <= max_tokens {
        return Some(text.to_string());
    }
    let max_chars = max_tokens.saturating_mul(3);
    if max_chars < 4 {
        return None;
    }
    let truncated = redacted_tail(text, max_chars);
    if estimate_content_tokens(&[ContentBlock::text(&truncated)]) <= max_tokens {
        Some(truncated)
    } else {
        None
    }
}

pub(crate) fn error_kind_label(kind: loom_core::ErrorKind) -> &'static str {
    match kind {
        loom_core::ErrorKind::Auth => "auth",
        loom_core::ErrorKind::Permission => "permission",
        loom_core::ErrorKind::InvalidRequest => "invalid_request",
        loom_core::ErrorKind::NotFound => "not_found",
        loom_core::ErrorKind::RateLimit => "rate_limit",
        loom_core::ErrorKind::QuotaExhausted => "quota_exhausted",
        loom_core::ErrorKind::Upstream => "upstream",
        loom_core::ErrorKind::Network => "network",
        loom_core::ErrorKind::Timeout => "timeout",
        loom_core::ErrorKind::ContextOverflow => "context_overflow",
        loom_core::ErrorKind::UnsupportedMedia => "unsupported_media",
        loom_core::ErrorKind::ToolError => "tool_error",
        loom_core::ErrorKind::ToolTimeout => "tool_timeout",
        loom_core::ErrorKind::ToolUnavailable => "tool_unavailable",
        loom_core::ErrorKind::CompactionThrashing => "compaction_thrashing",
        loom_core::ErrorKind::PolicyUnavailable => "policy_unavailable",
        loom_core::ErrorKind::ContentFiltered => "content_filtered",
        loom_core::ErrorKind::ApprovalTimeout => "approval_timeout",
        loom_core::ErrorKind::UserRejected => "user_rejected",
        loom_core::ErrorKind::SuspensionExpired => "suspension_expired",
        loom_core::ErrorKind::BudgetExhausted => "budget_exhausted",
        loom_core::ErrorKind::Cancelled => "cancelled",
        loom_core::ErrorKind::Conflict => "conflict",
        loom_core::ErrorKind::Config => "config",
        loom_core::ErrorKind::Session => "session",
        loom_core::ErrorKind::Internal => "internal",
    }
}

fn origin_label(origin: FailureOrigin) -> &'static str {
    match origin {
        FailureOrigin::Provider => "provider",
        FailureOrigin::Tool => "tool",
        FailureOrigin::Environment => "environment",
        FailureOrigin::Harness => "harness",
        FailureOrigin::Policy => "policy",
        FailureOrigin::Session => "session",
        FailureOrigin::Extension => "extension",
        FailureOrigin::Delegation => "delegation",
        FailureOrigin::Protocol => "protocol",
        FailureOrigin::User => "user",
    }
}

fn side_effect_label(state: loom_core::SideEffectState) -> &'static str {
    match state {
        loom_core::SideEffectState::NotStarted => "not_started",
        loom_core::SideEffectState::None => "none",
        loom_core::SideEffectState::Committed => "committed",
        loom_core::SideEffectState::Unknown => "unknown",
    }
}
