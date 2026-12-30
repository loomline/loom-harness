//! Provider-backed text summarizer implementing `loom_session::Summarizer`.
//!
//! Compaction and branch summaries use a plain text completion; tool
//! selection, structured output, stop sequences, and provider extras from the
//! main agent request are cleared so they cannot break or truncate it.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use loom_artifacts::extract_context_handle_refs;
use loom_core::observability::{redact_json, redact_text};
use loom_core::{
    CancellationToken, ContentBlock, Deadline, ErrorKind, ErrorPhase, ExecutionRef, LoomError,
    MediaKind, MediaSource, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest,
    RetryConfig, Role, StopReason, ToolChoice, ToolDefinition, ToolFailure, TraceContext,
    retry_with_backoff,
};
use loom_session::Summarizer;
use loom_subagent::RolloutBudget;

const SUMMARIZER_SYSTEM_PROMPT: &str = "You summarize conversations for context compaction. Do not continue the conversation or answer questions in it; reply with the structured summary text only.

Use this exact format:

## Goal
[What the user is trying to accomplish]

## Constraints & Preferences
- [Constraints, preferences, or requirements mentioned by user]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Failed Approaches & Error Evidence
- [What was tried, how it failed, key error lines, and any recovery handle]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Data, paths, examples, or references needed to continue]

## Recovery Handles
- [Key blob:<sha256> and entry:<id> handles for externalized outputs and omitted media]

Keep each section concise. Preserve exact file paths, function names, error messages, and recovery handles.";

const TURN_PREFIX_SYSTEM_PROMPT: &str = "You summarize the earlier context of an ongoing conversation for context compaction. Later messages are stored separately and do not need to be reconstructed. Do not continue the conversation or answer questions in it; reply with the checkpoint text only.

Use this exact format:

## Original Request
[What did the user ask for?]

## Progress So Far
- [Key decisions and work completed in these messages]

## Failed Approaches & Error Evidence
- [Failed attempts, error snippets, and handles from these messages, if any]

## Context Needed to Continue
- [Information from these messages needed to understand the later work]

## Recovery Handles
- [Key blob:<sha256> and entry:<id> handles from these messages, if any]

Only summarize information explicitly present above. Do not infer or recreate later messages.";

/// Live session prefix metadata forwarded into compaction summarization so the
/// request hits the warm prompt cache (`tools -> system -> messages`) without
/// writing a throwaway cache entry.
#[derive(Clone, Default)]
pub struct SummarizerCachePrefix {
    pub tools: Vec<ToolDefinition>,
    pub system: Option<String>,
    pub prompt_cache_key: Option<String>,
    /// Host-configured S2 provenance formatter so untrusted messages are
    /// wrapped byte-identically to the live provider request.
    pub provenance_formatter: Option<Arc<dyn crate::context::ProvenanceFormatter>>,
}

impl std::fmt::Debug for SummarizerCachePrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SummarizerCachePrefix")
            .field("tools_len", &self.tools.len())
            .field("system", &self.system)
            .field("prompt_cache_key", &self.prompt_cache_key)
            .field(
                "has_provenance_formatter",
                &self.provenance_formatter.is_some(),
            )
            .finish()
    }
}

pub struct ProviderSummarizer {
    provider: Arc<dyn ModelProvider>,
    model: String,
    params: ModelParams,
    cancel: Option<CancellationToken>,
    budget: Option<Arc<RolloutBudget>>,
    retry: RetryConfig,
    tools: Vec<ToolDefinition>,
    system_prefix: Option<String>,
    prompt_cache_key: Option<String>,
    provenance_formatter: Option<Arc<dyn crate::context::ProvenanceFormatter>>,
    skip_cache_write: bool,
    execution: Option<ExecutionRef>,
    trace: Option<TraceContext>,
    deadline: Option<Deadline>,
    call_seq: AtomicU64,
}

