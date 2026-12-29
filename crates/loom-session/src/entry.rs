use loom_core::{
    ArtifactRef, CommitSeq, ContentBlock, ExecutionRef, ExecutionTrigger, FailureRecord,
    InteractionResolution, LoomError, Message, MessageProvenance, OperationIntentRecord,
    OperationOutcomeRecord, PendingInteraction, PromptSection, Role, SuspensionRequest, Usage,
};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::commit::{BranchId, CommitRecord, InvocationEndStatus};

pub type EntryId = String;

/// Schema version written by this build. Legacy entries lacking `v` are v1.
pub const CURRENT_SCHEMA_VERSION: u32 = 2;

fn default_schema_version() -> u32 {
    1
}

/// Source attribution for durable [`EntryKind::Usage`] entries.
///
/// Only [`UsageOrigin::Main`] entries describe the active prompt context window
/// and participate in cache-miss tracking. All origins contribute to lifetime
/// [`crate::usage_totals`] spend accounting.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UsageOrigin {
    #[default]
    Main,
    Auxiliary {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job_id: Option<String>,
    },
}

impl UsageOrigin {
    pub fn is_main(&self) -> bool {
        matches!(self, Self::Main)
    }
}

/// Kind of parent-visible notification recorded for a subagent child session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentNotificationKind {
    Completed,
    Failed,
    Stopped,
    Message,
}

impl SubagentNotificationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Message => "message",
        }
    }
}

/// Whether an admitted extension input is shown to the user or only to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionInputVisibility {
    #[default]
    User,
    ModelOnly,
}

/// Which projections an extension content entry is visible to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionContentVisibility {
    ModelOnly,
    UserOnly,
    #[default]
    Both,
}

/// Severity of an extension state status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionStateLevel {
    Info,
    Warning,
    Error,
    Success,
}

impl ExtensionStateLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Success => "success",
        }
    }
}

/// Optional user-visible status attached to an extension state entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionStateStatus {
    pub text: String,
    pub level: ExtensionStateLevel,
}

