//! Provider-backed text summarizer implementing `loom_session::Summarizer`.
//!
//! Compaction and branch summaries use a plain text completion; tool
//! selection, structured output, stop sequences, and provider extras from the
//! main agent request are cleared so they cannot break or truncate it.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, LoomError, MediaKind, Message, ModelEvent, ModelParams,
    ModelProvider, ModelRequest, Role, StopReason,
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

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Data, paths, examples, or references needed to continue]

Keep each section concise. Preserve exact file paths, function names, and error messages.";

const TURN_PREFIX_SYSTEM_PROMPT: &str = "You summarize the earlier context of an ongoing conversation for context compaction. Later messages are stored separately and do not need to be reconstructed. Do not continue the conversation or answer questions in it; reply with the checkpoint text only.

Use this exact format:

## Original Request
[What did the user ask for?]

## Progress So Far
- [Key decisions and work completed in these messages]

## Context Needed to Continue
- [Information from these messages needed to understand the later work]

Only summarize information explicitly present above. Do not infer or recreate later messages.";

pub struct ProviderSummarizer {
    provider: Arc<dyn ModelProvider>,
    model: String,
    params: ModelParams,
    cancel: Option<CancellationToken>,
    budget: Option<Arc<RolloutBudget>>,
}

/// Summarization is a plain text completion: tool selection, structured
/// output, stop sequences, and provider-specific extras from the main agent
/// request can break or truncate it, so only sampling controls pass through.
fn summarizer_params(params: &ModelParams) -> ModelParams {
    ModelParams {
        max_tokens: params.max_tokens,
        temperature: params.temperature,
        thinking: params.thinking.clone(),
        response_schema: None,
        top_p: params.top_p,
        stop: None,
        tool_choice: None,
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
        }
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
        let request = ModelRequest {
            model: self.model.clone(),
            system: Some(system),
            messages: vec![Message::user(render_transcript(messages))],
            tools: Vec::new(),
            params: summarizer_params(&self.params),
            cancel: cancel.clone(),
            ..Default::default()
        };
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
                            ));
                        }
                        Some(StopReason::Cancelled) => return Err(LoomError::cancel()),
                        Some(StopReason::Error) => {
                            return Err(LoomError::provider(
                                "summarizer response ended with an error",
                            ));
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
                        ));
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
                        return Err(LoomError::provider("summarizer returned no text"));
                    }
                    return Ok(text);
                }
                Some(ModelEvent::Error(error)) => return Err(error),
                Some(_) => {}
                None => {
                    return Err(LoomError::provider(
                        "summarizer stream ended without a message",
                    ));
                }
            }
        }
    }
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

fn truncate_summary_text(text: &str, max_chars: usize) -> String {
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str(&format!(
        "\n\n[... {} more characters truncated]",
        total_chars - max_chars
    ));
    truncated
}

fn render_block(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text { text } => text.clone(),
        ContentBlock::Thinking { .. } => String::new(),
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
            ..
        } => {
            let args = serde_json::to_string(arguments).unwrap_or_else(|_| arguments.to_string());
            format!("tool_call {name}({id}): {args}")
        }
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            let text = content
                .iter()
                .filter_map(|inner| match inner {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let text = truncate_summary_text(&text, SUMMARY_TOOL_RESULT_CHARS);
            let marker = if *is_error { " [error]" } else { "" };
            format!("tool_result {tool_call_id}{marker}: {text}")
        }
        ContentBlock::Media { kind, .. } => match kind {
            MediaKind::Image => "[image]".to_string(),
            MediaKind::Audio => "[audio]".to_string(),
            MediaKind::Video => "[video]".to_string(),
            MediaKind::File => "[file]".to_string(),
        },
        ContentBlock::Hint { hint } => format!("[hint] {hint}"),
        ContentBlock::Custom { kind, .. } => format!("[custom {kind}]"),
    }
}