/// Project `messages` as a valid provider conversation prefix (with
/// `ContentBlock::Thinking` stripped) so warm-cache summarization hits the live
/// session's conversation prefix instead of flattening everything into a single
/// uncacheable user message. Returns `None` when the slice cannot form a valid
/// provider turn sequence (empty, starts with non-user, contains `Role::System`,
/// strips an assistant turn to empty, carries misplaced tool call/result blocks,
/// contains blank or duplicate open `ToolCall` ids/names, or leaves any
/// `ToolCall` or `ToolResult` unmatched).
fn project_warm_prefix_messages(messages: &[Message]) -> Option<Vec<Message>> {
    if messages.is_empty() || messages[0].role != Role::User {
        return None;
    }
    let mut projected = Vec::with_capacity(messages.len());
    let mut pending_tool_calls: HashSet<String> = HashSet::new();

    for message in messages {
        match message.role {
            Role::System => return None,
            Role::User => {
                if !pending_tool_calls.is_empty() {
                    return None;
                }
                if message.content.iter().any(|block| {
                    matches!(
                        block,
                        ContentBlock::ToolResult { .. } | ContentBlock::ToolCall { .. }
                    )
                }) {
                    return None;
                }
                projected.push(message.clone());
            }
            Role::Assistant => {
                if !pending_tool_calls.is_empty() {
                    return None;
                }
                let content: Vec<ContentBlock> = message
                    .content
                    .iter()
                    .filter(|block| !matches!(block, ContentBlock::Thinking { .. }))
                    .cloned()
                    .collect();
                if content.is_empty() {
                    return None;
                }
                for block in &content {
                    match block {
                        ContentBlock::ToolResult { .. } => return None,
                        ContentBlock::ToolCall { id, name, .. }
                            if id.trim().is_empty()
                                || name.trim().is_empty()
                                || !pending_tool_calls.insert(id.clone()) =>
                        {
                            return None;
                        }
                        _ => {}
                    }
                }
                let mut cloned = message.clone();
                cloned.content = content;
                projected.push(cloned);
            }
            Role::Tool => {
                if pending_tool_calls.is_empty() || message.content.is_empty() {
                    return None;
                }
                for block in &message.content {
                    let ContentBlock::ToolResult { tool_call_id, .. } = block else {
                        return None;
                    };
                    if !pending_tool_calls.remove(tool_call_id) {
                        return None;
                    }
                }
                projected.push(message.clone());
            }
        }
    }

    if !pending_tool_calls.is_empty() || projected.is_empty() {
        return None;
    }
    Some(projected)
}

/// Summarization is a plain text completion: tool selection, structured
/// output, stop sequences, and provider-specific extras from the main agent
/// request can break or truncate it, so only sampling controls pass through.
/// When tools are attached for warm prefix caching, `tool_choice` is forced to
/// `None` so the model answers with summary text instead of calling tools.
fn summarizer_params(params: &ModelParams, has_tools: bool) -> ModelParams {
    ModelParams {
        max_tokens: params.max_tokens,
        temperature: params.temperature,
        thinking: params.thinking.clone(),
        response_schema: None,
        top_p: params.top_p,
        stop: None,
        tool_choice: has_tools.then_some(ToolChoice::None),
        extra: None,
    }
}

