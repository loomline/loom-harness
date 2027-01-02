use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::execution::{
    Deadline, ExecutionControl, ExecutionRef, ModelAttemptContext, TraceContext,
    canonical_arguments_digest,
};
use crate::provider::ModelRequest;

use super::next::BoxFuture;

/// Closed catalog of middleware around-points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MiddlewarePoint {
    ModelCall,
    ToolCall,
    Compaction,
    SystemPrompt,
}

impl MiddlewarePoint {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ModelCall => "model_call",
            Self::ToolCall => "tool_call",
            Self::Compaction => "compaction",
            Self::SystemPrompt => "system_prompt",
        }
    }

    /// Default per-registration `next` call ceiling for this around-point.
    pub const fn default_max_next_calls(self) -> u32 {
        match self {
            Self::ModelCall => 8,
            Self::ToolCall => 1,
            Self::Compaction => 2,
            Self::SystemPrompt => 1,
        }
    }
}

/// Stream interception mode declared by a `model_call` middleware.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamMode {
    #[default]
    Passthrough,
    WrapStream,
    RequiresCompleteResponse,
}

/// Lightweight read-only view pointing to the active Execution Context plus
/// point metadata and remaining `Next` call budget.
///
/// Per C8, this never duplicates `cancel`, `deadline`, or `attempt` carriers.
pub struct MiddlewareContext<'a> {
    pub execution: &'a ExecutionRef,
    pub control: &'a ExecutionControl,
    pub attempt: Option<&'a ModelAttemptContext>,
    pub point: MiddlewarePoint,
    pub next_budget: u32,
}

impl<'a> MiddlewareContext<'a> {
    pub fn new(
        execution: &'a ExecutionRef,
        control: &'a ExecutionControl,
        attempt: Option<&'a ModelAttemptContext>,
        point: MiddlewarePoint,
        next_budget: u32,
    ) -> Self {
        Self {
            execution,
            control,
            attempt,
            point,
            next_budget,
        }
    }
}

/// Canonical SHA-256 digest of the security-relevant fields gated by
/// `model.request` (`model`, `system`, `tools`, `messages`, `ephemeral_tail`,
/// `ephemeral_tail_meta`, `params`, `prompt_cache_key`).
pub fn model_request_gate_digest(request: &ModelRequest) -> String {
    let payload = json!({
        "model": &request.model,
        "system": &request.system,
        "tools": &request.tools,
        "messages": &request.messages,
        "ephemeral_tail": &request.ephemeral_tail,
        "ephemeral_tail_meta": &request.ephemeral_tail_meta,
        "params": &request.params,
        "prompt_cache_key": &request.prompt_cache_key,
    });
    canonical_arguments_digest(&payload)
}

/// Snapshot of a post-`model.request` middleware rewrite passed to
/// [`ModelCallRewriteValidator`].
#[derive(Debug, Clone)]
pub struct ModelCallRewrite {
    /// Request as approved after `model.request` (`before_provider_request`),
    /// before any `model_call` middleware ran.
    pub original: ModelRequest,
    /// Candidate request emerging from `model_call` middleware right before
    /// `provider.stream`.
    pub current: ModelRequest,
    /// Canonical SHA-256 digest of `(model, tools, messages, ephemeral_tail)`
    /// on `original`.
    pub original_digest: String,
    /// Canonical SHA-256 digest of `(model, tools, messages, ephemeral_tail)`
    /// on `current`.
    pub current_digest: String,
    /// Whether `model.request` returned `Verdict::Ask` and required
    /// interactive broker approval for `original`.
    pub gate_approved: bool,
}

impl ModelCallRewrite {
    pub fn new(original: ModelRequest, current: ModelRequest, gate_approved: bool) -> Self {
        let original_digest = model_request_gate_digest(&original);
        let current_digest = model_request_gate_digest(&current);
        Self {
            original,
            current,
            original_digest,
            current_digest,
            gate_approved,
        }
    }

    pub fn model_changed(&self) -> bool {
        self.current.model != self.original.model
    }

    pub fn system_changed(&self) -> bool {
        self.current.system != self.original.system
    }

    pub fn tools_changed(&self) -> bool {
        self.current.tools != self.original.tools
    }

    pub fn messages_changed(&self) -> bool {
        self.current.messages != self.original.messages
    }

    pub fn ephemeral_tail_changed(&self) -> bool {
        self.current.ephemeral_tail != self.original.ephemeral_tail
    }

