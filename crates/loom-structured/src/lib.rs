//! Structured output helper built on the generic agent loop.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::event::{AgentEndReason, AgentEvent};
use loom_core::message::{AgentInput, ContentBlock, Message, Role, ToolResult};
use loom_core::tool::{ExecutionMode, Tool, ToolContext};

/// One initial attempt plus two schema-validation retries.
const MAX_ATTEMPTS: usize = 3;
const FINAL_ANSWER_TOOL: &str = "final_answer";

struct FinalAnswerTool {
    schema: Value,
    delivered: Arc<Mutex<HashMap<String, Value>>>,
}

impl FinalAnswerTool {
    fn new(schema: Value, delivered: Arc<Mutex<HashMap<String, Value>>>) -> Self {
        Self { schema, delivered }
    }
}

#[async_trait]
impl Tool for FinalAnswerTool {
    fn name(&self) -> &str {
        FINAL_ANSWER_TOOL
    }

    fn description(&self) -> &str {
        "Call this tool with the final structured answer matching the required JSON schema. \
         Pass the answer as the tool arguments; do not answer in plain text."
    }

    fn parameters(&self) -> Value {
        self.schema.clone()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        let delivered = Arc::clone(&self.delivered);
        let call_id = ctx.call_id.clone();
        // Defer adoption until post-middleware, post-`after_tool_call`
        // delivery so blocked, errored, timed-out, cancelled, or redacted
        // results cannot leak pre-hook arguments as a successful answer.
        let deferred = ctx.on_result_delivered(move |final_result| {
            if let Some(value) = extract_delivered_answer(final_result) {
                delivered
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(call_id, value);
            }
        });
        if !deferred && !ctx.is_cancelled() {
            self.delivered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(ctx.call_id, args.clone());
        }
        ToolResult::structured("final answer recorded", args)
    }
}

/// Structured-output capability strategy controlling what is attached to
/// outbound model requests in [`run_structured_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StructuredOutputSupport {
    /// Emit `params.response_schema` only; do not attach the `final_answer` tool.
    Native,
    /// Attach the `final_answer` tool only; do not set `params.response_schema`.
    #[default]
    Tool,
    /// Prompt-guided JSON text fallback only; set neither `response_schema`
    /// nor `final_answer`.
    None,
}

/// Options controlling [`run_structured_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructuredOptions {
    pub support: StructuredOutputSupport,
    pub max_attempts: usize,
}

impl Default for StructuredOptions {
    fn default() -> Self {
        Self {
            support: StructuredOutputSupport::default(),
            max_attempts: MAX_ATTEMPTS,
        }
    }
}

impl StructuredOptions {
    pub fn new(support: StructuredOutputSupport) -> Self {
        Self {
            support,
            max_attempts: MAX_ATTEMPTS,
        }
    }

    pub fn with_max_attempts(mut self, max_attempts: usize) -> Self {
        self.max_attempts = max_attempts.max(1);
        self
    }
}

/// Runs `agent` and deserializes the final answer into `T`. The schema is sent
/// natively when the provider supports it, and a `final_answer` tool carries
/// the schema as a fallback for providers that do not.
pub async fn run_structured<T>(
    agent: &Agent,
    context: Vec<Message>,
    input: impl Into<AgentInput>,
    cancel: CancellationToken,
) -> Result<T, LoomError>
where
    T: DeserializeOwned + JsonSchema,
{
    run_structured_inner(agent, context, input, None, MAX_ATTEMPTS, cancel).await
}

/// Runs `agent` with an explicit [`StructuredOutputSupport`] strategy via
/// [`StructuredOptions`], routing strictly to native `response_schema`, the
/// `final_answer` tool, or prompt-guided JSON text fallback.
pub async fn run_structured_with_options<T>(
    agent: &Agent,
    context: Vec<Message>,
    input: impl Into<AgentInput>,
    options: StructuredOptions,
    cancel: CancellationToken,
) -> Result<T, LoomError>
where
    T: DeserializeOwned + JsonSchema,
{
    run_structured_inner(
        agent,
        context,
        input,
        Some(options.support),
        options.max_attempts.max(1),
        cancel,
    )
    .await
}

