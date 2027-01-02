use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{
    ArtifactRef, ContentBlock, ExecutionRef, InteractionKind, InteractionResolution, Message,
    PendingInteraction, SuspensionHeader, SuspensionRequest, ToolAnnotations,
};
use loom_session::{
    EntryErasureRequest, EntryKind, FileSessionStore, REDACTED_CONTENT_PLACEHOLDER, SessionStore,
};
use serde_json::json;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn erasure_scrubs_resolved_interactions_suspensions_and_task_artifact_refs() {
    let dir = TempDirGuard::new("loom-session-erase-companions");
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = &created.id;

    let assistant_entry = store
        .append(
            id,
            EntryKind::Message {
                message: Message::assistant(vec![ContentBlock::tool_call(
                    "call-comp-1",
                    "dangerous_tool",
                    json!({"secret": "ARG_SECRET"}),
                )]),
            },
        )
        .unwrap();
    store
        .append(
            id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::new(
                    "int-1",
                    InteractionKind::ToolApproval {
                        call_id: "call-comp-1".into(),
                        tool_name: "dangerous_tool".into(),
                        arguments: json!({"secret": "ARG_SECRET"}),
                        reason: Some("CONFIRM_SECRET".into()),
                        annotations: ToolAnnotations::default(),
                    },
                ),
            },
        )
        .unwrap();
    store
        .append(
            id,
            EntryKind::InteractionResolved {
                interaction_id: "int-1".into(),
                resolution: InteractionResolution::Denied {
                    reason: Some("DENIAL_REASON_SECRET".into()),
                },
            },
        )
        .unwrap();
    let exec = ExecutionRef::new(id, "runtime", "inv-susp");
    store
        .append(
            id,
            EntryKind::SuspensionRecord {
                execution: exec.clone(),
                request: SuspensionRequest::ConfirmationRequired {
                    header: SuspensionHeader {
                        interaction_id: "susp-1".into(),
                        tool_call_id: "call-comp-1".into(),
                        operation_id: "op-1".into(),
                        attempt: 1,
                        ..Default::default()
                    },
                    tool_name: "dangerous_tool".into(),
                    reason: "SUSP_REASON_SECRET".into(),
                    suggestions: Vec::new(),
                    scope_options: Vec::new(),
                },
            },
        )
        .unwrap();
    store
        .append(
            id,
            EntryKind::SuspensionResolved {
                execution: exec,
                interaction_id: "susp-1".into(),
                resolution: InteractionResolution::Answered {
                    answer: "USER_ANSWER_SECRET".into(),
                },
                grant_ref: Some("GRANT_REF_SECRET".into()),
            },
        )
        .unwrap();
    store
        .append(
            id,
            EntryKind::TaskNotification {
                task_id: "task-1".into(),
                kind: "completed".into(),
                text: "done".into(),
                summary: None,
                artifact_ref: Some(ArtifactRef {
                    id: "deadbeef".into(),
                    location: "file:///tmp/deadbeef".into(),
                    bytes: 42,
                    sha256: None,
                }),
            },
        )
        .unwrap();

    store
        .erase_entries(
            id,
            None,
            EntryErasureRequest::new("purge tool call and blob")
                .with_entry_ids(vec![assistant_entry.id])
                .with_blob_ids(vec!["DEADBEEF".into()]),
        )
        .unwrap();

    let loaded = store.load(id).unwrap();
    for entry in &loaded.entries {
        match &entry.kind {
            EntryKind::InteractionResolved { resolution, .. } => {
                assert_eq!(
                    resolution,
                    &InteractionResolution::Denied {
                        reason: Some(REDACTED_CONTENT_PLACEHOLDER.into()),
                    }
                );
            }
            EntryKind::SuspensionResolved {
                resolution,
                grant_ref,
                ..
            } => {
                assert_eq!(
                    resolution,
                    &InteractionResolution::Answered {
                        answer: REDACTED_CONTENT_PLACEHOLDER.into(),
                    }
                );
                assert_eq!(grant_ref, &None);
            }
            EntryKind::TaskNotification { artifact_ref, .. } => {
                assert_eq!(artifact_ref, &None);
            }
            _ => {}
        }
    }
}
