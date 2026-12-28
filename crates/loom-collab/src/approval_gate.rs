//! Generic approval-gate contract and [`PendingInteraction`] conversion helpers.
//!
//! Reuses `loom_core::PendingInteraction` / `InteractionResolution` so
//! approval gates ride the existing wire protocol without a separate channel.

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ErrorKind, InteractionResolution, LoomError, PendingInteraction,
};
use serde::{Deserialize, Serialize};

/// Default options presented when an [`ApprovalGateRequest`] omits explicit choices.
pub const DEFAULT_APPROVAL_OPTIONS: &[&str] = &["approve", "reject", "request_revision"];

/// Request asking a user or host policy to approve, reject, or request revision
/// on a collaboration checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalGateRequest {
    pub gate_id: String,
    pub scope_id: String,
    pub title: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

/// Decision returned by an [`ApprovalGateHandler`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ApprovalGateOutcome {
    Approved,
    Rejected,
    RevisionRequested { feedback: String },
}

/// Host-supplied handler resolving collaboration approval gates.
#[async_trait]
pub trait ApprovalGateHandler: Send + Sync {
    async fn request_approval(
        &self,
        req: ApprovalGateRequest,
        cancel: CancellationToken,
    ) -> Result<ApprovalGateOutcome, LoomError>;
}

/// Converts an [`ApprovalGateRequest`] into a standard [`PendingInteraction`].
pub fn approval_gate_to_interaction(req: &ApprovalGateRequest) -> PendingInteraction {
    let mut prompt = format!("{}\n\n{}", req.title, req.summary);
    if !req.artifact_refs.is_empty() {
        prompt.push_str("\n\nArtifacts:");
        for reference in &req.artifact_refs {
            prompt.push_str("\n- ");
            prompt.push_str(reference);
        }
    }
    let options: Vec<String> = if req.options.is_empty() {
        DEFAULT_APPROVAL_OPTIONS
            .iter()
            .map(|opt| (*opt).to_string())
            .collect()
    } else {
        req.options.clone()
    };
    PendingInteraction::user_input_with_options(req.gate_id.clone(), prompt, options)
        .with_source_label(format!("approval_gate:{}", req.scope_id))
}

/// Parses an [`InteractionResolution`] back into an [`ApprovalGateOutcome`].
pub fn parse_approval_gate_resolution(
    resolution: &InteractionResolution,
) -> Result<ApprovalGateOutcome, LoomError> {
    match resolution {
        InteractionResolution::Approved { .. } | InteractionResolution::ApprovedAlways => {
            Ok(ApprovalGateOutcome::Approved)
        }
        InteractionResolution::Denied { .. } => Ok(ApprovalGateOutcome::Rejected),
        InteractionResolution::Answered { answer } => {
            let trimmed = answer.trim();
            if trimmed.is_empty() {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    "approval gate answer must not be empty",
                ));
            }
            let lower = trimmed.to_ascii_lowercase();
            if matches!(lower.as_str(), "approve" | "approved" | "yes" | "ok") {
                return Ok(ApprovalGateOutcome::Approved);
            }
            if matches!(
                lower.as_str(),
                "reject" | "rejected" | "deny" | "denied" | "no"
            ) {
                return Ok(ApprovalGateOutcome::Rejected);
            }
            if matches!(lower.as_str(), "request_revision" | "revision" | "revise") {
                return Ok(ApprovalGateOutcome::RevisionRequested {
                    feedback: String::new(),
                });
            }
            for prefix in ["request_revision:", "revision:", "revise:"] {
                if let Some(rest) = lower.strip_prefix(prefix) {
                    let feedback = trimmed[trimmed.len() - rest.len()..].trim().to_string();
                    return Ok(ApprovalGateOutcome::RevisionRequested { feedback });
                }
            }
            Ok(ApprovalGateOutcome::RevisionRequested {
                feedback: trimmed.to_string(),
            })
        }
    }
}
