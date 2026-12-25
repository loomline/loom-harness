use std::path::{Path, PathBuf};

use loom_core::{ErrorKind, LoomError};
use loom_session::{EntryKind, Session};
use loom_subagent::{
    ChildContextManifest, ChildSessionHandle, ChildSessionSpec, DefinitionSource,
    ParentChildRecord, SubagentDefinition, narrow_context_budget,
};
use serde_json::{Value, json};

use super::worktree::{create_worktree, remove_worktree, worktree_path_for};
use super::{SubagentContext, SubagentHost};

/// Fields pinned in a child session's `Custom("subagent")` metadata entry at
/// spawn time so cold resumes can rebuild the child without the parent model.
#[derive(Debug, Clone)]
pub(crate) struct ChildMetadata {
    pub(crate) parent_session_id: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) definition_spec: Option<SubagentDefinition>,
    pub(crate) depth: Option<usize>,
    pub(crate) worktree: bool,
    pub(crate) worktree_path: Option<PathBuf>,
    pub(crate) context_manifest: Option<ChildContextManifest>,
    pub(crate) origin_path: Option<PathBuf>,
    pub(crate) definition_source: Option<DefinitionSource>,
}

pub(crate) fn child_metadata(session: &Session) -> Option<ChildMetadata> {
    // Spawn metadata is the earliest subagent entry and never carries a
    // child_session_id; parent-side records and status records do. Scanning
    // forward keeps a later nested ParentChildRecord from shadowing it.
    session.entries.iter().find_map(|entry| {
        let EntryKind::Custom {
            namespace: Some(namespace),
            data,
        } = &entry.kind
        else {
            return None;
        };
        if namespace != "subagent"
            || data.get("child_session_id").is_some()
            || data.get("parent_session_id").is_none()
            || data
                .get("record")
                .is_some_and(|record| record.as_str() != Some("child_metadata"))
        {
            return None;
        }
        let worktree_path = data
            .get("worktree_path")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        Some(ChildMetadata {
            parent_session_id: data
                .get("parent_session_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            name: data.get("name").and_then(Value::as_str).map(str::to_string),
            definition_spec: data
                .get("definition_spec")
                .cloned()
                .and_then(|value| serde_json::from_value::<SubagentDefinition>(value).ok()),
            depth: data
                .get("depth")
                .and_then(Value::as_u64)
                .and_then(|depth| usize::try_from(depth).ok()),
            worktree: data
                .get("worktree")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || worktree_path.is_some(),
            worktree_path,
            context_manifest: data
                .get("context_manifest")
                .cloned()
                .and_then(|value| serde_json::from_value::<ChildContextManifest>(value).ok()),
            origin_path: data
                .get("origin_path")
                .and_then(Value::as_str)
                .map(PathBuf::from),
            definition_source: data
                .get("definition_source")
                .cloned()
                .and_then(|value| serde_json::from_value::<DefinitionSource>(value).ok()),
        })
    })
}

fn cleanup_spawned_child(context: &SubagentContext, child_id: &str, worktree_path: Option<&Path>) {
    if let Some(path) = worktree_path {
        let _ = remove_worktree(&context.workspace, path);
    }
    let _ = context.store.delete(child_id);
}

impl SubagentHost {
    /// Best-effort rollback for a child the runtime spawned but refused to
    /// admit (duplicate id or shutdown race); safe to call more than once.
    pub(crate) fn abort_spawned_child(&self, child_session_id: &str, worktree: bool) {
        let Ok(root) = self.context() else {
            return;
        };
        let Ok(session) = root.store.load(child_session_id) else {
            return;
        };
        let Some(metadata) = child_metadata(&session) else {
            return;
        };
        let parent_id = metadata
            .parent_session_id
            .as_deref()
            .filter(|id| !id.trim().is_empty());
        let Some(parent_id) = parent_id else {
            return;
        };
        // The parent workspace determines where a worktree child was created;
        // falling back to the root workspace would target the wrong directory
        // for nested children and leave the real worktree behind.
        let Ok(parent_context) = self.context_for(parent_id) else {
            return;
        };
        let worktree_path = match metadata.worktree_path {
            Some(path) => Some(path),
            None if metadata.worktree || worktree => {
                worktree_path_for(&parent_context.workspace, child_session_id).ok()
            }
            None => None,
        };
        cleanup_spawned_child(&parent_context, child_session_id, worktree_path.as_deref());
    }

    /// Append the parent-side ownership record for a spawned child. On
    /// failure the caller owns rollback of the child session and worktree.
    pub(crate) fn append_parent_record(
        &self,
        parent_context: &SubagentContext,
        spec: &ChildSessionSpec,
        child_session_id: &str,
    ) -> Result<(), LoomError> {
        let record = serde_json::to_value(ParentChildRecord::from_spec(
            spec,
            child_session_id.to_string(),
        ))
        .map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize parent-child record: {error}"),
            )
        })?;
        parent_context.store.append(
            &spec.parent_session_id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: record,
            },
        )?;
        Ok(())
    }

    /// Create a persisted child session; `worktree` is recorded in the
    /// coding-agent's subagent session metadata entry.
    pub async fn spawn_child_with_worktree(
        &self,
        spec: ChildSessionSpec,
        worktree: bool,
    ) -> Result<ChildSessionHandle, LoomError> {
        self.spawn_child_with_worktree_inner(spec, worktree, true)
            .await
    }

    /// Background launchers defer the parent record until runtime admission
    /// succeeds so admission refusal rolls back without a dangling
    /// `ParentChildRecord` in the parent session.
    pub(crate) async fn spawn_child_with_worktree_inner(
        &self,
        mut spec: ChildSessionSpec,
        worktree: bool,
        record_parent: bool,
    ) -> Result<ChildSessionHandle, LoomError> {
        if let Some(manifest) = &spec.context_manifest {
            self.authorize_context_refs_for(&spec.parent_session_id, &manifest.context_refs)?;
        }
        let parent_context_budget = self.parent_context_budget_for(&spec.parent_session_id);
        if parent_context_budget.is_some() {
            let manifest = spec
                .context_manifest
                .get_or_insert_with(ChildContextManifest::default);
            manifest.context_budget =
                narrow_context_budget(parent_context_budget, manifest.context_budget);
        }
        let context = self.context_for(&spec.parent_session_id)?;
        let definition_spec = serde_json::to_value(&spec.definition).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize subagent definition: {error}"),
            )
        })?;
        let child = context.store.create()?;
        let worktree_path = if worktree {
            match create_worktree(&context.workspace, &child.id) {
                Ok(path) => Some(path),
                Err(error) => {
                    let _ = context.store.delete(&child.id);
                    return Err(error);
                }
            }
        } else {
            None
        };
        let mut data = json!({
            "record": "child_metadata",
            "parent_session_id": spec.parent_session_id.clone(),
            "parent_entry_id": spec.parent_entry_id.clone(),
            "mode": "fresh",
            "name": spec.name.clone(),
            "worktree": worktree,
            "depth": spec.depth,
            "definition_spec": definition_spec,
        });
        if let Some(path) = &worktree_path {
            data["worktree_path"] = json!(path.display().to_string());
        }
        if let Some(manifest) = &spec.context_manifest {
            data["context_manifest"] = serde_json::to_value(manifest).map_err(|error| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!("failed to serialize child context manifest: {error}"),
                )
            })?;
        }
        if let Some(loaded) = self.resolve_loaded_definition(&spec.definition.name) {
            if let Some(origin_path) = &loaded.origin_path {
                data["origin_path"] = json!(origin_path.display().to_string());
            }
            data["definition_source"] = serde_json::to_value(&loaded.source).map_err(|error| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!("failed to serialize child definition source: {error}"),
                )
            })?;
        }
        if let Err(error) = context.store.append(
            &child.id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data,
            },
        ) {
            cleanup_spawned_child(&context, &child.id, worktree_path.as_deref());
            return Err(error);
        }
        if record_parent && let Err(error) = self.append_parent_record(&context, &spec, &child.id) {
            cleanup_spawned_child(&context, &child.id, worktree_path.as_deref());
            return Err(error);
        }
        Ok(ChildSessionHandle {
            child_session_id: child.id,
            mode: spec.mode,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_session::SessionEntry;
    use loom_subagent::ChildSessionMode;

    fn custom(id: &str, data: Value) -> SessionEntry {
        SessionEntry::new(
            id,
            None,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data,
            },
        )
    }

    fn session(entries: Vec<SessionEntry>) -> Session {
        Session::from_entries("child", entries, None)
    }

    fn definition(name: &str) -> SubagentDefinition {
        SubagentDefinition::named(name).with_prompt("pinned")
    }

    #[test]
    fn child_metadata_reads_pinned_entry_before_later_parent_child_record() {
        let metadata = json!({
            "parent_session_id": "root",
            "mode": "fresh",
            "worktree": false,
            "depth": 2,
            "definition_spec": serde_json::to_value(definition("worker")).unwrap(),
        });
        let nested_record = serde_json::to_value(ParentChildRecord {
            parent_session_id: "child".to_string(),
            child_session_id: "grandchild".to_string(),
            parent_entry_id: None,
            mode: ChildSessionMode::Fresh,
            name: None,
            definition: None,
        })
        .unwrap();
        let parsed = child_metadata(&session(vec![
            custom("metadata", metadata),
            custom("nested-record", nested_record),
        ]))
        .expect("child metadata");
        assert_eq!(parsed.parent_session_id.as_deref(), Some("root"));
        assert_eq!(parsed.depth, Some(2));
        assert_eq!(
            parsed.definition_spec.map(|spec| spec.name),
            Some("worker".into())
        );
    }

    #[test]
    fn child_metadata_accepts_legacy_and_tagged_entries() {
        let legacy = json!({"parent_session_id": "root", "depth": 1, "worktree": false});
        let parsed = child_metadata(&session(vec![custom("legacy", legacy)])).expect("legacy");
        assert_eq!(parsed.parent_session_id.as_deref(), Some("root"));

        let tagged = json!({
            "record": "child_metadata",
            "parent_session_id": "root",
            "depth": 2,
            "worktree": false,
        });
        let parsed = child_metadata(&session(vec![custom("tagged", tagged)])).expect("tagged");
        assert_eq!(parsed.parent_session_id.as_deref(), Some("root"));
        assert_eq!(parsed.depth, Some(2));
    }

    #[test]
    fn session_parent_id_reads_child_metadata_and_ignores_self_reference() {
        let child = session(vec![custom(
            "metadata",
            json!({"parent_session_id": "root", "depth": 1}),
        )]);
        assert_eq!(
            crate::subagent::session_parent_id(&child),
            Some("root".into())
        );

        let self_referencing = session(vec![custom(
            "metadata",
            json!({"parent_session_id": "child"}),
        )]);
        assert_eq!(crate::subagent::session_parent_id(&self_referencing), None);
        assert_eq!(
            crate::subagent::session_parent_id(&session(Vec::new())),
            None
        );
    }

    #[test]
    fn child_metadata_rejects_parent_records_and_other_tagged_records() {
        let parent_record = serde_json::to_value(ParentChildRecord {
            parent_session_id: "root".to_string(),
            child_session_id: "other".to_string(),
            parent_entry_id: None,
            mode: ChildSessionMode::Fresh,
            name: None,
            definition: None,
        })
        .unwrap();
        let status = json!({
            "record": "status",
            "child_session_id": "other",
            "status": "running",
        });
        let other_tagged = json!({
            "record": "status",
            "parent_session_id": "root",
        });
        let non_string_tag = json!({
            "record": 7,
            "parent_session_id": "root",
        });
        assert!(child_metadata(&session(vec![custom("parent", parent_record)])).is_none());
        assert!(child_metadata(&session(vec![custom("status", status)])).is_none());
        assert!(child_metadata(&session(vec![custom("other", other_tagged)])).is_none());
        assert!(child_metadata(&session(vec![custom("number", non_string_tag)])).is_none());
    }

    #[test]
    fn child_metadata_round_trips_origin_path_and_definition_source() {
        let with_provenance = json!({
            "record": "child_metadata",
            "parent_session_id": "root",
            "depth": 1,
            "worktree": false,
            "origin_path": "/cfg/agents/worker.md",
            "definition_source": "global",
        });
        let parsed = child_metadata(&session(vec![custom("meta", with_provenance)]))
            .expect("metadata with provenance");
        assert_eq!(
            parsed.origin_path,
            Some(PathBuf::from("/cfg/agents/worker.md"))
        );
        assert_eq!(parsed.definition_source, Some(DefinitionSource::Global));

        let without_provenance = json!({
            "record": "child_metadata",
            "parent_session_id": "root",
            "depth": 1,
            "worktree": false,
        });
        let parsed_legacy = child_metadata(&session(vec![custom("legacy", without_provenance)]))
            .expect("metadata without provenance");
        assert_eq!(parsed_legacy.origin_path, None);
        assert_eq!(parsed_legacy.definition_source, None);
    }
}
