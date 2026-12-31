use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::artifact::ArtifactRef;
use crate::error::LoomError;
use crate::message::ToolResult;

use super::identity::CommitSeq;

/// Typed lifetime and visibility scope for execution state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateScope {
    App,
    User,
    Session,
    Invocation,
    Operation,
}

/// Structured state key preventing colon-prefix spoofing across scopes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StateKey {
    pub scope: StateScope,
    pub namespace: String,
    pub key: String,
}

impl StateKey {
    pub fn new(scope: StateScope, namespace: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            scope,
            namespace: namespace.into(),
            key: key.into(),
        }
    }
}

impl fmt::Display for StateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}/{}/{}", self.scope, self.namespace, self.key)
    }
}

/// State mutation operation. Only `Append` and `CounterAdd` merge
/// commutatively across concurrent operations in the same parallel batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", content = "value", rename_all = "snake_case")]
pub enum StateOperation {
    Set(Value),
    Delete,
    Append(Vec<Value>),
    CounterAdd(i64),
}

/// Buffered state delta emitted by an operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateDelta {
    pub key: StateKey,
    pub operation: StateOperation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<CommitSeq>,
}

/// One prior resolved suspension delivered inside [`ToolResumeContext`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SuspensionResolutionEntry {
    pub interaction_id: String,
    pub resolution: crate::interaction::InteractionResolution,
}

/// Resume context delivered to a tool on re-entry after one or more durable
/// suspensions are resolved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResumeContext {
    pub suspension_id: String,
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolutions: Vec<SuspensionResolutionEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Value>,
}

impl ToolResumeContext {
    pub fn latest_resolution(&self) -> Option<&crate::interaction::InteractionResolution> {
        self.resolutions
            .iter()
            .rev()
            .find(|entry| entry.interaction_id == self.suspension_id)
            .or_else(|| self.resolutions.last())
            .map(|entry| &entry.resolution)
    }
}

/// Shared metadata header flattened across all [`SuspensionRequest`] variants.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SuspensionHeader {
    pub interaction_id: String,
    pub tool_call_id: String,
    pub operation_id: String,
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Value>,
}

impl SuspensionHeader {
    pub fn new(
        interaction_id: impl Into<String>,
        tool_call_id: impl Into<String>,
        operation_id: impl Into<String>,
        attempt: u32,
    ) -> Self {
        Self {
            interaction_id: interaction_id.into(),
            tool_call_id: tool_call_id.into(),
            operation_id: operation_id.into(),
            attempt,
            ..Self::default()
        }
    }
}

/// Structured tool suspension request. Suspensions are never error
/// classifications; they halt further model calls until resolved by the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SuspensionRequest {
    ConfirmationRequired {
        #[serde(flatten)]
        header: SuspensionHeader,
        tool_name: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        suggestions: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        scope_options: Vec<String>,
    },
    CredentialRequired {
        #[serde(flatten)]
        header: SuspensionHeader,
        audience: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        scopes: Vec<String>,
        reason: String,
    },
    UserInput {
        #[serde(flatten)]
        header: SuspensionHeader,
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<String>,
    },
}

impl SuspensionRequest {
    pub fn header(&self) -> &SuspensionHeader {
        match self {
            Self::ConfirmationRequired { header, .. }
            | Self::CredentialRequired { header, .. }
            | Self::UserInput { header, .. } => header,
        }
    }

    pub fn header_mut(&mut self) -> &mut SuspensionHeader {
        match self {
            Self::ConfirmationRequired { header, .. }
            | Self::CredentialRequired { header, .. }
            | Self::UserInput { header, .. } => header,
        }
    }

    pub fn interaction_id(&self) -> &str {
        &self.header().interaction_id
    }

    pub fn tool_call_id(&self) -> &str {
        &self.header().tool_call_id
    }

    pub fn operation_id(&self) -> &str {
        &self.header().operation_id
    }

    pub fn attempt(&self) -> u32 {
        self.header().attempt
    }

    pub fn remaining_timeout_ms(&self) -> Option<u64> {
        self.header().remaining_timeout_ms
    }

    pub fn tool_name(&self) -> Option<&str> {
        match self {
            Self::ConfirmationRequired { tool_name, .. } => Some(tool_name.as_str()),
            Self::CredentialRequired { .. } | Self::UserInput { .. } => None,
        }
    }

    pub fn argument_digest(&self) -> Option<&str> {
        self.header().argument_digest.as_deref()
    }

