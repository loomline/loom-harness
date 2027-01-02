//! Tier 4 security erasure: durable in-place redaction of targeted session
//! entries with explicit audit records and commit hash maintenance.

use std::collections::{HashMap, HashSet};

use loom_core::{
    ContentBlock, ErrorKind, InteractionKind, InteractionResolution, LoomError, Message,
    PendingInteraction, ReplaySafety, Role, SuspensionRequest, ToolResult,
};
use serde_json::{Value, json};

use crate::commit::{CommitRecord, compute_commit_payload_hash};
use crate::entry::{EntryId, EntryKind, SessionEntry};

/// Placeholder replacing content purged by Tier 4 security erasure.
pub const REDACTED_CONTENT_PLACEHOLDER: &str = "[redacted: security erasure]";

/// Request to durably redact targeted entries in a session log and record an
/// explicit [`EntryKind::SecurityErasure`] audit entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryErasureRequest {
    pub reason: String,
    pub entry_ids: Vec<EntryId>,
    pub blob_ids: Vec<String>,
    pub erased_at_ms: Option<u64>,
}

impl EntryErasureRequest {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            entry_ids: Vec::new(),
            blob_ids: Vec::new(),
            erased_at_ms: None,
        }
    }

    pub fn with_entry_ids(mut self, entry_ids: Vec<EntryId>) -> Self {
        self.entry_ids = entry_ids;
        self
    }

    pub fn with_blob_ids(mut self, blob_ids: Vec<String>) -> Self {
        self.blob_ids = blob_ids;
        self
    }

    pub fn with_erased_at_ms(mut self, erased_at_ms: Option<u64>) -> Self {
        self.erased_at_ms = erased_at_ms;
        self
    }
}

/// Result returned by [`crate::SessionStore::erase_entries`].
#[derive(Debug, Clone, PartialEq)]
pub struct EntryErasureResult {
    pub audit_entry: SessionEntry,
    pub erased_entry_ids: Vec<EntryId>,
    pub erased_blob_ids: Vec<String>,
}

/// Validated, deduplicated erasure inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedErasureRequest {
    pub reason: String,
    pub entry_ids: Vec<EntryId>,
    pub blob_ids: Vec<String>,
    pub erased_at_ms: Option<u64>,
}

/// Validate an [`EntryErasureRequest`] fail-closed before touching storage.
pub fn validate_erasure_request(
    request: &EntryErasureRequest,
) -> Result<ValidatedErasureRequest, LoomError> {
    let reason = request.reason.trim();
    if reason.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "security erasure reason must not be empty",
        ));
    }

    let mut entry_ids = Vec::with_capacity(request.entry_ids.len());
    let mut seen_entries = HashSet::new();
    for raw in &request.entry_ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("invalid entry id for security erasure: {raw:?}"),
            ));
        }
        if seen_entries.insert(trimmed.to_string()) {
            entry_ids.push(trimmed.to_string());
        }
    }

    let mut blob_ids = Vec::with_capacity(request.blob_ids.len());
    let mut seen_blobs = HashSet::new();
    for raw in &request.blob_ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("invalid blob id for security erasure: {raw:?}"),
            ));
        }
        let normalized = trimmed.to_ascii_lowercase();
        if seen_blobs.insert(normalized.clone()) {
            blob_ids.push(normalized);
        }
    }

    if entry_ids.is_empty() && blob_ids.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "security erasure requires at least one target entry or blob",
        ));
    }

    Ok(ValidatedErasureRequest {
        reason: reason.to_string(),
        entry_ids,
        blob_ids,
        erased_at_ms: request.erased_at_ms,
    })
}

/// Verify that every targeted entry ID exists in `entries` and is not a
/// `SecurityErasure` audit record.
pub fn validate_erasure_targets(
    entries: &[SessionEntry],
    target_entry_ids: &[EntryId],
) -> Result<(), LoomError> {
    if target_entry_ids.is_empty() {
        return Ok(());
    }
    let by_id: HashMap<&str, &SessionEntry> = entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    for target_id in target_entry_ids {
        let Some(entry) = by_id.get(target_id.as_str()) else {
            return Err(LoomError::new(
                ErrorKind::NotFound,
                format!("session entry not found: {target_id}"),
            ));
        };
        if matches!(entry.kind, EntryKind::SecurityErasure { .. }) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("cannot erase security erasure audit entry: {target_id}"),
            ));
        }
    }
    Ok(())
}

