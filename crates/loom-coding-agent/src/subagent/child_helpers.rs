//! Shared pure/persistence helpers for child subagent runs.

use std::path::{Path, PathBuf};

use loom_artifacts::ContextHandleRef;
use loom_core::{AgentEndReason, ContentBlock, ErrorKind, LoomError, Message, ToolResult};
use loom_session::{EntryKind, SessionStore};
use loom_subagent::{ChildRunResult, ScopedHandlePolicy};

use super::SubagentContext;
use super::spawn::ChildMetadata;
use super::worktree::{format_worktree_diff, worktree_diff_summary, worktree_path_for_config_dir};

pub(super) enum WorktreeChoice {
    Flag(bool),
    FromChildMetadata,
}

pub(super) fn resolve_worktree(
    parent_context: &SubagentContext,
    metadata: &ChildMetadata,
    child_session_id: &str,
    worktree: &WorktreeChoice,
) -> Result<Option<PathBuf>, LoomError> {
    let path = match worktree {
        WorktreeChoice::Flag(true) => Some(worktree_path_for_config_dir(
            &parent_context.workspace,
            parent_context.config_dir(),
            child_session_id,
        )?),
        WorktreeChoice::Flag(false) => None,
        WorktreeChoice::FromChildMetadata => {
            if let Some(path) = &metadata.worktree_path {
                Some(path.clone())
            } else if metadata.worktree {
                Some(worktree_path_for_config_dir(
                    &parent_context.workspace,
                    parent_context.config_dir(),
                    child_session_id,
                )?)
            } else {
                None
            }
        }
    };
    if let Some(path) = &path
        && !path.is_dir()
    {
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!("worktree does not exist: {}", path.display()),
        ));
    }
    Ok(path)
}

pub(super) fn child_run_result(
    worktree_path: Option<&Path>,
    max_turns: usize,
    last_assistant_text: String,
    end_reason: Option<AgentEndReason>,
    stream_error: Option<LoomError>,
    include_diff: bool,
) -> Result<ChildRunResult, LoomError> {
    if let Some(error) = stream_error {
        return Err(error);
    }
    match end_reason {
        Some(AgentEndReason::Completed) => {
            let diff_summary = match worktree_path {
                Some(path) if include_diff => {
                    worktree_diff_summary(path).map(|diff| Some(format_worktree_diff(path, &diff)))
                }
                _ => Ok(None),
            };
            diff_summary.map(|diff_summary| ChildRunResult {
                final_text: last_assistant_text,
                diff_summary,
                envelope: None,
                spilled_artifact: None,
                spilled_original_chars: None,
            })
        }
        Some(AgentEndReason::Cancelled) => Err(LoomError::cancel()),
        Some(AgentEndReason::MaxTurns) => Err(LoomError::new(
            ErrorKind::ToolError,
            format!("subagent exceeded max turns ({max_turns})"),
        )),
        Some(AgentEndReason::Error) => Err(LoomError::new(
            ErrorKind::ToolError,
            "subagent ended with error",
        )),
        Some(AgentEndReason::Suspended) => Err(LoomError::new(
            ErrorKind::ToolError,
            "subagent suspended awaiting resolution",
        )),
        None => Err(LoomError::new(
            ErrorKind::ToolError,
            "subagent stream ended without agent_end",
        )),
    }
}

pub(super) fn synthetic_tool_result(end_reason: Option<&AgentEndReason>) -> ToolResult {
    match end_reason {
        Some(AgentEndReason::Cancelled) => {
            ToolResult::synthetic_error_kind(ErrorKind::Cancelled, "tool call cancelled")
                .with_origin(loom_core::FailureOrigin::Harness)
                .with_side_effect(loom_core::SideEffectState::Unknown)
                .with_hint("outcome unknown; verify current state before retrying")
        }
        Some(AgentEndReason::Error) => ToolResult::synthetic_error_kind(
            ErrorKind::Internal,
            "tool call aborted: agent run ended with error",
        )
        .with_origin(loom_core::FailureOrigin::Harness)
        .with_side_effect(loom_core::SideEffectState::Unknown)
        .with_hint("outcome unknown; verify current state before retrying"),
        Some(AgentEndReason::MaxTurns) => ToolResult::synthetic_error_kind(
            ErrorKind::BudgetExhausted,
            "tool call not completed: maximum turns reached",
        )
        .with_origin(loom_core::FailureOrigin::Harness)
        .with_side_effect(loom_core::SideEffectState::Unknown)
        .with_hint("outcome unknown; verify current state before retrying"),
        Some(AgentEndReason::Suspended) => ToolResult::synthetic_error_kind(
            ErrorKind::Conflict,
            "tool call suspended awaiting resolution",
        )
        .with_origin(loom_core::FailureOrigin::Harness)
        .with_side_effect(loom_core::SideEffectState::NotStarted),
        Some(AgentEndReason::Completed) | None => ToolResult::synthetic_error_kind(
            ErrorKind::Internal,
            "tool call ended without a result",
        )
        .with_origin(loom_core::FailureOrigin::Harness)
        .with_side_effect(loom_core::SideEffectState::Unknown)
        .with_hint("outcome unknown; verify current state before retrying"),
    }
}

pub(super) fn append_child_entry(
    store: &dyn SessionStore,
    child_session_id: &str,
    policy: &ScopedHandlePolicy,
    kind: EntryKind,
) -> Result<(), LoomError> {
    let entry = store.append(child_session_id, kind)?;
    policy.allow_handle(ContextHandleRef::SessionEntry(entry.id));
    Ok(())
}

pub(super) fn assistant_text(message: &Message) -> String {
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