// JSONL wire enum keeps flat variants matching the log shape; boxing a variant
// would change the serde/public shape for callers.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntryKind {
    Message {
        message: Message,
    },
    ModelChange {
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    /// Branch-scoped active permission mode change.
    PermissionMode {
        mode: String,
    },
    Compaction {
        summary: String,
        /// Last entry (inclusive, ancestor on the path) replaced by this summary.
        /// v1 semantics: keep entries strictly after this boundary.
        replaces_up_to: EntryId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<usize>,
        /// v2 semantics: keep entries at-or-after this entry (inclusive).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_kept_entry_id: Option<EntryId>,
    },
    Custom {
        #[serde(default)]
        data: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
    },
    /// Declarative custom message emitted at a turn/settle boundary.
    CustomMessage {
        custom_type: String,
        content: serde_json::Value,
        #[serde(default)]
        display: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<serde_json::Value>,
    },
    BranchSummary {
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_leaf: Option<EntryId>,
    },
    Usage {
        usage: Usage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "UsageOrigin::is_main")]
        origin: UsageOrigin,
    },
    PromptSnapshot {
        prompt: String,
        #[serde(default)]
        sections: Vec<PromptSection>,
        #[serde(default)]
        tools: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changed_sections: Option<Vec<String>>,
        #[serde(default)]
        tools_changed: bool,
    },
    PendingInteraction {
        interaction: PendingInteraction,
    },
    InteractionResolved {
        interaction_id: String,
        resolution: InteractionResolution,
    },
    /// Synthetic notification injected into the parent transcript when a
    /// subagent child session reports a result.
    SubagentNotification {
        child_session_id: String,
        kind: SubagentNotificationKind,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        definition: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_use_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
    /// Host-admitted input from an extension, projected into the model-visible
    /// transcript with provenance and idempotency metadata.
    ExtensionInput {
        extension: String,
        source: String,
        trigger: String,
        #[serde(default)]
        visibility: ExtensionInputVisibility,
        idempotency_key: String,
        message: Message,
    },
    /// Replayable extension state folded along the active branch path.
    ExtensionState {
        extension: String,
        key: String,
        value: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ExtensionStateStatus>,
    },
    /// Branch-scoped session metadata. `value: null` is an unset/removal
    /// tombstone for `(namespace, key)`; host metadata never projects into a
    /// model or client transcript.
    SessionMetadata {
        namespace: String,
        key: String,
        value: serde_json::Value,
    },
    /// Extension-authored content projected as a synthetic user-role message
    /// according to `visibility` and stamped with explicit provenance.
    ExtensionContent {
        extension: String,
        custom_type: String,
        visibility: ExtensionContentVisibility,
        provenance: MessageProvenance,
        content: Vec<ContentBlock>,
    },
    /// Durable invocation start record stamped with execution lineage.
    InvocationStarted {
        execution: ExecutionRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_invocation_id: Option<String>,
        root_invocation_id: String,
        trigger: ExecutionTrigger,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_request_id: Option<String>,
    },
    /// Durable invocation terminal/interrupted record.
    InvocationEnded {
        execution: ExecutionRef,
        status: InvocationEndStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<FailureRecord>,
    },
    /// Write-ahead logical operation intent committed before execution.
    OperationIntent {
        intent: OperationIntentRecord,
    },
    /// Terminal or interrupted outcome of a logical operation.
    OperationOutcome {
        outcome: OperationOutcomeRecord,
    },
    /// Durable suspension request bound to an operation and interaction id.
    SuspensionRecord {
        execution: ExecutionRef,
        request: SuspensionRequest,
    },
    /// Resolution of a durable suspension with optional external grant reference.
    SuspensionResolved {
        execution: ExecutionRef,
        interaction_id: String,
        resolution: InteractionResolution,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_ref: Option<String>,
    },
    /// Branch-scoped durable execution state deltas tied to monotonic `CommitSeq`.
    StateDelta {
        execution: ExecutionRef,
        branch_id: BranchId,
        expected_revision: CommitSeq,
        resulting_revision: CommitSeq,
        deltas: Vec<loom_core::StateDelta>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committed_at_ms: Option<u64>,
    },
    /// Explicit branch creation and fork provenance record.
    BranchCreated {
        branch_id: BranchId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_branch_id: Option<BranchId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_entry_id: Option<EntryId>,
    },
    /// Explicit branch head movement record.
    BranchHead {
        branch_id: BranchId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<EntryId>,
    },
    /// Bounded model-visible notification emitted by a background task.
    TaskNotification {
        task_id: String,
        kind: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact_ref: Option<ArtifactRef>,
    },
    /// Durable Tier 4 security erasure audit record.
    SecurityErasure {
        reason: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        erased_entry_ids: Vec<EntryId>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        erased_blob_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        erased_at_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: EntryId,
    #[serde(rename = "parentId", default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<EntryId>,
    /// Schema version; always serialized as `v` so every line self-describes.
    #[serde(rename = "v", default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(flatten)]
    pub kind: EntryKind,
}

impl SessionEntry {
    pub fn new(id: impl Into<EntryId>, parent_id: Option<EntryId>, kind: EntryKind) -> Self {
        Self {
            id: id.into(),
            parent_id,
            schema_version: CURRENT_SCHEMA_VERSION,
            kind,
        }
    }

    /// Compact single-line JSON representation (no trailing newline).
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).expect("session entry is always serializable")
    }
}