impl ProviderSummarizer {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        model: impl Into<String>,
        params: ModelParams,
    ) -> Self {
        Self {
            provider,
            model: model.into(),
            params,
            cancel: None,
            budget: None,
            retry: RetryConfig::default(),
            tools: Vec::new(),
            system_prefix: None,
            prompt_cache_key: None,
            provenance_formatter: None,
            skip_cache_write: true,
            execution: None,
            trace: None,
            deadline: None,
            call_seq: AtomicU64::new(0),
        }
    }

    /// Attach parent execution lineage so auxiliary summarization requests
    /// preserve `session_id`, `branch_id`, `agent_id`, and `invocation_id`
    /// with a derived `model_call_id`.
    pub fn with_execution(mut self, execution: ExecutionRef) -> Self {
        self.execution = Some(execution);
        self
    }

    /// Propagate distributed trace context into summarization requests.
    pub fn with_trace(mut self, trace: TraceContext) -> Self {
        self.trace = Some(trace);
        self
    }

    /// Propagate an upper-bound deadline into summarization requests.
    pub fn with_deadline(mut self, deadline: Option<Deadline>) -> Self {
        self.deadline = deadline;
        self
    }

    /// Pass the main loop's `tools[]` prefix so summarization hits the warm
    /// prefix cache. `tool_choice` stays cleared and tool calls are rejected.
    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = tools;
        self
    }

    /// Pass the live session's rendered system prompt so `tools + system`
    /// matches the warm prefix cache byte-for-byte; summarization instructions
    /// move to the trailing user message when `system` is non-empty.
    pub fn with_system_prefix(mut self, system: Option<String>) -> Self {
        self.system_prefix = system;
        self
    }

    /// Pass the session's deterministic `prompt_cache_key` for shard routing.
    pub fn with_prompt_cache_key(mut self, key: Option<String>) -> Self {
        self.prompt_cache_key = key;
        self
    }

    /// Apply all warm-cache prefix fields from `prefix`.
    pub fn with_cache_prefix(mut self, prefix: SummarizerCachePrefix) -> Self {
        self.tools = prefix.tools;
        self.system_prefix = prefix.system;
        self.prompt_cache_key = prefix.prompt_cache_key;
        self.provenance_formatter = prefix.provenance_formatter;
        self
    }

    /// Control whether summarization requests opt out of writing a new cache
    /// entry for the trailing summarization prompt (defaults to `true`).
    pub fn with_skip_cache_write(mut self, skip: bool) -> Self {
        self.skip_cache_write = skip;
        self
    }

    /// Attach a cancellation token used by the plain `summarize` entry point,
    /// such as branch summaries that do not accept an explicit token.
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Charge summarizer usage to the shared rollout budget.
    pub fn with_budget(mut self, budget: Option<Arc<RolloutBudget>>) -> Self {
        self.budget = budget;
        self
    }

    /// Override the retry policy applied to transient provider failures during
    /// summarization.
    pub fn with_retry(mut self, retry: RetryConfig) -> Self {
        self.retry = retry;
        self
    }

    async fn summarize_once(
        &self,
        request: ModelRequest,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        let mut stream = self.provider.stream(request);
        loop {
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(LoomError::cancel()),
                event = stream.next() => event,
            };
            match event {
                Some(ModelEvent::Message(message)) => {
                    if let Some(usage) = &message.usage
                        && let Some(budget) = &self.budget
                    {
                        budget.record_usage(usage);
                    }
                    match message.stop_reason {
                        Some(StopReason::MaxTokens) => {
                            return Err(LoomError::provider(
                                "summarizer response was truncated (max_tokens)",
                            )
                            .with_retryable(false)
                            .with_phase(ErrorPhase::Compaction));
                        }
                        Some(StopReason::Cancelled) => return Err(LoomError::cancel()),
                        Some(StopReason::Error) => {
                            return Err(LoomError::provider(
                                "summarizer response ended with an error",
                            )
                            .with_retryable(false)
                            .with_phase(ErrorPhase::Compaction));
                        }
                        _ => {}
                    }
                    if message
                        .content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
                    {
                        return Err(LoomError::provider(
                            "summarizer returned a tool call instead of a summary",
                        )
                        .with_retryable(false)
                        .with_phase(ErrorPhase::Compaction));
                    }
                    let text: String = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    if text.trim().is_empty() {
                        return Err(LoomError::provider("summarizer returned no text")
                            .with_retryable(false)
                            .with_phase(ErrorPhase::Compaction));
                    }
                    return Ok(text);
                }
                Some(ModelEvent::Error(error)) => return Err(error),
                Some(_) => {}
                None => {
                    return Err(
                        LoomError::provider("summarizer stream ended without a message")
                            .with_retryable(true)
                            .with_phase(ErrorPhase::Stream),
                    );
                }
            }
        }
    }

    async fn summarize_inner(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        base_prompt: &str,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let system = match instructions.map(str::trim) {
            Some(instructions) if !instructions.is_empty() => {
                format!("{base_prompt}\n\n{instructions}")
            }
            _ => base_prompt.to_string(),
        };
        let params = summarizer_params(&self.params, !self.tools.is_empty());
        let call_seq = self.call_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut base_attempt = match &self.execution {
            Some(exec) => {
                let model_call_id = if exec.invocation_id.is_empty() {
                    format!("summary-{call_seq}")
                } else {
                    format!("{}-summary-{call_seq}", exec.invocation_id)
                };
                loom_core::ModelAttemptContext::new(exec.clone(), model_call_id, 1, cancel.clone())
            }
            None => loom_core::ModelAttemptContext::from_cancel(cancel.clone()),
        };
        if let Some(trace) = &self.trace {
            base_attempt = base_attempt.with_trace(trace.clone());
        }
        if let Some(deadline) = self.deadline {
            base_attempt = base_attempt.with_deadline(Some(deadline));
        }
        let system_prefix = self
            .system_prefix
            .as_deref()
            .filter(|prefix| !prefix.trim().is_empty());
        let warm_prefix_configured = system_prefix.is_some() || !self.tools.is_empty();
        let formatted_messages = self.provenance_formatter.as_ref().map(|formatter| {
            let mut formatted = messages.to_vec();
            for message in &mut formatted {
                formatter.format_s2_message(message);
            }
            formatted
        });
        let warm_messages = formatted_messages.as_deref().unwrap_or(messages);
        let (req_system, req_messages) = if warm_prefix_configured
            && let Some(mut prefix_messages) = project_warm_prefix_messages(warm_messages)
        {
            let (req_sys, instruction_msg) = match system_prefix {
                Some(prefix) => (
                    prefix.to_string(),
                    format!(
                        "{system}\n\nDo not call any tools. Reply with the structured summary text only."
                    ),
                ),
                None => (
                    system,
                    "Summarize the conversation above following the system instructions. Do not call any tools. Reply with the structured summary text only."
                        .to_string(),
                ),
            };
            prefix_messages.push(Message::user(instruction_msg));
            (req_sys, prefix_messages)
        } else {
            let user_prompt = render_transcript(warm_messages);
            match system_prefix {
                Some(prefix) => (
                    prefix.to_string(),
                    vec![Message::user(format!("{user_prompt}\n\n---\n\n{system}"))],
                ),
                None => (system, vec![Message::user(user_prompt)]),
            }
        };
        let result = retry_with_backoff(&self.retry, cancel, |retry_attempt| {
            let mut attempt = base_attempt.clone();
            for _ in 0..retry_attempt {
                attempt = attempt.next_attempt();
            }
            let request = ModelRequest {
                model: self.model.clone(),
                system: Some(req_system.clone()),
                messages: req_messages.clone(),
                tools: self.tools.clone(),
                params: params.clone(),
                prompt_cache_key: self.prompt_cache_key.clone(),
                skip_cache_write: self.skip_cache_write,
                attempt,
                retry_attempt,
                ..Default::default()
            };
            self.summarize_once(request, cancel)
        })
        .await;
        result.map_err(|error| {
            if error.kind == ErrorKind::Cancelled {
                error
            } else {
                attach_compaction_error(error)
            }
        })
    }
}