fn collect_related_call_ids(blocks: &[ContentBlock], out: &mut HashSet<String>) {
    for block in blocks {
        match block {
            ContentBlock::ToolCall { id, .. } => {
                if !id.is_empty() {
                    out.insert(id.clone());
                }
            }
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } => {
                if !tool_call_id.is_empty() {
                    out.insert(tool_call_id.clone());
                }
                collect_related_call_ids(content, out);
            }
            _ => {}
        }
    }
}

fn redact_tool_result_block(block: ContentBlock) -> ContentBlock {
    match block {
        ContentBlock::ToolResult {
            tool_call_id,
            tool_name,
            is_error,
            synthetic,
            ..
        } => ContentBlock::ToolResult {
            tool_call_id,
            tool_name,
            content: vec![ContentBlock::text(REDACTED_CONTENT_PLACEHOLDER)],
            is_error,
            synthetic,
            failure: None,
        },
        other => other,
    }
}

fn redact_message(mut message: Message) -> Message {
    let original_blocks = std::mem::take(&mut message.content);
    let mut redacted = Vec::new();
    let mut emitted_placeholder = false;

    match message.role {
        Role::Tool => {
            for block in original_blocks {
                if matches!(block, ContentBlock::ToolResult { .. }) {
                    redacted.push(redact_tool_result_block(block));
                }
            }
        }
        Role::Assistant => {
            for block in original_blocks {
                match block {
                    ContentBlock::ToolCall { id, name, .. } => {
                        redacted.push(ContentBlock::ToolCall {
                            id,
                            name,
                            arguments: json!({}),
                            arguments_error: None,
                        });
                    }
                    ContentBlock::ToolResult { .. } => {
                        redacted.push(redact_tool_result_block(block));
                    }
                    _ => {
                        if !emitted_placeholder {
                            redacted.push(ContentBlock::text(REDACTED_CONTENT_PLACEHOLDER));
                            emitted_placeholder = true;
                        }
                    }
                }
            }
        }
        Role::User | Role::System => {
            for block in original_blocks {
                if matches!(block, ContentBlock::ToolResult { .. }) {
                    redacted.push(redact_tool_result_block(block));
                } else if !emitted_placeholder {
                    redacted.push(ContentBlock::text(REDACTED_CONTENT_PLACEHOLDER));
                    emitted_placeholder = true;
                }
            }
            if redacted.is_empty() {
                redacted.push(ContentBlock::text(REDACTED_CONTENT_PLACEHOLDER));
            }
        }
    }

    message.content = redacted;
    message.provenance = None;
    message
}

fn redact_tool_result_struct(result: ToolResult) -> ToolResult {
    ToolResult {
        content: vec![ContentBlock::text(REDACTED_CONTENT_PLACEHOLDER)],
        is_error: result.is_error,
        synthetic: result.synthetic,
        error: None,
        failure: None,
        structured_output: None,
    }
}

fn redact_pending_interaction(mut interaction: PendingInteraction) -> PendingInteraction {
    interaction.kind = match interaction.kind {
        InteractionKind::ToolApproval {
            call_id,
            tool_name,
            annotations,
            ..
        } => InteractionKind::ToolApproval {
            call_id,
            tool_name,
            arguments: json!({}),
            reason: None,
            annotations,
        },
        InteractionKind::UserInput { .. } => InteractionKind::UserInput {
            prompt: REDACTED_CONTENT_PLACEHOLDER.to_string(),
            options: Vec::new(),
            option_descriptions: Vec::new(),
            multi_select: false,
            questions: Vec::new(),
        },
    };
    interaction.source_label = None;
    interaction.reason = None;
    interaction.suggestions.clear();
    interaction.scope_options.clear();
    interaction.argument_digest = None;
    interaction
}

fn redact_interaction_resolution(resolution: InteractionResolution) -> InteractionResolution {
    match resolution {
        InteractionResolution::Approved { .. } => {
            InteractionResolution::Approved { grant_scope: None }
        }
        InteractionResolution::ApprovedAlways => InteractionResolution::ApprovedAlways,
        InteractionResolution::Denied { reason } => InteractionResolution::Denied {
            reason: reason.map(|_| REDACTED_CONTENT_PLACEHOLDER.to_string()),
        },
        InteractionResolution::Answered { .. } => InteractionResolution::Answered {
            answer: REDACTED_CONTENT_PLACEHOLDER.to_string(),
        },
    }
}

