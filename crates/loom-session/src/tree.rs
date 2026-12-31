//! Read-only view of a session entry tree for branch pickers.

use std::collections::HashSet;

use loom_core::{ContentBlock, InteractionKind, LoomError, Message, Role};

use crate::entry::{EntryId, EntryKind, SessionEntry};
use crate::session::Session;

/// Maximum characters of a node preview label.
const MAX_LABEL_CHARS: usize = 120;

/// Session entry tree with the active path marked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTree {
    /// Current leaf, when the session has one.
    pub leaf: Option<EntryId>,
    /// Entry ids from root to leaf, empty when the session has no leaf.
    pub active_path: Vec<EntryId>,
    /// Every entry in log order.
    pub nodes: Vec<SessionTreeNode>,
}

/// One entry in the session tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTreeNode {
    pub id: EntryId,
    pub parent_id: Option<EntryId>,
    /// Serialized entry kind name, matching the JSONL `type` tag.
    pub kind: String,
    /// Message role for message entries.
    pub role: Option<String>,
    /// Short preview of the entry content.
    pub label: Option<String>,
    /// Explicit user-assigned label for this entry, if any.
    pub user_label: Option<String>,
    /// Full summary text for compaction and branch summary entries.
    pub summary: Option<String>,
    /// Whether this entry lies on the active root-to-leaf path.
    pub on_path: bool,
}

/// Build the entry tree for `session`.
///
/// The current path is validated first so a dangling leaf or parent fails the
/// whole query instead of returning a partially marked tree.
pub fn session_tree(session: &Session) -> Result<SessionTree, LoomError> {
    let path = session.current_path()?;
    let active_path: Vec<EntryId> = path.iter().map(|entry| entry.id.clone()).collect();
    let on_path: HashSet<&str> = active_path.iter().map(String::as_str).collect();
    let user_labels = crate::metadata::session_entry_labels(session);
    let nodes = session
        .entries
        .iter()
        .map(|entry| SessionTreeNode {
            id: entry.id.clone(),
            parent_id: entry.parent_id.clone(),
            kind: entry_kind_name(&entry.kind).to_string(),
            role: match &entry.kind {
                EntryKind::Message { message } => Some(role_name(&message.role).to_string()),
                _ => None,
            },
            label: entry_label(entry),
            user_label: user_labels.get(&entry.id).cloned(),
            summary: match &entry.kind {
                EntryKind::Compaction { summary, .. }
                | EntryKind::BranchSummary { summary, .. } => Some(summary.clone()),
                _ => None,
            },
            on_path: on_path.contains(entry.id.as_str()),
        })
        .collect();
    Ok(SessionTree {
        leaf: session.leaf.clone(),
        active_path,
        nodes,
    })
}

fn entry_kind_name(kind: &EntryKind) -> &'static str {
    match kind {
        EntryKind::Message { .. } => "message",
        EntryKind::ModelChange { .. } => "model_change",
        EntryKind::PermissionMode { .. } => "permission_mode",
        EntryKind::Compaction { .. } => "compaction",
        EntryKind::Custom { .. } => "custom",
        EntryKind::CustomMessage { .. } => "custom_message",
        EntryKind::BranchSummary { .. } => "branch_summary",
        EntryKind::Usage { .. } => "usage",
        EntryKind::PromptSnapshot { .. } => "prompt_snapshot",
        EntryKind::PendingInteraction { .. } => "pending_interaction",
        EntryKind::InteractionResolved { .. } => "interaction_resolved",
        EntryKind::SubagentNotification { .. } => "subagent_notification",
        EntryKind::ExtensionInput { .. } => "extension_input",
        EntryKind::ExtensionState { .. } => "extension_state",
        EntryKind::SessionMetadata { .. } => "session_metadata",
        EntryKind::ExtensionContent { .. } => "extension_content",
        EntryKind::InvocationStarted { .. } => "invocation_started",
        EntryKind::InvocationEnded { .. } => "invocation_ended",
        EntryKind::OperationIntent { .. } => "operation_intent",
        EntryKind::OperationOutcome { .. } => "operation_outcome",
        EntryKind::SuspensionRecord { .. } => "suspension_record",
        EntryKind::SuspensionResolved { .. } => "suspension_resolved",
        EntryKind::StateDelta { .. } => "state_delta",
        EntryKind::BranchCreated { .. } => "branch_created",
        EntryKind::BranchHead { .. } => "branch_head",
        EntryKind::TaskNotification { .. } => "task_notification",
        EntryKind::SecurityErasure { .. } => "security_erasure",
    }
}