    pub fn extension_id(&self) -> Option<&str> {
        self.header().extension_id.as_deref()
    }

    pub fn extension_generation(&self) -> Option<u64> {
        self.header().extension_generation
    }

    pub fn checkpoint(&self) -> Option<&Value> {
        self.header().checkpoint.as_ref()
    }

    pub fn with_checkpoint(mut self, checkpoint: Option<Value>) -> Self {
        self.header_mut().checkpoint = checkpoint;
        self
    }

    pub fn with_argument_digest(mut self, digest: impl Into<String>) -> Self {
        self.header_mut().argument_digest = Some(digest.into());
        self
    }

    pub fn with_extension_metadata(
        mut self,
        extension_id: Option<String>,
        extension_generation: Option<u64>,
        argument_digest: Option<String>,
    ) -> Self {
        let header = self.header_mut();
        if extension_id.is_some() {
            header.extension_id = extension_id;
        }
        if extension_generation.is_some() {
            header.extension_generation = extension_generation;
        }
        if argument_digest.is_some() {
            header.argument_digest = argument_digest;
        }
        self
    }

    pub fn stamp_call_identity(
        mut self,
        call_id: impl Into<String>,
        operation_id: impl Into<String>,
        attempt: u32,
    ) -> Self {
        let header = self.header_mut();
        header.tool_call_id = call_id.into();
        header.operation_id = operation_id.into();
        header.attempt = attempt;
        self
    }
}

/// Effects produced by a single operation over its isolated overlay.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExecutionEffects {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state: Vec<StateDelta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ArtifactRef>,
    #[serde(default)]
    pub end_invocation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspension: Option<SuspensionRequest>,
}

impl ExecutionEffects {
    pub fn is_empty(&self) -> bool {
        self.state.is_empty()
            && self.artifacts.is_empty()
            && !self.end_invocation
            && self.suspension.is_none()
    }

    pub fn is_suspended(&self) -> bool {
        self.suspension.is_some()
    }
}

/// Result of deterministically merging a tool batch's source-ordered effects.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MergedBatchEffects {
    pub state: Vec<StateDelta>,
    pub artifacts: Vec<ArtifactRef>,
    pub end_invocation: bool,
    pub suspensions: Vec<SuspensionRequest>,
}

/// Pure read-only state snapshot trait implemented by runtime/host backends.
pub trait StateAccessor: Send + Sync {
    fn get(&self, key: &StateKey) -> Option<Value>;

    fn revision(&self, scope: StateScope) -> CommitSeq;
}

/// Default no-op state accessor returning empty values and revision zero.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopStateAccessor;

impl StateAccessor for NoopStateAccessor {
    fn get(&self, _key: &StateKey) -> Option<Value> {
        None
    }

    fn revision(&self, _scope: StateScope) -> CommitSeq {
        CommitSeq::ZERO
    }
}

/// Immutable in-memory snapshot implementation of [`StateAccessor`].
#[derive(Debug, Clone, Default)]
pub struct MemoryStateAccessor {
    values: BTreeMap<StateKey, Value>,
    revisions: BTreeMap<StateScope, CommitSeq>,
}

impl MemoryStateAccessor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_value(mut self, key: StateKey, value: Value) -> Self {
        self.values.insert(key, value);
        self
    }

    pub fn with_revision(mut self, scope: StateScope, revision: CommitSeq) -> Self {
        self.revisions.insert(scope, revision);
        self
    }

    pub fn apply_delta(&mut self, delta: &StateDelta) -> Result<(), LoomError> {
        apply_operation(&mut self.values, &delta.key, &delta.operation)
    }
}

impl StateAccessor for MemoryStateAccessor {
    fn get(&self, key: &StateKey) -> Option<Value> {
        self.values.get(key).cloned()
    }

    fn revision(&self, scope: StateScope) -> CommitSeq {
        self.revisions
            .get(&scope)
            .copied()
            .unwrap_or(CommitSeq::ZERO)
    }
}

