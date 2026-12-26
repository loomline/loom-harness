use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::artifact::ArtifactRef;
use crate::error::{ErrorKind, LoomError};
use crate::message::ToolResult;

use super::identity::ExecutionRef;
use super::state::{MergedBatchEffects, SuspensionRequest};

/// Whether an operation may be replayed inside an explicit host-triggered
/// continuation invocation after a crash.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReplaySafety {
    #[default]
    NotReplaySafe,
    ReplaySafe {
        idempotency_key: String,
    },
}

/// Write-ahead intent record committed for every admitted tool call in
/// assistant source order before any sibling tool executes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationIntentRecord {
    pub execution: ExecutionRef,
    pub tool_call_id: String,
    pub tool_name: String,
    pub source_ordinal: usize,
    pub attempt: u32,
    pub argument_digest: String,
    /// Effective tool arguments after preflight coercion and `before_tool_call`
    /// rewrites, bound to `argument_digest`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_generation: Option<u64>,
    #[serde(default)]
    pub replay_safety: ReplaySafety,
}

/// Classification of an operation's terminal or interrupted outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OperationOutcomeStatus {
    Completed,
    Denied,
    Cancelled,
    TimedOut,
    Interrupted { outcome_unknown: bool },
    NotStarted,
}

/// Outcome record committed as each operation settles (or fails preflight).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationOutcomeRecord {
    pub execution: ExecutionRef,
    pub tool_call_id: String,
    pub tool_name: String,
    pub attempt: u32,
    pub status: OperationOutcomeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ErrorKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ArtifactRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspension: Option<SuspensionRequest>,
}

/// Core/runtime write-ahead boundary for operation intents and outcomes.
///
/// Middleware never writes canonical session JSONL; the loop/batch boundary
/// calls `commit_intents` once in source order before any sibling starts, and
/// calls `commit_outcome` immediately as each call settles.
#[async_trait]
pub trait OperationCommitPort: Send + Sync {
    async fn commit_intents(&self, intents: Vec<OperationIntentRecord>) -> Result<(), LoomError>;

    async fn commit_outcome(&self, outcome: OperationOutcomeRecord) -> Result<(), LoomError>;
}

/// Default no-op [`OperationCommitPort`] used when persistence is disabled.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopOperationCommitPort;

#[async_trait]
impl OperationCommitPort for NoopOperationCommitPort {
    async fn commit_intents(&self, _intents: Vec<OperationIntentRecord>) -> Result<(), LoomError> {
        Ok(())
    }

    async fn commit_outcome(&self, _outcome: OperationOutcomeRecord) -> Result<(), LoomError> {
        Ok(())
    }
}

/// Optional host callback invoked with deterministically merged batch effects
/// after a tool batch finishes (or after completed siblings settle on
/// suspension).
#[async_trait]
pub trait EffectCommitPort: Send + Sync {
    async fn commit_effects(
        &self,
        execution: ExecutionRef,
        effects: MergedBatchEffects,
    ) -> Result<(), LoomError>;
}