async fn run_structured_inner<T>(
    agent: &Agent,
    context: Vec<Message>,
    input: impl Into<AgentInput>,
    mode: Option<StructuredOutputSupport>,
    max_attempts: usize,
    cancel: CancellationToken,
) -> Result<T, LoomError>
where
    T: DeserializeOwned + JsonSchema,
{
    let schema = serde_json::to_value(schemars::schema_for!(T)).map_err(|error| {
        LoomError::new(
            ErrorKind::Internal,
            format!("failed to serialize response schema: {error}"),
        )
    })?;
    let attach_schema = matches!(mode, None | Some(StructuredOutputSupport::Native));
    let attach_tool = matches!(mode, None | Some(StructuredOutputSupport::Tool));
    let prompt_fallback = matches!(mode, Some(StructuredOutputSupport::None));

    let delivered: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut params = agent.params().clone();
    params.response_schema = attach_schema.then(|| schema.clone());
    let derived = agent.with_params(params);
    let derived = if attach_tool {
        let tool = Arc::new(FinalAnswerTool::new(schema.clone(), delivered.clone()));
        derived.with_replaced_tool(tool)
    } else {
        derived
    };

    let mut attempt_context = context;
    let mut attempt_input: AgentInput = input.into();
    if prompt_fallback {
        let guidance = format!(
            "Respond with a single JSON value matching this JSON schema:\n```json\n{schema}\n```"
        );
        let mut blocks = attempt_input.content;
        blocks.push(ContentBlock::text(guidance));
        attempt_input = AgentInput::new(blocks);
    }
    let original_input = if attempt_input.is_empty() {
        None
    } else {
        Some(attempt_input.to_user_message())
    };
    let mut original_input_recorded = false;

    for attempt in 0..max_attempts {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        delivered.lock().unwrap_or_else(|e| e.into_inner()).clear();

        let mut collected_messages: Vec<Message> = Vec::new();
        let mut pending_tool_results: Vec<ContentBlock> = Vec::new();
        let mut captured_answer: Option<Value> = None;
        let mut end_reason: Option<AgentEndReason> = None;
        let mut run_error: Option<LoomError> = None;

        let (mut run, _steer) =
            derived.start(attempt_context.clone(), attempt_input, cancel.clone())?;
        while let Some(event) = run.next().await {
            if cancel.is_cancelled() {
                run.cancel();
            }
            match event {
                AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
                    // Tool results are collected from ToolExecutionEnd below so
                    // retries preserve every call/result pair; core's echoed
                    // User/Tool MessageEnd events must not duplicate them.
                    if !pending_tool_results.is_empty() {
                        collected_messages.push(Message::tool_results(std::mem::take(
                            &mut pending_tool_results,
                        )));
                    }
                    collected_messages.push(message);
                }
                AgentEvent::ToolExecutionEnd {
                    tool_call_id,
                    tool_name,
                    result,
                    is_error,
                } => {
                    let delivered_value = delivered
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&tool_call_id);
                    if !is_error
                        && !result.is_error
                        && let Some(value) = delivered_value
                    {
                        captured_answer = Some(value);
                        // Finish the current batch (including ToolCallEnd,
                        // TurnEnd, and AgentEnd hooks), then exit without
                        // starting another model turn.
                        run.stop_after_batch();
                    }
                    pending_tool_results.push(ContentBlock::tool_result(
                        tool_call_id,
                        Some(tool_name),
                        result.content,
                        result.is_error,
                    ));
                }
                AgentEvent::Error { error } => {
                    if run_error.is_none() {
                        run_error = Some(error);
                    }
                }
                AgentEvent::AgentEnd { reason } => {
                    end_reason = Some(reason);
                }
                _ => {}
            }
        }
        drop(run);
        if let Some(assistant) = collected_messages
            .iter()
            .rev()
            .find(|message| message.role == Role::Assistant)
            && captured_answer.is_some()
        {
            fill_unanswered_tool_calls(assistant, &mut pending_tool_results);
        }
        if !pending_tool_results.is_empty() {
            collected_messages.push(Message::tool_results(std::mem::take(
                &mut pending_tool_results,
            )));
        }

        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        // Provider, middleware, and hook failures surface as-is; only schema
        // validation failures are retried.
        if let Some(error) = run_error {
            return Err(error);
        }

        // Require a clean Completed termination even when a final_answer call
        // already delivered, so sibling cancellation, suspension, or error
        // endings cannot be masked as a successful structured result.
        match end_reason {
            Some(AgentEndReason::Completed) => {}
            Some(AgentEndReason::Cancelled) => return Err(LoomError::cancel()),
            Some(AgentEndReason::MaxTurns) => {
                return Err(LoomError::new(
                    ErrorKind::ToolError,
                    "structured output did not complete within max turns",
                ));
            }
            Some(AgentEndReason::Error) => {
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    "agent run ended with an error",
                ));
            }
            Some(AgentEndReason::Suspended) => {
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    "agent run suspended awaiting resolution",
                ));
            }
            None => {
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    "agent run ended without a terminal event",
                ));
            }
        }

        let parsed = match captured_answer {
            Some(value) => Ok(value),
            None => match last_assistant_text(&collected_messages) {
                Some(text) => parse_candidate(&text),
                None => Err("response contained no text".to_string()),
            },
        };

        let validation = parsed.and_then(|value| {
            // Text fallbacks go through the same JSON Schema validation as
            // the final_answer tool so schema-only constraints (length/range/
            // pattern) cannot be bypassed by answering in prose.
            loom_core::validate_tool_arguments(FINAL_ANSWER_TOOL, &schema, value)
                .map_err(|error| error.message)
                .and_then(|value| {
                    serde_json::from_value::<T>(value).map_err(|error| error.to_string())
                })
        });
        match validation {
            Ok(value) => return Ok(value),
            Err(error) => {
                if attempt + 1 >= max_attempts {
                    return Err(LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!(
                            "structured output failed validation after {max_attempts} attempts: {error}"
                        ),
                    ));
                }
                if !original_input_recorded {
                    if let Some(message) = &original_input {
                        attempt_context.push(message.clone());
                    }
                    original_input_recorded = true;
                }
                attempt_context.extend(collected_messages);
                attempt_context.push(Message::user(format!(
                    "Your previous answer did not match the required JSON schema: {error}. \
                     Respond again with a valid answer matching the schema."
                )));
                // The feedback message already carries the next user turn.
                attempt_input = AgentInput::new(Vec::new());
            }
        }
    }

    Err(LoomError::new(
        ErrorKind::InvalidRequest,
        format!("structured output failed validation after {max_attempts} attempts"),
    ))
}

