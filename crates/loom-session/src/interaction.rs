use std::collections::{BTreeMap, BTreeSet};

use loom_core::{
    ContentBlock, ExecutionRef, InteractionKind, InteractionResolution, LoomError,
    PendingInteraction, SuspensionRequest, ToolAnnotations, canonical_arguments_digest,
};
use serde_json::Value;

use crate::entry::{EntryKind, SessionEntry};
use crate::session::Session;
use crate::store::SessionStore;

/// Pending durable suspensions on the session's current path, in path order.
///
/// A suspension stays pending until a later `SuspensionResolved` entry with the
/// same `interaction_id` appears on the same path.
pub fn pending_suspensions(
    session: &Session,
) -> Result<Vec<(ExecutionRef, SuspensionRequest)>, LoomError> {
    let path = session.current_path()?;
    let mut pending: Vec<(ExecutionRef, SuspensionRequest)> = Vec::new();
    for entry in path {
        match &entry.kind {
            EntryKind::SuspensionRecord { execution, request } => {
                pending.push((execution.clone(), request.clone()));
            }
            EntryKind::SuspensionResolved { interaction_id, .. } => {
                pending.retain(|(_, req)| req.interaction_id() != interaction_id.as_str());
            }
            _ => {}
        }
    }
    Ok(pending)
}

/// Convert a durable [`SuspensionRequest`] into the wire [`PendingInteraction`]
/// shape used by snapshots and `interaction/resolve`.
pub fn suspension_to_pending_interaction(
    session_id: &str,
    execution: &ExecutionRef,
    request: &SuspensionRequest,
    tool_calls: &BTreeMap<String, (String, Value)>,
) -> PendingInteraction {
    let fallback_args = tool_calls
        .get(request.tool_call_id())
        .map(|(_, args)| args.clone());
    suspension_to_pending_interaction_with_args(session_id, execution, request, fallback_args)
}

fn suspension_to_pending_interaction_with_args(
    session_id: &str,
    execution: &ExecutionRef,
    request: &SuspensionRequest,
    effective_args: Option<Value>,
) -> PendingInteraction {
    let interaction_id = request.interaction_id().to_string();
    let kind = match request {
        SuspensionRequest::ConfirmationRequired {
            tool_call_id,
            tool_name,
            reason,
            ..
        } => {
            let arguments = effective_args.unwrap_or_else(|| serde_json::json!({}));
            InteractionKind::ToolApproval {
                call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                arguments,
                reason: Some(reason.clone()),
                annotations: ToolAnnotations::default(),
            }
        }
        SuspensionRequest::CredentialRequired {
            audience,
            scopes,
            reason,
            ..
        } => {
            let prompt = if scopes.is_empty() {
                format!("credential required for {audience}: {reason}")
            } else {
                format!(
                    "credential required for {audience} ({}): {reason}",
                    scopes.join(", ")
                )
            };
            InteractionKind::UserInput {
                prompt,
                options: Vec::new(),
                option_descriptions: Vec::new(),
                multi_select: false,
                questions: Vec::new(),
            }
        }
        SuspensionRequest::UserInput {
            prompt, options, ..
        } => InteractionKind::UserInput {
            prompt: prompt.clone(),
            options: options.clone(),
            option_descriptions: Vec::new(),
            multi_select: false,
            questions: Vec::new(),
        },
    };
    let mut pending = PendingInteraction::new(interaction_id, kind)
        .with_session_id(session_id)
        .with_execution_correlation(
            Some(execution.invocation_id.clone()),
            Some(request.operation_id().to_string()),
            Some(request.attempt()),
        );
    if let Some(digest) = request.argument_digest()
        && !digest.trim().is_empty()
    {
        pending = pending.with_argument_digest(digest.to_string());
    } else {
        // Leave `ConfirmationRequired` without a synthetic digest when scrubbed
        // or missing so Tier 4 erasure stays redacted and resolution fails closed.
        let fallback_payload = match request {
            SuspensionRequest::ConfirmationRequired { .. } => None,
            SuspensionRequest::CredentialRequired {
                audience,
                scopes,
                reason,
                ..
            } => Some(serde_json::json!({
                "audience": audience,
                "scopes": scopes,
                "reason": reason,
            })),
            SuspensionRequest::UserInput {
                prompt, options, ..
            } => Some(serde_json::json!({
                "prompt": prompt,
                "options": options,
            })),
        };
        if let Some(payload) = fallback_payload {
            pending = pending.with_argument_digest(canonical_arguments_digest(&payload));
        }
    }
    if let SuspensionRequest::ConfirmationRequired {
        suggestions,
        remaining_timeout_ms,
        ..
    } = request
    {
        if !suggestions.is_empty() {
            pending = pending.with_suggestions(suggestions.clone());
        }
        if let Some(ms) = remaining_timeout_ms {
            pending = pending.with_remaining_timeout_ms(*ms);
        }
    } else if let SuspensionRequest::CredentialRequired {
        remaining_timeout_ms,
        ..
    }
    | SuspensionRequest::UserInput {
        remaining_timeout_ms,
        ..
    } = request
        && let Some(ms) = remaining_timeout_ms
    {
        pending = pending.with_remaining_timeout_ms(*ms);
    }
    pending
}