const MAX_COMPACTION_ERROR_CODE_CHARS: usize = 120;
const MAX_COMPACTION_ERROR_REQUEST_ID_CHARS: usize = 240;
const MAX_COMPACTION_ERROR_MESSAGE_CHARS: usize = 500;

fn redact_and_truncate(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let redacted = redact_text(text);
    if redacted.chars().count() <= max_chars {
        return redacted;
    }
    const SUFFIX: &str = "...";
    if max_chars <= SUFFIX.len() {
        return redacted.chars().take(max_chars).collect();
    }
    let mut out: String = redacted.chars().take(max_chars - SUFFIX.len()).collect();
    out.push_str(SUFFIX);
    out
}

fn attach_compaction_error(mut error: LoomError) -> LoomError {
    let mut summary = serde_json::Map::new();
    summary.insert(
        "kind".to_string(),
        serde_json::to_value(error.kind).unwrap_or(serde_json::Value::Null),
    );
    if let Some(attempts) = error.attempts {
        summary.insert("attempts".to_string(), serde_json::json!(attempts));
    }
    if let Some(code) = error.provider_code.as_deref() {
        summary.insert(
            "provider_code".to_string(),
            serde_json::json!(redact_and_truncate(code, MAX_COMPACTION_ERROR_CODE_CHARS)),
        );
    }
    if let Some(request_id) = error.request_id.as_deref() {
        summary.insert(
            "request_id".to_string(),
            serde_json::json!(redact_and_truncate(
                request_id,
                MAX_COMPACTION_ERROR_REQUEST_ID_CHARS
            )),
        );
    }
    summary.insert(
        "message".to_string(),
        serde_json::json!(redact_and_truncate(
            &error.message,
            MAX_COMPACTION_ERROR_MESSAGE_CHARS
        )),
    );
    let mut details = error
        .details
        .take()
        .map(|value| redact_json(&value))
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = details.as_object_mut() {
        obj.insert(
            "compaction_error".to_string(),
            serde_json::Value::Object(summary),
        );
    } else {
        details = serde_json::json!({
            "cause": details,
            "compaction_error": serde_json::Value::Object(summary),
        });
    }
    error.with_details(details)
}