fn fill_unanswered_tool_calls(assistant: &Message, results: &mut Vec<ContentBlock>) {
    let answered: Vec<String> = results
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    for block in &assistant.content {
        if let ContentBlock::ToolCall { id, name, .. } = block
            && !answered.iter().any(|answered_id| answered_id == id)
        {
            results.push(ContentBlock::tool_result(
                id.clone(),
                Some(name.clone()),
                vec![ContentBlock::text(
                    "tool call skipped: final_answer already provided",
                )],
                true,
            ));
        }
    }
}

fn extract_delivered_answer(result: &ToolResult) -> Option<Value> {
    if result.is_error {
        return None;
    }
    if let Some(value) = result.structured_output() {
        return Some(value.clone());
    }
    let text = extract_text_blocks(&result.content)?;
    parse_candidate(&text).ok()
}

fn extract_text_blocks(content: &[ContentBlock]) -> Option<String> {
    let text: String = content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn last_assistant_text(messages: &[Message]) -> Option<String> {
    let message = messages
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)?;
    // Never fall back to companion text from a tool-calling turn (such as a
    // blocked `final_answer` paired with `request_end_invocation()`), and
    // never walk backwards past a textless final assistant turn.
    if message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
    {
        return None;
    }
    extract_text_blocks(&message.content)
}

/// Accepts raw JSON, fenced code blocks anywhere in the text (any or no
/// language tag, objects or arrays), or JSON embedded in surrounding prose
/// between the first `{` and last `}`. Every strategy is tried before
/// returning an error.
fn parse_candidate(text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    let raw_error = match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    for block in fenced_blocks(trimmed) {
        if let Ok(value) = serde_json::from_str::<Value>(block) {
            return Ok(value);
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}'))
        && start < end
        && let Ok(value) = serde_json::from_str::<Value>(&trimmed[start..=end])
    {
        return Ok(value);
    }
    Err(format!("response is not valid JSON: {raw_error}"))
}

fn fenced_blocks(text: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after_fence = &rest[start + 3..];
        let Some(newline) = after_fence.find('\n') else {
            break;
        };
        let body = &after_fence[newline + 1..];
        let Some(close) = body.find("```") else {
            break;
        };
        blocks.push(body[..close].trim());
        rest = &body[close + 3..];
    }
    blocks
}
