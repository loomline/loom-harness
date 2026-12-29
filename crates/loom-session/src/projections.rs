//! Pure derived projections (`Model`, `Client`, `Audit`) and branch-scoped
//! state replay over committed session logs.

use std::collections::BTreeMap;

use loom_core::{CommitSeq, LoomError, Message, PendingInteraction, StateKey, StateOperation};
use serde_json::Value;

use crate::commit::{BranchId, CommitRecord};
use crate::entry::{EntryId, EntryKind, SessionEntry};
use crate::interaction::pending_interactions;
use crate::session::Session;

/// Model-request projection over the active branch.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelProjection {
    pub branch_id: BranchId,
    pub commit_seq: CommitSeq,
    pub messages: Vec<Message>,
    pub active_compaction_id: Option<EntryId>,
}

/// Client snapshot projection over the active branch.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientProjection {
    pub branch_id: BranchId,
    pub commit_seq: CommitSeq,
    pub writer_epoch: u64,
    pub head: Option<EntryId>,
    pub messages: Vec<Message>,
    pub pending_interactions: Vec<PendingInteraction>,
    pub state: BTreeMap<StateKey, Value>,
}

/// Full diagnostic/audit projection including all branches, commits, and entries.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditProjection {
    pub session_id: String,
    pub commit_seq: CommitSeq,
    pub writer_epoch: u64,
    pub branch_id: BranchId,
    pub branches: BTreeMap<BranchId, Option<EntryId>>,
    pub commits: Vec<CommitRecord>,
    pub entries: Vec<SessionEntry>,
}

/// Compute the pure model projection for `session`'s active branch.
pub fn project_model(session: &Session) -> Result<ModelProjection, LoomError> {
    let path = session.current_path()?;
    let active_compaction_id = path
        .iter()
        .rev()
        .find(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
        .map(|entry| entry.id.clone());
    let messages = session.project()?;
    Ok(ModelProjection {
        branch_id: session.branch_id.clone(),
        commit_seq: session.commit_seq,
        messages,
        active_compaction_id,
    })
}

/// Compute the pure client projection for `session`'s active branch.
pub fn project_client(session: &Session) -> Result<ClientProjection, LoomError> {
    let messages = session.project_client()?;
    let pending = pending_interactions(session)?;
    let (state, _) = replay_branch_state(session)?;
    Ok(ClientProjection {
        branch_id: session.branch_id.clone(),
        commit_seq: session.commit_seq,
        writer_epoch: session.writer_epoch,
        head: session.leaf.clone(),
        messages,
        pending_interactions: pending,
        state,
    })
}

/// Compute the complete audit projection covering all committed records.
pub fn project_audit(session: &Session) -> AuditProjection {
    AuditProjection {
        session_id: session.id.clone(),
        commit_seq: session.commit_seq,
        writer_epoch: session.writer_epoch,
        branch_id: session.branch_id.clone(),
        branches: session.branches.clone(),
        commits: session.commits.clone(),
        entries: session.entries.clone(),
    }
}

/// Replay `EntryKind::StateDelta` records along the active branch path from
/// root to leaf.
///
/// Compaction boundaries are intentionally ignored because compaction
/// summarizes model history, not durable execution state.
pub fn replay_branch_state(
    session: &Session,
) -> Result<(BTreeMap<StateKey, Value>, CommitSeq), LoomError> {
    let path = session.current_path()?;
    let mut state: BTreeMap<StateKey, Value> = BTreeMap::new();
    let mut revision = CommitSeq::ZERO;

    for entry in path {
        if let EntryKind::StateDelta {
            resulting_revision,
            deltas,
            ..
        } = &entry.kind
        {
            for delta in deltas {
                apply_state_operation(&mut state, &delta.key, &delta.operation)?;
            }
            if *resulting_revision > revision {
                revision = *resulting_revision;
            }
        }
    }

    Ok((state, revision))
}

/// Return the latest `EntryKind::PermissionMode` recorded along the active
/// branch path (`current_path`), ignoring entries on sibling branches and
/// preserving state across compaction boundaries.
pub fn latest_permission_mode(session: &Session) -> Result<Option<String>, LoomError> {
    let path = session.current_path()?;
    Ok(path.into_iter().rev().find_map(|entry| match &entry.kind {
        EntryKind::PermissionMode { mode } => {
            let trimmed = mode.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        _ => None,
    }))
}

fn apply_state_operation(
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