#[async_trait]
impl Summarizer for ProviderSummarizer {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
        let cancel = self.cancel.clone().unwrap_or_default();
        self.summarize_inner(messages, None, SUMMARIZER_SYSTEM_PROMPT, &cancel)
            .await
    }

    async fn summarize_with_cancel(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        self.summarize_inner(messages, None, SUMMARIZER_SYSTEM_PROMPT, cancel)
            .await
    }

    async fn summarize_with_instructions_and_cancel(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        self.summarize_inner(messages, instructions, SUMMARIZER_SYSTEM_PROMPT, cancel)
            .await
    }

    async fn summarize_turn_prefix_with_cancel(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        self.summarize_inner(messages, instructions, TURN_PREFIX_SYSTEM_PROMPT, cancel)
            .await
    }
}

/// Upper bound for each tool result in the summarizer transcript so one huge
/// command output cannot overflow the summarization request.
const SUMMARY_TOOL_RESULT_CHARS: usize = 2000;

/// Plain-text transcript for summarizing.
pub fn render_transcript(messages: &[Message]) -> String {
    messages
        .iter()
        .map(render_message)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn render_message(message: &Message) -> String {
    let role = match message.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut lines = vec![format!("[{role}]")];
    for block in &message.content {
        // Thinking is internal reasoning and would bloat or leak into the
        // summary prompt.
        if matches!(block, ContentBlock::Thinking { .. }) {
            continue;
        }
        lines.push(render_block(block));
    }
    lines.join("\n")
}

fn take_head_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

fn take_tail_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text;
    }
    let skip = total - max_chars;
    match text.char_indices().nth(skip) {
        Some((byte_idx, _)) => &text[byte_idx..],
        None => "",
    }
}

/// Prefer starting on a clean line boundary when retaining trailing error root
/// causes, provided snapping forward keeps at least 75% of the tail window.
fn take_tail_lines(text: &str, max_chars: usize) -> &str {
    let tail = take_tail_chars(text, max_chars);
    if tail.len() == text.len() {
        return tail;
    }
    if let Some(newline) = tail.find('\n')
        && newline < tail.len() / 4
    {
        return &tail[newline + 1..];
    }
    tail
}

fn truncate_summary_text(text: &str, max_chars: usize, is_error: bool) -> String {
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let all_handles: Vec<String> = extract_context_handle_refs(text)
        .into_iter()
        .map(|h| h.canonical())
        .collect();
    let mut body_budget = max_chars;
    for _ in 0..8 {
        let omitted = total_chars.saturating_sub(body_budget);
        let marker = if is_error {
            format!("[... {omitted} earlier characters truncated]\n\n")
        } else {
            format!("\n\n[... {omitted} more characters truncated]\n\n")
        };
        let marker_chars = marker.chars().count();
        if marker_chars >= max_chars {
            break;
        }
        let content_cap = body_budget.saturating_sub(marker_chars);
        let mut candidate = if is_error {
            let tail = take_tail_lines(text, content_cap);
            format!("{marker}{tail}")
        } else {
            let head_chars = ((content_cap * 3) / 5).max(usize::from(content_cap > 0));
            let tail_chars = content_cap.saturating_sub(head_chars);
            let head = take_head_chars(text, head_chars);
            let tail = take_tail_chars(text, tail_chars);
            format!("{head}{marker}{tail}")
        };
        if !all_handles.is_empty() {
            let kept: HashSet<String> = extract_context_handle_refs(&candidate)
                .into_iter()
                .map(|h| h.canonical())
                .collect();
            let missing: Vec<&str> = all_handles
                .iter()
                .map(String::as_str)
                .filter(|h| !kept.contains(*h))
                .collect();
            if !missing.is_empty() {
                let suffix = format!("\n[handles: {}]", missing.join(", "));
                let suffix_chars = suffix.chars().count();
                let candidate_chars = candidate.chars().count();
                if candidate_chars + suffix_chars <= max_chars {
                    candidate.push_str(&suffix);
                    return candidate;
                }
                let excess = (candidate_chars + suffix_chars) - max_chars;
                if body_budget > marker_chars + excess {
                    body_budget -= excess;
                    continue;
                }
                let handles_only = format!("[handles: {}]", missing.join(", "));
                if handles_only.chars().count() <= max_chars {
                    return handles_only;
                }
                break;
            }
        }
        let candidate_chars = candidate.chars().count();
        if candidate_chars <= max_chars {
            return candidate;
        }
        let excess = candidate_chars - max_chars;
        if body_budget <= excess {
            break;
        }
        body_budget -= excess;
    }
    if is_error {
        take_tail_chars(text, max_chars).to_string()
    } else {
        take_head_chars(text, max_chars).to_string()
    }
}