fn role_name(role: &Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn entry_label(entry: &SessionEntry) -> Option<String> {
    let label = match &entry.kind {
        EntryKind::Message { message } => message_preview(message),
        EntryKind::ModelChange { model, .. } => format!("model: {model}"),
        EntryKind::PermissionMode { mode } => format!("mode: {mode}"),
        EntryKind::Compaction { summary, .. } => summary.clone(),
        EntryKind::Custom { data, namespace } => data
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .or_else(|| namespace.clone())
            .unwrap_or_else(|| "custom".to_string()),
        EntryKind::CustomMessage { custom_type, .. } => format!("custom message: {custom_type}"),
        EntryKind::BranchSummary { summary, .. } => summary.clone(),
        EntryKind::Usage {
            model,
            usage,
            origin,
        } => {
            let prefix = if origin.is_main() {
                "usage"
            } else {
                "usage (aux)"
            };
            match model {
                Some(model) => format!(
                    "{prefix}: {model} ({} in, {} out)",
                    usage.input_tokens, usage.output_tokens
                ),
                None => format!(
                    "{prefix} ({} in, {} out)",
                    usage.input_tokens, usage.output_tokens
                ),
            }
        }
        EntryKind::PromptSnapshot { sections, .. } => {
            format!("system prompt ({} sections)", sections.len())
        }
        EntryKind::PendingInteraction { interaction } => match &interaction.kind {
            InteractionKind::ToolApproval { tool_name, .. } => format!("approval: {tool_name}"),
            InteractionKind::UserInput { prompt, .. } => format!("input: {prompt}"),
        },
        EntryKind::InteractionResolved { resolution, .. } => match resolution {
            loom_core::InteractionResolution::Approved { .. } => "approved",
            loom_core::InteractionResolution::ApprovedAlways => "approved always",
            loom_core::InteractionResolution::Denied { .. } => "denied",
            loom_core::InteractionResolution::Answered { .. } => "answered",
        }
        .to_string(),
        EntryKind::SubagentNotification {
            child_session_id,
            kind,
            ..
        } => format!("subagent {}: {child_session_id}", kind.as_str()),
        EntryKind::ExtensionInput { trigger, .. } => format!("extension input: {trigger}"),
        EntryKind::ExtensionState {
            extension,
            key,
            status,
            ..
        } => match status {
            Some(status) => format!(
                "state: {extension}.{key} ({}: {})",
                status.level.as_str(),
                status.text
            ),
            None => format!("state: {extension}.{key}"),
        },
        EntryKind::SessionMetadata { namespace, key, .. } => {
            format!("session metadata: {namespace}.{key}")
        }
        EntryKind::ExtensionContent {
            extension,
            custom_type,
            ..
        } => format!("extension content: {extension}.{custom_type}"),
        EntryKind::InvocationStarted { execution, .. } => {
            format!("invocation started: {}", execution.invocation_id)
        }
        EntryKind::InvocationEnded {
            execution, status, ..
        } => {
            format!("invocation ended: {} ({status:?})", execution.invocation_id)
        }
        EntryKind::OperationIntent { intent } => {
            format!("operation intent: {}", intent.tool_name)
        }
        EntryKind::OperationOutcome { outcome } => {
            format!("operation outcome: {}", outcome.tool_name)
        }
        EntryKind::SuspensionRecord { request, .. } => {
            format!("suspension: {}", request.interaction_id())
        }
        EntryKind::SuspensionResolved { interaction_id, .. } => {
            format!("suspension resolved: {interaction_id}")
        }
        EntryKind::StateDelta {
            branch_id,
            resulting_revision,
            deltas,
            ..
        } => format!(
            "state delta: {branch_id}@{resulting_revision} ({})",
            deltas.len()
        ),
        EntryKind::BranchCreated { branch_id, .. } => {
            format!("branch created: {branch_id}")
        }
        EntryKind::BranchHead { branch_id, .. } => {
            format!("branch head: {branch_id}")
        }
        EntryKind::TaskNotification { task_id, kind, .. } => {
            format!("task {kind}: {task_id}")
        }
        EntryKind::SecurityErasure {
            reason,
            erased_entry_ids,
            erased_blob_ids,
            ..
        } => format!(
            "security erasure ({} entries, {} blobs): {reason}",
            erased_entry_ids.len(),
            erased_blob_ids.len()
        ),
    };
    preview(&label)
}

fn message_preview(message: &Message) -> String {
    let mut text = Vec::new();
    let mut tool_calls = Vec::new();
    let mut tool_results = Vec::new();
    let mut has_media = false;
    for block in &message.content {
        collect_preview(
            block,
            &mut text,
            &mut tool_calls,
            &mut tool_results,
            &mut has_media,
        );
    }
    if !text.is_empty() {
        return text.join(" ");
    }
    if !tool_calls.is_empty() {
        return format!("tool call: {}", tool_calls.join(", "));
    }
    if !tool_results.is_empty() {
        return format!("tool result: {}", tool_results.join(", "));
    }
    if has_media {
        return "media".to_string();
    }
    "(empty)".to_string()
}

fn collect_preview<'a>(
    block: &'a ContentBlock,
    text: &mut Vec<&'a str>,
    tool_calls: &mut Vec<&'a str>,
    tool_results: &mut Vec<String>,
    has_media: &mut bool,
) {
    match block {
        ContentBlock::Text { text: part } if !part.is_empty() => text.push(part),
        ContentBlock::Thinking { thinking, .. } if !thinking.is_empty() => text.push(thinking),
        ContentBlock::ToolCall { name, .. } => tool_calls.push(name),
        ContentBlock::ToolResult {
            tool_call_id,
            tool_name,
            content,
            is_error,
            ..
        } => {
            let nested_text: Vec<&str> = content
                .iter()
                .filter_map(|inner| match inner {
                    ContentBlock::Text { text } if !text.is_empty() => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            if nested_text.is_empty() {
                let name = tool_name.as_deref().unwrap_or(tool_call_id);
                tool_results.push(if *is_error {
                    format!("{name} (error)")
                } else {
                    name.to_string()
                });
            } else {
                text.extend(nested_text);
            }
        }
        ContentBlock::Media { .. } => *has_media = true,
        ContentBlock::Hint { hint } if !hint.is_empty() => text.push(hint),
        _ => {}
    }
}

fn preview(text: &str) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let truncated: String = collapsed.chars().take(MAX_LABEL_CHARS).collect();
    if collapsed.chars().count() > MAX_LABEL_CHARS {
        Some(format!("{truncated}..."))
    } else {
        Some(truncated)
    }
}