fn apply_operation(
    map: &mut BTreeMap<StateKey, Value>,
    key: &StateKey,
    op: &StateOperation,
) -> Result<(), LoomError> {
    match op {
        StateOperation::Set(value) => {
            map.insert(key.clone(), value.clone());
        }
        StateOperation::Delete => {
            map.remove(key);
        }
        StateOperation::Append(items) => match map.get_mut(key) {
            Some(Value::Array(existing)) => existing.extend(items.iter().cloned()),
            Some(_) => {
                return Err(LoomError::state_conflict(format!(
                    "cannot append to non-array state key `{key}`"
                )));
            }
            None => {
                map.insert(key.clone(), Value::Array(items.clone()));
            }
        },
        StateOperation::CounterAdd(delta) => match map.get(key) {
            Some(Value::Number(num)) => {
                let current = num.as_i64().ok_or_else(|| {
                    LoomError::state_conflict(format!(
                        "cannot add counter to non-i64 state key `{key}`"
                    ))
                })?;
                let next = current.checked_add(*delta).ok_or_else(|| {
                    LoomError::state_conflict(format!("counter overflow on state key `{key}`"))
                })?;
                map.insert(key.clone(), Value::from(next));
            }
            Some(_) => {
                return Err(LoomError::state_conflict(format!(
                    "cannot add counter to non-numeric state key `{key}`"
                )));
            }
            None => {
                map.insert(key.clone(), Value::from(*delta));
            }
        },
    }
    Ok(())
}

type PostDeliveryCallback = Box<dyn FnOnce(&ToolResult) + Send>;

/// One-shot post-delivery callbacks collected during a tool execution and
/// invoked only once the call's outcome is committed and delivered.
#[derive(Default)]
pub(crate) struct PostDeliveryCallbacks(Vec<PostDeliveryCallback>);

impl PostDeliveryCallbacks {
    pub(crate) fn run(self, result: &ToolResult) {
        for callback in self.0 {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                callback(result);
            }));
        }
    }
}

/// Private per-operation overlay over an immutable [`StateAccessor`] snapshot.
///
/// Reads observe the committed snapshot plus this operation's own uncommitted
/// deltas; parallel siblings never observe each other's uncommitted writes.
#[derive(Clone)]
pub struct EffectCollector {
    snapshot: Arc<dyn StateAccessor>,
    inner: Arc<Mutex<ExecutionEffects>>,
    post_delivery: Arc<Mutex<Vec<PostDeliveryCallback>>>,
}

impl fmt::Debug for EffectCollector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let callbacks = self
            .post_delivery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        f.debug_struct("EffectCollector")
            .field("deltas", &guard.state.len())
            .field("artifacts", &guard.artifacts.len())
            .field("end_invocation", &guard.end_invocation)
            .field("suspended", &guard.suspension.is_some())
            .field("post_delivery_callbacks", &callbacks)
            .finish()
    }
}

impl EffectCollector {
    pub fn new(snapshot: Arc<dyn StateAccessor>) -> Self {
        Self {
            snapshot,
            inner: Arc::new(Mutex::new(ExecutionEffects::default())),
            post_delivery: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Read a key from the immutable snapshot overlaid with this collector's
    /// uncommitted deltas.
    pub fn get(&self, key: &StateKey) -> Option<Value> {
        let mut current = self.snapshot.get(key);
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for delta in &guard.state {
            if &delta.key != key {
                continue;
            }
            match &delta.operation {
                StateOperation::Set(value) => current = Some(value.clone()),
                StateOperation::Delete => current = None,
                StateOperation::Append(items) => match &mut current {
                    Some(Value::Array(existing)) => existing.extend(items.iter().cloned()),
                    None => current = Some(Value::Array(items.clone())),
                    Some(_) => {}
                },
                StateOperation::CounterAdd(add) => match &current {
                    Some(Value::Number(num)) => {
                        if let Some(next) = num.as_i64().and_then(|v| v.checked_add(*add)) {
                            current = Some(Value::from(next));
                        }
                    }
                    None => current = Some(Value::from(*add)),
                    Some(_) => {}
                },
            }
        }
        current
    }

    pub fn revision(&self, scope: StateScope) -> CommitSeq {
        self.snapshot.revision(scope)
    }

    pub fn record_delta(&self, mut delta: StateDelta) {
        if delta.base_revision.is_none() {
            delta.base_revision = Some(self.snapshot.revision(delta.key.scope));
        }
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .push(delta);
    }

    pub fn record_artifact(&self, artifact: ArtifactRef) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .artifacts
            .push(artifact);
    }

    pub fn request_end_invocation(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .end_invocation = true;
    }

    pub fn record_suspension(&self, request: SuspensionRequest) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suspension = Some(request);
    }

    pub fn has_suspension(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suspension
            .is_some()
    }