fn redact_suspension_request(mut request: SuspensionRequest) -> SuspensionRequest {
    {
        let header = request.header_mut();
        header.argument_digest = None;
        header.checkpoint = None;
    }
    match request {
        SuspensionRequest::ConfirmationRequired {
            header, tool_name, ..
        } => SuspensionRequest::ConfirmationRequired {
            header,
            tool_name,
            reason: REDACTED_CONTENT_PLACEHOLDER.to_string(),
            suggestions: Vec::new(),
            scope_options: Vec::new(),
        },
        SuspensionRequest::CredentialRequired { header, .. } => {
            SuspensionRequest::CredentialRequired {
                header,
                audience: REDACTED_CONTENT_PLACEHOLDER.to_string(),
                scopes: Vec::new(),
                reason: REDACTED_CONTENT_PLACEHOLDER.to_string(),
            }
        }
        SuspensionRequest::UserInput { header, .. } => SuspensionRequest::UserInput {
            header,
            prompt: REDACTED_CONTENT_PLACEHOLDER.to_string(),
            options: Vec::new(),
        },
    }
}

fn redact_entry_kind(kind: EntryKind) -> EntryKind {
    match kind {
        EntryKind::Message { message } => EntryKind::Message {
            message: redact_message(message),
        },
        EntryKind::Compaction {
            replaces_up_to,
            tokens_before,
            first_kept_entry_id,
            ..
        } => EntryKind::Compaction {
            summary: REDACTED_CONTENT_PLACEHOLDER.to_string(),
            replaces_up_to,
            tokens_before,
            first_kept_entry_id,
        },
        EntryKind::BranchSummary { from_leaf, .. } => EntryKind::BranchSummary {
            summary: REDACTED_CONTENT_PLACEHOLDER.to_string(),
            from_leaf,
        },
        EntryKind::SubagentNotification {
            child_session_id,
            kind,
            definition,
            tool_use_id,
            usage,
            ..
        } => EntryKind::SubagentNotification {
            child_session_id,
            kind,
            text: REDACTED_CONTENT_PLACEHOLDER.to_string(),
            definition,
            tool_use_id,
            usage,
        },
        EntryKind::TaskNotification { task_id, kind, .. } => EntryKind::TaskNotification {
            task_id,
            kind,
            text: REDACTED_CONTENT_PLACEHOLDER.to_string(),
            summary: None,
            artifact_ref: None,
        },
        EntryKind::ExtensionInput {
            extension,
            source,
            trigger,
            visibility,
            idempotency_key,
            message,
        } => EntryKind::ExtensionInput {
            extension,
            source,
            trigger,
            visibility,
            idempotency_key,
            message: redact_message(message),
        },
        EntryKind::ExtensionContent {
            extension,
            custom_type,
            visibility,
            provenance,
            ..
        } => EntryKind::ExtensionContent {
            extension,
            custom_type,
            visibility,
            provenance,
            content: vec![ContentBlock::text(REDACTED_CONTENT_PLACEHOLDER)],
        },
        EntryKind::CustomMessage {
            custom_type,
            display,
            ..
        } => EntryKind::CustomMessage {
            custom_type,
            content: Value::String(REDACTED_CONTENT_PLACEHOLDER.to_string()),
            display,
            details: None,
        },
        EntryKind::Custom { namespace, .. } => EntryKind::Custom {
            data: Value::String(REDACTED_CONTENT_PLACEHOLDER.to_string()),
            namespace,
        },
        EntryKind::SessionMetadata { namespace, key, .. } => EntryKind::SessionMetadata {
            namespace,
            key,
            value: Value::Null,
        },
        EntryKind::PromptSnapshot {
            tools,
            changed_sections,
            tools_changed,
            ..
        } => EntryKind::PromptSnapshot {
            prompt: REDACTED_CONTENT_PLACEHOLDER.to_string(),
            sections: Vec::new(),
            tools,
            changed_sections,
            tools_changed,
        },
        EntryKind::PendingInteraction { interaction } => EntryKind::PendingInteraction {
            interaction: redact_pending_interaction(interaction),
        },
        EntryKind::InteractionResolved {
            interaction_id,
            resolution,
        } => EntryKind::InteractionResolved {
            interaction_id,
            resolution: redact_interaction_resolution(resolution),
        },
        EntryKind::SuspensionRecord { execution, request } => EntryKind::SuspensionRecord {
            execution,
            request: redact_suspension_request(request),
        },
        EntryKind::SuspensionResolved {
            execution,
            interaction_id,
            resolution,
            ..
        } => EntryKind::SuspensionResolved {
            execution,
            interaction_id,
            resolution: redact_interaction_resolution(resolution),
            grant_ref: None,
        },
        EntryKind::InvocationStarted {
            execution,
            parent_invocation_id,
            root_invocation_id,
            trigger,
            ..
        } => EntryKind::InvocationStarted {
            execution,
            parent_invocation_id,
            root_invocation_id,
            trigger,
            client_request_id: None,
        },
        EntryKind::InvocationEnded {
            execution, status, ..
        } => EntryKind::InvocationEnded {
            execution,
            status,
            error: None,
        },
        EntryKind::OperationIntent { mut intent } => {
            intent.arguments = None;
            intent.argument_digest.clear();
            intent.replay_safety = ReplaySafety::NotReplaySafe;
            EntryKind::OperationIntent { intent }
        }
        EntryKind::OperationOutcome { mut outcome } => {
            outcome.result = outcome.result.map(redact_tool_result_struct);
            outcome.artifacts.clear();
            outcome.suspension = None;
            EntryKind::OperationOutcome { outcome }
        }
        EntryKind::ExtensionState { extension, key, .. } => EntryKind::ExtensionState {
            extension,
            key,
            value: Value::Null,
            status: None,
        },
        EntryKind::StateDelta {
            execution,
            branch_id,
            expected_revision,
            resulting_revision,
            committed_at_ms,
            ..
        } => EntryKind::StateDelta {
            execution,
            branch_id,
            expected_revision,
            resulting_revision,
            deltas: Vec::new(),
            committed_at_ms,
        },
        EntryKind::BranchCreated {
            branch_id,
            base_branch_id,
            base_entry_id,
        } => EntryKind::BranchCreated {
            branch_id,
            base_branch_id,
            base_entry_id,
        },
        EntryKind::BranchHead { branch_id, head } => EntryKind::BranchHead { branch_id, head },
        EntryKind::ModelChange { .. }
        | EntryKind::PermissionMode { .. }
        | EntryKind::Usage { .. }
        | EntryKind::SecurityErasure { .. } => EntryKind::Custom {
            namespace: Some("security_erasure".to_string()),
            data: json!({ "redacted": true }),
        },
    }
}