    pub fn ephemeral_tail_meta_changed(&self) -> bool {
        self.current.ephemeral_tail_meta != self.original.ephemeral_tail_meta
    }

    pub fn params_changed(&self) -> bool {
        self.current.params != self.original.params
    }

    pub fn prompt_cache_key_changed(&self) -> bool {
        self.current.prompt_cache_key != self.original.prompt_cache_key
    }

    pub fn any_gated_field_changed(&self) -> bool {
        self.model_changed()
            || self.system_changed()
            || self.tools_changed()
            || self.messages_changed()
            || self.ephemeral_tail_changed()
            || self.ephemeral_tail_meta_changed()
            || self.params_changed()
            || self.prompt_cache_key_changed()
    }
}

/// Optional async host callback invoked when `model_call` middleware mutates
/// `model`, `tools`, `messages`, or `ephemeral_tail` after `model.request`.
pub type ModelCallRewriteValidator =
    Arc<dyn Fn(ModelCallRewrite) -> BoxFuture<'static, Result<(), LoomError>> + Send + Sync>;

/// Wrap a synchronous rewrite validator into an async
/// [`ModelCallRewriteValidator`].
pub fn sync_model_rewrite_validator<F>(validator: F) -> ModelCallRewriteValidator
where
    F: Fn(&ModelCallRewrite) -> Result<(), LoomError> + Send + Sync + 'static,
{
    let validator = Arc::new(validator);
    Arc::new(move |rewrite| {
        let validator = Arc::clone(&validator);
        Box::pin(async move { validator(&rewrite) })
    })
}

/// Execution identity snapshot captured at `model_call` entry so middleware
/// cannot tamper with lineage, cancellation, deadlines, trace, or attempt
/// counters before `provider.stream`.
#[derive(Clone)]
pub(crate) struct FrozenExecutionIdentity {
    execution: ExecutionRef,
    model_call_id: String,
    attempt: u32,
    cancel: CancellationToken,
    deadline: Option<Deadline>,
    trace: TraceContext,
    reprojection_attempt: usize,
    overflow_compaction_attempt: usize,
    retry_attempt: u32,
}

impl FrozenExecutionIdentity {
    pub(crate) fn from_request(request: &ModelRequest) -> Self {
        Self {
            execution: request.attempt.execution.clone(),
            model_call_id: request.attempt.model_call_id.clone(),
            attempt: request.attempt.attempt,
            cancel: request.attempt.cancel.clone(),
            deadline: request.attempt.deadline,
            trace: request.attempt.trace.clone(),
            reprojection_attempt: request.reprojection_attempt,
            overflow_compaction_attempt: request.overflow_compaction_attempt,
            retry_attempt: request.retry_attempt,
        }
    }

    pub(crate) fn verify(
        &self,
        current: &ModelRequest,
        expected_retry_delta: u32,
    ) -> Result<(), LoomError> {
        if current.attempt.execution != self.execution {
            return Err(identity_tampered_error("attempt.execution"));
        }
        if current.attempt.model_call_id != self.model_call_id {
            return Err(identity_tampered_error("attempt.model_call_id"));
        }
        if !self.cancel.same_token(&current.attempt.cancel) {
            return Err(identity_tampered_error("attempt.cancel"));
        }
        if current.attempt.deadline != self.deadline {
            return Err(identity_tampered_error("attempt.deadline"));
        }
        if current.attempt.trace != self.trace {
            return Err(identity_tampered_error("attempt.trace"));
        }
        if current.reprojection_attempt != self.reprojection_attempt {
            return Err(identity_tampered_error("reprojection_attempt"));
        }
        if current.overflow_compaction_attempt != self.overflow_compaction_attempt {
            return Err(identity_tampered_error("overflow_compaction_attempt"));
        }
        let Some(retry_delta) = current.retry_attempt.checked_sub(self.retry_attempt) else {
            return Err(identity_tampered_error("retry_attempt"));
        };
        if retry_delta != expected_retry_delta {
            return Err(identity_tampered_error("retry_attempt"));
        }
        if current.attempt.attempt != self.attempt.saturating_add(retry_delta) {
            return Err(identity_tampered_error("attempt.attempt"));
        }
        Ok(())
    }
}

fn identity_tampered_error(field: &str) -> LoomError {
    LoomError::new(
        ErrorKind::Permission,
        format!("model_call middleware cannot mutate frozen execution identity `{field}`"),
    )
    .with_retryable(false)
    .with_phase(ErrorPhase::Middleware)
    .with_details(json!({
        "code": "model_rewrite_identity_tampered",
        "field": field,
    }))
}