fn system_message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Upgrade an entry to the current schema in memory.
///
/// Legacy v1 system prompts were stored as `Role::System` messages; v2 keeps
/// the system prompt request-time and records only change-driven snapshots.
/// Only a root System entry (no parent) becomes a legacy `PromptSnapshot`:
/// mid-transcript System reminders must stay visible to the model and must not
/// masquerade as the session's latest system prompt, so they are preserved as
/// user-role reminder messages. Entries from a newer schema are rejected rather
/// than silently reinterpreted.
pub fn migrate_entry(mut entry: SessionEntry) -> Result<SessionEntry, LoomError> {
    if entry.schema_version > CURRENT_SCHEMA_VERSION {
        return Err(LoomError::session(format!(
            "unsupported session schema version: {} (newest supported: {CURRENT_SCHEMA_VERSION})",
            entry.schema_version
        )));
    }
    if entry.schema_version == CURRENT_SCHEMA_VERSION {
        return Ok(entry);
    }
    if let EntryKind::Message { message } = &entry.kind
        && message.role == Role::System
    {
        let prompt = system_message_text(message);
        if entry.parent_id.is_none() {
            entry.kind = EntryKind::PromptSnapshot {
                sections: vec![PromptSection::new(
                    "legacy-system",
                    "System",
                    prompt.clone(),
                )],
                prompt,
                tools: Vec::new(),
                changed_sections: None,
                tools_changed: false,
            };
        } else {
            entry.kind = EntryKind::Message {
                message: Message::user(format!("[legacy system]\n{prompt}")),
            };
        }
    }
    entry.schema_version = CURRENT_SCHEMA_VERSION;
    Ok(entry)
}

#[derive(Debug, Clone, PartialEq)]
pub struct LeafRecord {
    pub leaf_id: EntryId,
}

impl LeafRecord {
    pub fn new(leaf_id: impl Into<EntryId>) -> Self {
        Self {
            leaf_id: leaf_id.into(),
        }
    }

    /// Compact single-line JSON representation (no trailing newline).
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).expect("leaf record is always serializable")
    }
}

impl Serialize for LeafRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("LeafRecord", 2)?;
        state.serialize_field("type", "leaf")?;
        state.serialize_field("leafId", &self.leaf_id)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for LeafRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawLeafRecord {
            #[serde(rename = "type")]
            kind: String,
            #[serde(rename = "leafId")]
            leaf_id: EntryId,
        }

        let raw = RawLeafRecord::deserialize(deserializer)?;
        if raw.kind != "leaf" {
            return Err(serde::de::Error::custom(format!(
                "expected record type `leaf`, got `{}`",
                raw.kind
            )));
        }
        Ok(Self {
            leaf_id: raw.leaf_id,
        })
    }
}

// Public parser result shape; boxing variants would change call sites.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedLine {
    Entry(SessionEntry),
    Leaf(LeafRecord),
    Commit(CommitRecord),
}

fn parse_trimmed_line(line: &str) -> Result<ParsedLine, String> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|err| err.to_string())?;
    let type_name = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "missing or non-string `type` field".to_string())?;
    match type_name {
        "leaf" => serde_json::from_value::<LeafRecord>(value)
            .map(ParsedLine::Leaf)
            .map_err(|err| err.to_string()),
        "commit" => {
            let record: CommitRecord =
                serde_json::from_value(value).map_err(|err| err.to_string())?;
            if record.schema_version > CURRENT_SCHEMA_VERSION {
                return Err(format!(
                    "unsupported session schema version: {} (newest supported: {CURRENT_SCHEMA_VERSION})",
                    record.schema_version
                ));
            }
            Ok(ParsedLine::Commit(record))
        }
        _ => {
            let entry: SessionEntry =
                serde_json::from_value(value).map_err(|err| err.to_string())?;
            let entry = migrate_entry(entry).map_err(|err| err.to_string())?;
            Ok(ParsedLine::Entry(entry))
        }
    }
}

/// Parse one JSONL record line. Entries are migrated to the current schema.
pub fn parse_entry_line(line: &str) -> Result<ParsedLine, LoomError> {
    parse_trimmed_line(line)
        .map_err(|detail| LoomError::session(format!("invalid session record: {detail}")))
}

/// Parse one JSONL record line, tagging errors with the 1-based line number.
/// Entries are migrated to the current schema.
pub fn parse_entry_line_at(line: &str, line_number: usize) -> Result<ParsedLine, LoomError> {
    parse_trimmed_line(line).map_err(|detail| {
        LoomError::session(format!(
            "invalid session record at line {line_number}: {detail}"
        ))
    })
}
