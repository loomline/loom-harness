//! Restart reconciliation for persisted non-terminal task records.

use loom_core::LoomError;
use loom_session::{EntryKind, Session, SessionStore, session_metadata, set_session_metadata};

use crate::types::{TaskId, TaskRecord, TaskState};

/// Generic session metadata namespace storing durable task lifecycle records.
pub const TASK_RECORD_METADATA_NAMESPACE: &str = "tasks";

/// Persist a [`TaskRecord`] snapshot in the session's canonical log.
pub fn persist_task_record(
    store: &dyn SessionStore,
    session_id: &str,
    record: &TaskRecord,
) -> Result<(), LoomError> {
    let value = serde_json::to_value(record)
        .map_err(|err| LoomError::session(format!("failed to serialize task record: {err}")))?;
    set_session_metadata(
        store,
        session_id,
        TASK_RECORD_METADATA_NAMESPACE,
        record.id.as_str(),
        value,
    )?;
    Ok(())
}

/// Build [`EntryKind::SessionMetadata`] entries marking every non-terminal
/// persisted task record (`Queued` or `Running`) on the active branch of
/// `session` as [`TaskState::Interrupted`] with reason `"resumed"`.
///
/// Pure and idempotent: performs no store I/O, so callers can commit the
/// returned entries atomically through a writer-leased batch.
pub fn reconcile_orphan_running_task_entries(
    session: &Session,
) -> Result<(Vec<TaskId>, Vec<EntryKind>), LoomError> {
    let metadata = session_metadata(session, TASK_RECORD_METADATA_NAMESPACE);
    let mut reconciled = Vec::new();
    let mut entries = Vec::new();
    for (key, value) in metadata {
        let Ok(mut record) = serde_json::from_value::<TaskRecord>(value) else {
            continue;
        };
        if record.state.is_terminal() {
            continue;
        }
        record.state = TaskState::Interrupted {
            reason: "resumed".to_string(),
        };
        let updated = serde_json::to_value(&record)
            .map_err(|err| LoomError::session(format!("failed to serialize task record: {err}")))?;
        entries.push(EntryKind::SessionMetadata {
            namespace: TASK_RECORD_METADATA_NAMESPACE.to_string(),
            key,
            value: updated,
        });
        reconciled.push(record.id);
    }
    Ok((reconciled, entries))
}

/// Scan the active branch of `session_id` for persisted non-terminal task
/// records (`Queued` or `Running`) and mark them [`TaskState::Interrupted`]
/// with reason `"resumed"`.
///
/// Idempotent with zero side effects: calling it again on an already
/// reconciled session returns an empty `Vec` and writes nothing.
pub fn reconcile_orphan_running_tasks(
    store: &dyn SessionStore,
    session_id: &str,
) -> Result<Vec<TaskId>, LoomError> {
    let session = store.load(session_id)?;
    let (reconciled, entries) = reconcile_orphan_running_task_entries(&session)?;
    for entry in entries {
        if let EntryKind::SessionMetadata {
            namespace,
            key,
            value,
        } = entry
        {
            set_session_metadata(store, session_id, &namespace, &key, value)?;
        }
    }
    Ok(reconciled)
}