/// Pending interactions on the session's current path, in path order.
///
/// Includes both ephemeral `EntryKind::PendingInteraction` records (until
/// `InteractionResolved`) and durable `EntryKind::SuspensionRecord` records
/// (until `SuspensionResolved`).
pub fn pending_interactions(session: &Session) -> Result<Vec<PendingInteraction>, LoomError> {
    let path = session.current_path()?;
    let mut pending: Vec<PendingInteraction> = Vec::new();
    let mut tool_calls: BTreeMap<String, (String, Value)> = BTreeMap::new();
    let mut intents_by_op_attempt: BTreeMap<(String, u32), (String, Option<Value>)> =
        BTreeMap::new();
    let mut ops_with_intent: BTreeSet<String> = BTreeSet::new();
    let mut call_ids_with_intent: BTreeSet<String> = BTreeSet::new();
    for entry in path {
        match &entry.kind {
            EntryKind::Message { message } => {
                for block in &message.content {
                    if let ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                        ..
                    } = block
                    {
                        tool_calls.insert(id.clone(), (name.clone(), arguments.clone()));
                    }
                }
            }
            EntryKind::OperationIntent { intent } => {
                if !intent.tool_call_id.is_empty() {
                    call_ids_with_intent.insert(intent.tool_call_id.clone());
                }
                if let Some(op_id) = &intent.execution.operation_id {
                    ops_with_intent.insert(op_id.clone());
                    intents_by_op_attempt.insert(
                        (op_id.clone(), intent.attempt),
                        (intent.tool_call_id.clone(), intent.arguments.clone()),
                    );
                }
            }
            EntryKind::PendingInteraction { interaction } => {
                pending.push(interaction.clone());
            }
            EntryKind::InteractionResolved { interaction_id, .. } => {
                pending.retain(|interaction| interaction.id != *interaction_id);
            }
            EntryKind::SuspensionRecord { execution, request } => {
                let op_id = request.operation_id().to_string();
                let call_id = request.tool_call_id();
                let has_intent_record =
                    ops_with_intent.contains(&op_id) || call_ids_with_intent.contains(call_id);
                let candidate_args = if let Some((intent_call_id, intent_args)) =
                    intents_by_op_attempt.get(&(op_id, request.attempt()))
                {
                    if intent_call_id == call_id {
                        intent_args.clone()
                    } else {
                        None
                    }
                } else if has_intent_record {
                    None
                } else {
                    tool_calls.get(call_id).map(|(_, args)| args.clone())
                };
                let effective_args = match (candidate_args, request.argument_digest()) {
                    (Some(args), Some(digest))
                        if !digest.trim().is_empty()
                            && canonical_arguments_digest(&args) == digest =>
                    {
                        Some(args)
                    }
                    _ => None,
                };
                pending.push(suspension_to_pending_interaction_with_args(
                    &session.id,
                    execution,
                    request,
                    effective_args,
                ));
            }
            EntryKind::SuspensionResolved { interaction_id, .. } => {
                pending.retain(|interaction| interaction.id != *interaction_id);
            }
            _ => {}
        }
    }
    Ok(pending)
}

/// Pending ephemeral `EntryKind::PendingInteraction` records on the current
/// path, excluding durable `SuspensionRecord` entries.
pub fn pending_ephemeral_interactions(
    session: &Session,
) -> Result<Vec<PendingInteraction>, LoomError> {
    let path = session.current_path()?;
    let mut pending: Vec<PendingInteraction> = Vec::new();
    for entry in path {
        match &entry.kind {
            EntryKind::PendingInteraction { interaction } => {
                pending.push(interaction.clone());
            }
            EntryKind::InteractionResolved { interaction_id, .. } => {
                pending.retain(|interaction| interaction.id != *interaction_id);
            }
            _ => {}
        }
    }
    Ok(pending)
}

/// Resolve an ephemeral interaction that is currently pending on the session's
/// current path and append the resolution entry. Durable `SuspensionRecord`
/// entries must be resolved through the runtime suspension resume flow.
pub fn resolve_interaction(
    store: &dyn SessionStore,
    session_id: &str,
    interaction_id: &str,
    resolution: InteractionResolution,
) -> Result<SessionEntry, LoomError> {
    let entry = store.append_transaction(session_id, &mut |session| {
        let is_pending = pending_ephemeral_interactions(session)?
            .iter()
            .any(|interaction| interaction.id == interaction_id);
        if !is_pending {
            return Err(LoomError::session(format!(
                "interaction is not pending: {interaction_id}"
            )));
        }
        Ok(Some(EntryKind::InteractionResolved {
            interaction_id: interaction_id.to_string(),
            resolution: resolution.clone(),
        }))
    })?;
    entry.ok_or_else(|| LoomError::session(format!("interaction is not pending: {interaction_id}")))
}