fn format_failure_meta(failure: &ToolFailure) -> String {
    let kind = crate::context::error_evidence::error_kind_label(failure.kind);
    let mut parts = vec![format!("kind={kind}")];
    if let Some(code) = failure.code.as_deref()
        && !code.is_empty()
    {
        parts.push(format!("code={}", redact_text(code)));
    }
    if let Some(hint) = failure.hint.as_deref()
        && !hint.is_empty()
    {
        parts.push(format!("hint={}", redact_text(hint)));
    }
    format!(" [failure: {}]", parts.join(", "))
}

fn render_media_block(kind: &MediaKind, source: &MediaSource) -> String {
    let label = match kind {
        MediaKind::Image => "image",
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
        MediaKind::File => "file",
    };
    match source {
        MediaSource::Artifact(reference) => {
            format!("[{label} blob:{}]", reference.id.to_ascii_lowercase())
        }
        MediaSource::Base64 { .. } | MediaSource::Url { .. } => format!("[{label}]"),
    }
}

fn collect_tool_result_parts(
    blocks: &[ContentBlock],
    text_parts: &mut Vec<String>,
    media_parts: &mut Vec<String>,
) {
    for inner in blocks {
        match inner {
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    text_parts.push(text.clone());
                }
            }
            ContentBlock::Hint { hint } => {
                if !hint.is_empty() {
                    text_parts.push(format!("[hint] {hint}"));
                }
            }
            ContentBlock::Media { kind, source, .. } => {
                media_parts.push(render_media_block(kind, source));
            }
            ContentBlock::ToolResult {
                content,
                synthetic,
                failure,
                ..
            } => {
                if *synthetic {
                    text_parts.push("[synthetic]".to_string());
                }
                if let Some(failure) = failure {
                    text_parts.push(format_failure_meta(failure).trim().to_string());
                }
                collect_tool_result_parts(content, text_parts, media_parts);
            }
            ContentBlock::Custom { kind, .. } => {
                text_parts.push(format!("[custom {kind}]"));
            }
            ContentBlock::Thinking { .. } | ContentBlock::ToolCall { .. } => {}
        }
    }
}

fn render_block(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text { text } => text.clone(),
        ContentBlock::Thinking { .. } => String::new(),
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
            arguments_error,
        } => {
            let args = serde_json::to_string(arguments).unwrap_or_else(|_| arguments.to_string());
            let err_suffix = match arguments_error.as_deref() {
                Some(err) if !err.is_empty() => format!(" [arguments_error: {err}]"),
                _ => String::new(),
            };
            format!("tool_call {name}({id}): {args}{err_suffix}")
        }
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            synthetic,
            failure,
            ..
        } => {
            let mut text_parts = Vec::new();
            let mut media_parts = Vec::new();
            collect_tool_result_parts(content, &mut text_parts, &mut media_parts);
            let combined_text = text_parts.join("\n");
            let mut body =
                truncate_summary_text(&combined_text, SUMMARY_TOOL_RESULT_CHARS, *is_error);
            if !media_parts.is_empty() {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(&media_parts.join("\n"));
            }
            let error_marker = if *is_error { " [error]" } else { "" };
            let synthetic_marker = if *synthetic { " [synthetic]" } else { "" };
            let failure_marker = failure
                .as_ref()
                .map(format_failure_meta)
                .unwrap_or_default();
            format!(
                "tool_result {tool_call_id}{error_marker}{synthetic_marker}{failure_marker}: {body}"
            )
        }
        ContentBlock::Media { kind, source, .. } => render_media_block(kind, source),
        ContentBlock::Hint { hint } => format!("[hint] {hint}"),
        ContentBlock::Custom { kind, .. } => format!("[custom {kind}]"),
    }
}
