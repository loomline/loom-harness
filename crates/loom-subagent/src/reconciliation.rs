//! Restart reconciliation utilities for persisted subagent state and shared
//! rollout token budgets.
//!
//! Cold `Resume load` calls these helpers to transition orphan `running` child
//! status records to terminal `interrupted` without executing any tools or side
//! effects, and to rebuild the monotonic [`RolloutBudget`] from committed usage
//! entries across the session tree.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;

use loom_core::LoomError;
use loom_session::{EntryKind, SessionStore};
use serde_json::{Value, json};

use crate::budget::{RolloutBudget, RolloutBudgetConfig};

/// Reconcile any persisted child status records whose latest state is
/// `"running"` by appending a terminal `"interrupted"` status entry.
///
/// Pure session-log reconciliation: never spawns processes, executes tools, or
/// triggers side effects. Idempotent when called repeatedly.
pub fn reconcile_orphan_running_children(
    store: &dyn SessionStore,
    parent_session_id: &str,
) -> Result<Vec<String>, LoomError> {
    let session = store.load(parent_session_id)?;
    let mut latest_status: BTreeMap<String, String> = BTreeMap::new();
    for entry in &session.entries {
        let EntryKind::Custom {
            namespace: Some(namespace),
            data,
        } = &entry.kind
        else {
            continue;
        };
        if namespace != "subagent" || data.get("record").and_then(Value::as_str) != Some("status") {
            continue;
        }
        let Some(child_id) = data.get("child_session_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(status) = data.get("status").and_then(Value::as_str) else {
            continue;
        };
        latest_status.insert(child_id.to_string(), status.to_string());
    }
    let mut reconciled = Vec::new();
    for (child_id, status) in latest_status {
        if status == "running" {
            store.append(
                parent_session_id,
                EntryKind::Custom {
                    namespace: Some("subagent".to_string()),
                    data: json!({
                        "record": "status",
                        "child_session_id": child_id,
                        "status": "interrupted",
                        "reason": "session restarted while child was running",
                    }),
                },
            )?;
            reconciled.push(child_id);
        }
    }
    Ok(reconciled)
}

/// Reconstruct a shared [`RolloutBudget`] from committed `EntryKind::Usage`
/// records across `root_session_id` and every recorded descendant child
/// session.
///
/// Handles cycles defensively and skips deleted/missing child sessions while
/// failing if `root_session_id` itself cannot be loaded.
pub fn reconstruct_rollout_budget_from_sessions(
    store: &dyn SessionStore,
    root_session_id: &str,
    config: RolloutBudgetConfig,
) -> Result<Arc<RolloutBudget>, LoomError> {
    let budget = RolloutBudget::new(config)?;
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    visited.insert(root_session_id.to_string());
    queue.push_back(root_session_id.to_string());

    while let Some(session_id) = queue.pop_front() {
        let session = if session_id == root_session_id {
            store.load(&session_id)?
        } else {
            match store.load(&session_id) {
                Ok(session) => session,
                Err(_) => continue,
            }
        };
        for entry in &session.entries {
            match &entry.kind {
                EntryKind::Usage { usage, .. } => {
                    budget.record_usage(usage);
                }
                EntryKind::Custom {
                    namespace: Some(namespace),
                    data,
                } if namespace == "subagent" => {
                    let record_tag = data.get("record").and_then(Value::as_str);
                    let is_link = record_tag.is_none()
                        && data.get("parent_session_id").and_then(Value::as_str)
                            == Some(session_id.as_str());
                    let is_status = record_tag == Some("status");
                    if (is_link || is_status)
                        && let Some(child_id) = data.get("child_session_id").and_then(Value::as_str)
                        && !child_id.trim().is_empty()
                        && visited.insert(child_id.to_string())
                    {
                        queue.push_back(child_id.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    Ok(budget)
}
