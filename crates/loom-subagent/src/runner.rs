use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use async_trait::async_trait;

use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::{AgentInput, ArtifactRef, ContentBlock};
use serde::{Deserialize, Serialize};

use crate::definition::SubagentDefinition;
use crate::manifest::{ChildContextManifest, ChildReturnEnvelope};

/// Sink forwarded to a child runner for structured progress updates.
pub type SubagentProgress = Arc<dyn Fn(serde_json::Value) + Send + Sync>;

/// What a child run produced when it finished normally.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChildRunResult {
    pub final_text: String,
    pub diff_summary: Option<String>,
    /// Structured return envelope produced by the runner or synthesized by the
    /// runtime from `final_text`.
    pub envelope: Option<ChildReturnEnvelope>,
    /// Full original payload artifact spilled by the runtime when bounding an
    /// oversized foreground result, so outer envelope wrappers can re-fit
    /// within the return budget without spilling a second truncated blob.
    pub spilled_artifact: Option<ArtifactRef>,
    /// Original character count of the payload spilled into `spilled_artifact`.
    pub spilled_original_chars: Option<usize>,
}

impl ChildRunResult {
    pub fn new(final_text: impl Into<String>) -> Self {
        Self {
            final_text: final_text.into(),
            diff_summary: None,
            envelope: None,
            spilled_artifact: None,
            spilled_original_chars: None,
        }
    }

    pub fn with_diff_summary(mut self, diff_summary: Option<String>) -> Self {
        self.diff_summary = diff_summary;
        self
    }

    pub fn with_envelope(mut self, envelope: ChildReturnEnvelope) -> Self {
        self.envelope = Some(envelope);
        self
    }

    /// Return the structured envelope if present, filling missing identity
    /// metadata, or synthesize one from `final_text`.
    pub fn resolved_envelope(
        &self,
        child_session_id: &str,
        definition: Option<&str>,
    ) -> ChildReturnEnvelope {
        let mut envelope = match &self.envelope {
            Some(existing) => existing.clone(),
            None => ChildReturnEnvelope::from_plain_text(child_session_id, &self.final_text),
        };
        if envelope.child_session_id.trim().is_empty() {
            envelope.child_session_id = child_session_id.to_string();
        }
        if envelope.definition.is_none()
            && let Some(def) = definition.map(str::trim).filter(|name| !name.is_empty())
        {
            envelope.definition = Some(def.to_string());
        }
        envelope
    }
}

/// Split an [`AgentInput`] into joined text content and non-text blocks (such
/// as `ContentBlock::Media`).
pub fn split_agent_input(input: &AgentInput) -> (String, Vec<ContentBlock>) {
    let mut texts = Vec::new();
    let mut extra = Vec::new();
    for block in &input.content {
        match block {
            ContentBlock::Text { text } => texts.push(text.as_str()),
            other => extra.push(other.clone()),
        }
    }
    (texts.join("\n"), extra)
}

/// Returns `true` when `input` has neither non-whitespace text nor any
/// non-text content blocks (such as media).
pub fn is_agent_input_empty(input: &AgentInput) -> bool {
    let (text, extra) = split_agent_input(input);
    text.trim().is_empty() && extra.is_empty()
}

/// Resolved inputs for one child run, assembled by the runtime from the
/// definition and call site.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildRunSpec {
    pub child_session_id: String,
    pub definition: SubagentDefinition,
    pub depth: usize,
    pub prompt: String,
    pub max_turns: usize,
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_manifest: Option<ChildContextManifest>,
    /// Additional non-text content blocks (such as validated
    /// `ContentBlock::Media`) carried alongside `prompt`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_content: Vec<ContentBlock>,
}

impl ChildRunSpec {
    pub fn new(
        child_session_id: impl Into<String>,
        definition: SubagentDefinition,
        depth: usize,
        prompt: impl Into<String>,
        max_turns: usize,
        timeout_ms: Option<u64>,
    ) -> Self {
        Self {
            child_session_id: child_session_id.into(),
            definition,
            depth,
            prompt: prompt.into(),
            max_turns,
            timeout_ms,
            context_manifest: None,
            extra_content: Vec::new(),
        }
    }

    pub fn with_context_manifest(mut self, manifest: ChildContextManifest) -> Self {
        self.context_manifest = Some(manifest);
        self
    }

    pub fn with_extra_content(mut self, extra_content: Vec<ContentBlock>) -> Self {
        self.extra_content = extra_content;
        self
    }