    pub fn on_result_delivered(&self, callback: impl FnOnce(&ToolResult) + Send + 'static) {
        self.post_delivery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Box::new(callback));
    }

    pub(crate) fn discard_post_delivery(&self) {
        self.post_delivery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(crate) fn take_post_delivery(&self) -> PostDeliveryCallbacks {
        let mut guard = self.post_delivery.lock().unwrap_or_else(|e| e.into_inner());
        PostDeliveryCallbacks(std::mem::take(&mut *guard))
    }

    pub fn take_effects(&self) -> ExecutionEffects {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    pub fn discard(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = ExecutionEffects::default();
        drop(guard);
        self.discard_post_delivery();
    }
}

struct MergedKeyEntry {
    owner: usize,
    delta: StateDelta,
}

/// Deterministically merge source-ordered operation effects from a tool batch.
///
/// Suspended attempts contribute only their `SuspensionRequest`; their state,
/// artifact, and `end_invocation` effects are discarded so a resumed attempt
/// commits them exactly once. If any suspension is present, `end_invocation`
/// from completed siblings is deferred (`false`).
///
/// Concurrent non-commutative writes (`Set`/`Delete`, or mixed operation kinds)
/// to the same [`StateKey`] across distinct completed operations fail with
/// [`LoomError::state_conflict`]. `Append` and `CounterAdd` merge commutatively.
pub fn merge_batch_effects(
    batch_effects: &[ExecutionEffects],
) -> Result<MergedBatchEffects, LoomError> {
    let mut merged_keys: BTreeMap<StateKey, MergedKeyEntry> = BTreeMap::new();
    let mut artifacts = Vec::new();
    let mut end_invocation = false;
    let mut suspensions = Vec::new();

    for (owner, effects) in batch_effects.iter().enumerate() {
        if let Some(suspension) = &effects.suspension {
            // Discard the suspended attempt's overlay; only the suspension is
            // carried forward so resumption commits state exactly once.
            suspensions.push(suspension.clone());
            continue;
        }
        artifacts.extend(effects.artifacts.iter().cloned());
        if effects.end_invocation {
            end_invocation = true;
        }
        for delta in &effects.state {
            match merged_keys.get_mut(&delta.key) {
                None => {
                    merged_keys.insert(
                        delta.key.clone(),
                        MergedKeyEntry {
                            owner,
                            delta: delta.clone(),
                        },
                    );
                }
                Some(entry) if entry.owner == owner => {
                    // Sequential writes inside a single operation fold cleanly
                    // without dropping preceding `Set` or `Delete` mutations.
                    match (&mut entry.delta.operation, &delta.operation) {
                        (StateOperation::Append(existing), StateOperation::Append(more)) => {
                            existing.extend(more.iter().cloned());
                        }
                        (StateOperation::CounterAdd(a), StateOperation::CounterAdd(b)) => {
                            *a = a.checked_add(*b).ok_or_else(|| {
                                LoomError::state_conflict(format!(
                                    "counter overflow on state key `{}`",
                                    delta.key
                                ))
                            })?;
                        }
                        (
                            StateOperation::Set(Value::Array(existing)),
                            StateOperation::Append(more),
                        ) => {
                            existing.extend(more.iter().cloned());
                        }
                        (StateOperation::Set(_), StateOperation::Append(_)) => {
                            return Err(LoomError::state_conflict(format!(
                                "cannot append to non-array state key `{}`",
                                delta.key
                            )));
                        }
                        (
                            StateOperation::Set(Value::Number(num)),
                            StateOperation::CounterAdd(add),
                        ) => {
                            let current = num.as_i64().ok_or_else(|| {
                                LoomError::state_conflict(format!(
                                    "cannot add counter to non-i64 state key `{}`",
                                    delta.key
                                ))
                            })?;
                            let next = current.checked_add(*add).ok_or_else(|| {
                                LoomError::state_conflict(format!(
                                    "counter overflow on state key `{}`",
                                    delta.key
                                ))
                            })?;
                            entry.delta.operation = StateOperation::Set(Value::from(next));
                        }
                        (StateOperation::Set(_), StateOperation::CounterAdd(_)) => {
                            return Err(LoomError::state_conflict(format!(
                                "cannot add counter to non-numeric state key `{}`",
                                delta.key
                            )));
                        }
                        (StateOperation::Delete, StateOperation::Append(items)) => {
                            entry.delta.operation =
                                StateOperation::Set(Value::Array(items.clone()));
                        }
                        (StateOperation::Delete, StateOperation::CounterAdd(add)) => {
                            entry.delta.operation = StateOperation::Set(Value::from(*add));
                        }
                        (StateOperation::Append(_), StateOperation::CounterAdd(_))
                        | (StateOperation::CounterAdd(_), StateOperation::Append(_)) => {
                            return Err(LoomError::state_conflict(format!(
                                "incompatible state operations on key `{}`",
                                delta.key
                            )));
                        }
                        (_, StateOperation::Set(value)) => {
                            entry.delta.operation = StateOperation::Set(value.clone());
                        }
                        (_, StateOperation::Delete) => {
                            entry.delta.operation = StateOperation::Delete;
                        }
                    }
                }
                Some(entry) => match (&mut entry.delta.operation, &delta.operation) {
                    (StateOperation::Append(existing), StateOperation::Append(more)) => {
                        existing.extend(more.iter().cloned());
                    }
                    (StateOperation::CounterAdd(a), StateOperation::CounterAdd(b)) => {
                        *a = a.checked_add(*b).ok_or_else(|| {
                            LoomError::state_conflict(format!(
                                "counter overflow on state key `{}`",
                                delta.key
                            ))
                        })?;
                    }
                    _ => {
                        return Err(LoomError::state_conflict(format!(
                            "concurrent state conflict on key `{}`",
                            delta.key
                        )));
                    }
                },
            }
        }
    }

    if !suspensions.is_empty() {
        end_invocation = false;
    }

    Ok(MergedBatchEffects {
        state: merged_keys.into_values().map(|e| e.delta).collect(),
        artifacts,
        end_invocation,
        suspensions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspension_header_flattens_wire_json_and_roundtrips_all_variants() {
        let mut header = SuspensionHeader::new("ix-1", "call-1", "op-1", 2);
        header.remaining_timeout_ms = Some(15_000);
        header.argument_digest = Some("sha256:deadbeef".to_string());
        header.extension_id = Some("ext-a".to_string());
        header.extension_generation = Some(4);
        header.checkpoint = Some(serde_json::json!({"step": 1}));

        let variants = vec![
            (
                "confirmation_required",
                SuspensionRequest::ConfirmationRequired {
                    header: header.clone(),
                    tool_name: "deploy".to_string(),
                    reason: "needs review".to_string(),
                    suggestions: vec!["once".to_string()],
                    scope_options: vec!["session".to_string()],
                },
            ),
            (
                "credential_required",
                SuspensionRequest::CredentialRequired {
                    header: header.clone(),
                    audience: "https://api.example".to_string(),
                    scopes: vec!["read".to_string()],
                    reason: "auth".to_string(),
                },
            ),
            (
                "user_input",
                SuspensionRequest::UserInput {
                    header: header.clone(),
                    prompt: "Continue?".to_string(),
                    options: vec!["yes".to_string()],
                },
            ),
        ];

        for (tag, req) in variants {
            let wire = serde_json::to_value(&req).unwrap();
            assert_eq!(wire["type"], tag);
            assert!(wire.get("header").is_none(), "header must stay flattened");
            assert_eq!(wire["interaction_id"], "ix-1");
            assert_eq!(wire["tool_call_id"], "call-1");
            assert_eq!(wire["operation_id"], "op-1");
            assert_eq!(wire["attempt"], 2);
            assert_eq!(wire["remaining_timeout_ms"], 15_000);
            assert_eq!(wire["argument_digest"], "sha256:deadbeef");
            assert_eq!(wire["extension_id"], "ext-a");
            assert_eq!(wire["extension_generation"], 4);
            assert_eq!(wire["checkpoint"], serde_json::json!({"step": 1}));

            let decoded: SuspensionRequest = serde_json::from_value(wire).unwrap();
            assert_eq!(decoded, req);
            assert_eq!(decoded.header(), &header);
            assert_eq!(decoded.remaining_timeout_ms(), Some(15_000));
            assert_eq!(decoded.argument_digest(), Some("sha256:deadbeef"));
        }

        // Legacy redacted ConfirmationRequired JSON without `argument_digest`
        // deserializes cleanly with `None` instead of failing to parse.
        let redacted = serde_json::json!({
            "type": "confirmation_required",
            "interaction_id": "ix-redacted",
            "tool_call_id": "call-r",
            "operation_id": "op-r",
            "attempt": 1,
            "tool_name": "deploy",
            "reason": "[redacted]"
        });
        let decoded: SuspensionRequest = serde_json::from_value(redacted).unwrap();
        assert_eq!(decoded.argument_digest(), None);
        assert_eq!(decoded.remaining_timeout_ms(), None);
    }
}