/// Redact every targeted entry in `entries` in place (plus companion
/// `OperationOutcome`, `PendingInteraction`, and `SuspensionRecord` duplicates
/// of redacted tool calls / erased blobs) and refresh `payload_hash` on every
/// affected [`CommitRecord`].
pub fn apply_erasure_in_memory(
    entries: &mut [SessionEntry],
    commits: &mut [CommitRecord],
    target_entry_ids: &[EntryId],
    erased_blob_ids: &[String],
) -> Result<(), LoomError> {
    validate_erasure_targets(entries, target_entry_ids)?;

    let mut index_by_id: HashMap<String, usize> = HashMap::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        index_by_id.insert(entry.id.clone(), idx);
    }

    let mut related_call_ids: HashSet<String> = HashSet::new();
    let mut related_invocation_ids: HashSet<String> = HashSet::new();
    let mut related_interaction_ids: HashSet<String> = HashSet::new();
    let target_id_set: HashSet<&str> = target_entry_ids.iter().map(String::as_str).collect();
    for target_id in target_entry_ids {
        let idx = index_by_id[target_id];
        match &entries[idx].kind {
            EntryKind::Message { message } | EntryKind::ExtensionInput { message, .. } => {
                collect_related_call_ids(&message.content, &mut related_call_ids);
            }
            EntryKind::OperationIntent { intent } => {
                if !intent.tool_call_id.is_empty() {
                    related_call_ids.insert(intent.tool_call_id.clone());
                }
                if !intent.execution.invocation_id.is_empty() {
                    related_invocation_ids.insert(intent.execution.invocation_id.clone());
                }
            }
            EntryKind::OperationOutcome { outcome } => {
                if !outcome.tool_call_id.is_empty() {
                    related_call_ids.insert(outcome.tool_call_id.clone());
                }
                if !outcome.execution.invocation_id.is_empty() {
                    related_invocation_ids.insert(outcome.execution.invocation_id.clone());
                }
            }
            EntryKind::SuspensionRecord { execution, request } => {
                if !request.tool_call_id().is_empty() {
                    related_call_ids.insert(request.tool_call_id().to_string());
                }
                if !request.header().interaction_id.is_empty() {
                    related_interaction_ids.insert(request.header().interaction_id.clone());
                }
                if !execution.invocation_id.is_empty() {
                    related_invocation_ids.insert(execution.invocation_id.clone());
                }
            }
            EntryKind::SuspensionResolved {
                execution,
                interaction_id,
                ..
            } => {
                if !interaction_id.is_empty() {
                    related_interaction_ids.insert(interaction_id.clone());
                }
                if !execution.invocation_id.is_empty() {
                    related_invocation_ids.insert(execution.invocation_id.clone());
                }
            }
            EntryKind::InvocationStarted { execution, .. }
            | EntryKind::InvocationEnded { execution, .. }
            | EntryKind::StateDelta { execution, .. } => {
                if !execution.invocation_id.is_empty() {
                    related_invocation_ids.insert(execution.invocation_id.clone());
                }
            }
            EntryKind::PendingInteraction { interaction } => {
                if !interaction.id.is_empty() {
                    related_interaction_ids.insert(interaction.id.clone());
                }
                if let InteractionKind::ToolApproval { call_id, .. } = &interaction.kind
                    && !call_id.is_empty()
                {
                    related_call_ids.insert(call_id.clone());
                }
            }
            EntryKind::InteractionResolved { interaction_id, .. } if !interaction_id.is_empty() => {
                related_interaction_ids.insert(interaction_id.clone());
            }
            _ => {}
        }
        let old_kind = std::mem::replace(
            &mut entries[idx].kind,
            EntryKind::Custom {
                data: Value::Null,
                namespace: None,
            },
        );
        entries[idx].kind = redact_entry_kind(old_kind);
    }

    // Any erased entry lying on the parent chain between an invocation's
    // `InvocationStarted` and `InvocationEnded` (such as a `Message` from that
    // turn) also scrubs `InvocationEnded.error`.
    for entry in entries.iter() {
        let EntryKind::InvocationEnded {
            execution,
            error: Some(_),
            ..
        } = &entry.kind
        else {
            continue;
        };
        if related_invocation_ids.contains(&execution.invocation_id) {
            continue;
        }
        let mut cursor = entry.parent_id.as_deref();
        let mut visited: HashSet<&str> = HashSet::new();
        visited.insert(entry.id.as_str());
        let mut span_hit = false;
        let mut found_start = false;
        while let Some(parent_id) = cursor {
            if !visited.insert(parent_id) {
                break;
            }
            let Some(&parent_idx) = index_by_id.get(parent_id) else {
                break;
            };
            if target_id_set.contains(parent_id) {
                span_hit = true;
            }
            if let EntryKind::InvocationStarted {
                execution: start_exec,
                ..
            } = &entries[parent_idx].kind
                && start_exec.invocation_id == execution.invocation_id
            {
                found_start = true;
                break;
            }
            cursor = entries[parent_idx].parent_id.as_deref();
        }
        if found_start && span_hit {
            related_invocation_ids.insert(execution.invocation_id.clone());
        }
    }

    // Collect interaction IDs from companion `PendingInteraction` and
    // `SuspensionRecord` entries linked via `related_call_ids` before
    // redacting `InteractionResolved` / `SuspensionResolved` regardless of order.
    if !related_call_ids.is_empty() {
        for entry in entries.iter() {
            match &entry.kind {
                EntryKind::PendingInteraction { interaction } => {
                    if matches!(
                        &interaction.kind,
                        InteractionKind::ToolApproval { call_id, .. }
                            if related_call_ids.contains(call_id)
                    ) && !interaction.id.is_empty()
                    {
                        related_interaction_ids.insert(interaction.id.clone());
                    }
                }
                EntryKind::SuspensionRecord { request, .. }
                    if related_call_ids.contains(request.tool_call_id())
                        && !request.header().interaction_id.is_empty() =>
                {
                    related_interaction_ids.insert(request.header().interaction_id.clone());
                }
                _ => {}
            }
        }
    }

    let erased_blobs: HashSet<String> = erased_blob_ids
        .iter()
        .map(|id| id.to_ascii_lowercase())
        .collect();
    if !related_call_ids.is_empty()
        || !related_invocation_ids.is_empty()
        || !related_interaction_ids.is_empty()
        || !erased_blobs.is_empty()
    {
        for entry in entries.iter_mut() {
            match &mut entry.kind {
                EntryKind::InvocationEnded {
                    execution, error, ..
                } if related_invocation_ids.contains(&execution.invocation_id) => {
                    *error = None;
                }
                EntryKind::OperationIntent { intent }
                    if related_call_ids.contains(&intent.tool_call_id) =>
                {
                    intent.arguments = None;
                    intent.argument_digest.clear();
                    intent.replay_safety = ReplaySafety::NotReplaySafe;
                }
                EntryKind::OperationOutcome { outcome } => {
                    if related_call_ids.contains(&outcome.tool_call_id) {
                        outcome.result = outcome.result.take().map(redact_tool_result_struct);
                        outcome.artifacts.clear();
                        outcome.suspension = None;
                    } else if !erased_blobs.is_empty() {
                        outcome.artifacts.retain(|artifact| {
                            !erased_blobs.contains(&artifact.id.to_ascii_lowercase())
                        });
                    }
                }
                EntryKind::TaskNotification { artifact_ref, .. }
                    if !erased_blobs.is_empty()
                        && artifact_ref.as_ref().is_some_and(|artifact| {
                            erased_blobs.contains(&artifact.id.to_ascii_lowercase())
                        }) =>
                {
                    *artifact_ref = None;
                }
                EntryKind::PendingInteraction { interaction } => {
                    let matches_call = matches!(
                        &interaction.kind,
                        InteractionKind::ToolApproval { call_id, .. }
                            if related_call_ids.contains(call_id)
                    );
                    if matches_call {
                        let old = std::mem::replace(
                            interaction,
                            PendingInteraction::new(
                                "",
                                InteractionKind::UserInput {
                                    prompt: String::new(),
                                    options: Vec::new(),
                                    option_descriptions: Vec::new(),
                                    multi_select: false,
                                    questions: Vec::new(),
                                },
                            ),
                        );
                        *interaction = redact_pending_interaction(old);
                    }
                }
                EntryKind::InteractionResolved {
                    interaction_id,
                    resolution,
                } if related_interaction_ids.contains(interaction_id) => {
                    let old = std::mem::replace(
                        resolution,
                        InteractionResolution::Approved { grant_scope: None },
                    );
                    *resolution = redact_interaction_resolution(old);
                }
                EntryKind::SuspensionRecord { request, .. }
                    if related_call_ids.contains(request.tool_call_id()) =>
                {
                    let old = std::mem::replace(
                        request,
                        SuspensionRequest::UserInput {
                            header: loom_core::SuspensionHeader::default(),
                            prompt: String::new(),
                            options: Vec::new(),
                        },
                    );
                    *request = redact_suspension_request(old);
                }
                EntryKind::SuspensionResolved {
                    interaction_id,
                    resolution,
                    grant_ref,
                    ..
                } if related_interaction_ids.contains(interaction_id) => {
                    let old = std::mem::replace(
                        resolution,
                        InteractionResolution::Approved { grant_scope: None },
                    );
                    *resolution = redact_interaction_resolution(old);
                    *grant_ref = None;
                }
                _ => {}
            }
        }
    }

    let entry_map: HashMap<&str, &SessionEntry> = entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    for commit in commits.iter_mut() {
        let mut commit_entries = Vec::with_capacity(commit.record_ids.len());
        for record_id in &commit.record_ids {
            let entry = entry_map.get(record_id.as_str()).ok_or_else(|| {
                LoomError::session(format!(
                    "commit {} references unknown entry {record_id}",
                    commit.commit_seq
                ))
            })?;
            commit_entries.push((*entry).clone());
        }
        commit.payload_hash = compute_commit_payload_hash(&commit_entries);
    }

    Ok(())
}

/// Serialize a commit-enveloped session to canonical JSONL lines ready for
/// atomic file replacement.
pub fn serialize_committed_session(
    entries: &[SessionEntry],
    commits: &[CommitRecord],
) -> Result<String, LoomError> {
    let entry_map: HashMap<&str, &SessionEntry> = entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    let mut out = String::new();
    for commit in commits {
        for record_id in &commit.record_ids {
            let entry = entry_map.get(record_id.as_str()).ok_or_else(|| {
                LoomError::session(format!(
                    "commit {} references unknown entry {record_id}",
                    commit.commit_seq
                ))
            })?;
            out.push_str(&entry.to_json_line());
            out.push('\n');
        }
        out.push_str(&commit.to_json_line());
        out.push('\n');
    }
    Ok(out)
}