    /// Assemble a full [`AgentInput`] combining `effective_prompt` (when
    /// non-empty) with any `extra_content` blocks carried on this spec.
    pub fn agent_input_with_prompt(&self, effective_prompt: String) -> AgentInput {
        let mut content = Vec::with_capacity(self.extra_content.len() + 1);
        if !effective_prompt.is_empty() || self.extra_content.is_empty() {
            content.push(ContentBlock::text(effective_prompt));
        }
        content.extend(self.extra_content.iter().cloned());
        AgentInput::new(content)
    }

    /// Render the initial user prompt for a fresh (non-resume) child run.
    ///
    /// When `context_manifest` is present, renders its structured sections
    /// (`task_brief` falling back to `self.prompt`, authorized `context_refs`,
    /// `constraints`, `completion_criteria`, and `return_contract`). Otherwise
    /// returns `self.prompt`.
    pub fn rendered_initial_prompt(&self) -> String {
        match &self.context_manifest {
            Some(manifest) => {
                let mut effective = manifest.clone();
                if effective.task_brief.trim().is_empty() {
                    effective.task_brief = self.prompt.clone();
                }
                let rendered = effective.render_prompt();
                if rendered.is_empty() {
                    self.prompt.clone()
                } else {
                    rendered
                }
            }
            None => self.prompt.clone(),
        }
    }
}

/// Why a child run ended, passed to [`ChildAgentRunner::finalize_child`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildRunEndKind {
    /// The run returned a result and was not stopped.
    Completed,
    /// The run returned an error.
    Failed,
    /// The per-run timeout fired.
    TimedOut,
    /// The run was stopped, cancelled, or shut down.
    Cancelled,
    /// The runtime task or future was dropped before the run finished.
    Abandoned,
}

/// Finalization context handed to [`ChildAgentRunner::finalize_child`].
#[derive(Debug, Clone, Copy)]
pub struct ChildFinalizeContext<'a> {
    pub child_session_id: &'a str,
    pub definition: &'a SubagentDefinition,
    pub depth: usize,
    pub kind: ChildRunEndKind,
    /// The successful run result when one exists; `None` on failure, timeout,
    /// cancellation, or abandonment.
    pub result: Option<&'a ChildRunResult>,
}

/// Host implementation that actually runs a child agent loop. The host
/// assembles the child from `spec.definition`; nested delegation is bounded by
/// depth and the framework tool filter removes `delegate` at the depth limit.
#[async_trait]
pub trait ChildAgentRunner: Send + Sync {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError>;

    /// Resume a previously finished child session with a new prompt. Hosts
    /// that do not support resuming keep the default error.
    async fn resume_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "subagent runner does not support resume",
        ))
    }

    /// Queue steer input into a running child. Returns `true` when the input
    /// was queued, `false` when the child cannot be steered.
    fn steer_child(&self, _child_session_id: &str, _input: &str) -> Result<bool, LoomError> {
        Ok(false)
    }

    /// Queue a full [`AgentInput`] (text and media blocks) as steer input into
    /// a running child. Defaults to forwarding the extracted text to
    /// [`Self::steer_child`] for runners that only accept text.
    fn steer_child_input(
        &self,
        child_session_id: &str,
        input: &AgentInput,
    ) -> Result<bool, LoomError> {
        let (text, _extra) = split_agent_input(input);
        self.steer_child(child_session_id, &text)
    }

    /// Finalize host-owned resources for one child run.
    ///
    /// The runtime calls this exactly once per run on every exit path:
    /// completion, failure, timeout, cancellation, and an abandoned run whose
    /// runtime future was dropped before finishing. The callback runs outside
    /// the runtime's children lock, before the concurrency permit is released,
    /// and before any terminal notification is delivered. Panics are caught and
    /// treated as returning `None`.
    ///
    /// Returning `Some(diff_summary)` fills an absent
    /// [`ChildRunResult::diff_summary`] on success and supplies the
    /// `diff_summary` of a failure notification.
    fn finalize_child(&self, _context: ChildFinalizeContext<'_>) -> Option<String> {
        None
    }
}

pub(crate) fn invoke_finalize_child(
    runner: &dyn ChildAgentRunner,
    child_session_id: &str,
    definition: &SubagentDefinition,
    depth: usize,
    kind: ChildRunEndKind,
    result: Option<&ChildRunResult>,
) -> Option<String> {
    let context = ChildFinalizeContext {
        child_session_id,
        definition,
        depth,
        kind,
        result,
    };
    std::panic::catch_unwind(AssertUnwindSafe(|| runner.finalize_child(context))).unwrap_or(None)
}
