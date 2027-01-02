//! Helpers for subsession live-state merging, `Killed` write-gating, and
//! `trigger/list` dispatch.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::results::{SessionStatus, Snapshot};
use loom_protocol::subsession::SubsessionDescriptor;
use loom_protocol::triggers::{TriggerGroup, TriggerListParams, TriggerListResult};
use serde_json::Value;

use super::session::load_or_get;
use super::{parse_params, to_value};
use crate::error::{session_killed_error, session_non_interactive_error};
use crate::runtime::SessionRuntime;
use crate::server::ConnectionState;

/// True when `runtime` represents a non-interactive child session.
pub(super) fn is_non_interactive_child(runtime: &SessionRuntime) -> bool {
    runtime
        .shared
        .subsession_descriptor()
        .is_some_and(|desc| !desc.interactive)
}

/// Rejects mutating RPCs targeting a permanently killed or non-interactive
/// child session with `-32003 INVALID_STATE`.
/// Uses `try_lock` so it never deadlocks while a turn holds the backend lock.
pub(super) fn ensure_mutable(runtime: &Arc<SessionRuntime>) -> Result<(), RpcError> {
    if let Ok(backend) = runtime.backend.try_lock() {
        runtime.shared.sync_from_backend(backend.as_ref());
    }
    if runtime.shared.is_killed() {
        return Err(session_killed_error(&runtime.shared.session_id));
    }
    if is_non_interactive_child(runtime) {
        return Err(session_non_interactive_error(&runtime.shared.session_id));
    }
    Ok(())
}

/// Refreshes lifecycle state from an already-locked backend and rejects
/// mutations on permanently killed or non-interactive child sessions.
pub(super) fn ensure_mutable_locked(
    runtime: &Arc<SessionRuntime>,
    backend: &dyn crate::backend::SessionBackend,
) -> Result<(), RpcError> {
    runtime.shared.sync_from_backend(backend);
    if runtime.shared.is_killed() {
        return Err(session_killed_error(&runtime.shared.session_id));
    }
    if is_non_interactive_child(runtime) {
        return Err(session_non_interactive_error(&runtime.shared.session_id));
    }
    Ok(())
}

/// Checks live parent descriptors for a cold killed or non-interactive child session.
pub(super) async fn ensure_cold_mutable(
    state: &Arc<ConnectionState>,
    session_id: &str,
) -> Result<(), RpcError> {
    let runtimes = state.ownership.all_runtimes().await;
    for runtime in runtimes {
        if let Ok(backend) = runtime.backend.try_lock() {
            runtime.shared.sync_from_backend(backend.as_ref());
        }
        for desc in runtime.shared.child_subsession_descriptors() {
            if desc.child_session_id != session_id {
                continue;
            }
            if desc.state.is_killed() {
                return Err(session_killed_error(session_id));
            }
            if !desc.interactive {
                return Err(session_non_interactive_error(session_id));
            }
        }
    }
    Ok(())
}

/// Collects live [`SubsessionDescriptor`]s across all registered owners and
/// their tracked child lists without blocking on busy backend locks.
pub(super) async fn collect_live_subsessions(
    state: &Arc<ConnectionState>,
) -> HashMap<String, SubsessionDescriptor> {
    let mut descriptors = HashMap::new();
    let runtimes = state.ownership.all_runtimes().await;
    for runtime in runtimes {
        if let Ok(backend) = runtime.backend.try_lock() {
            runtime.shared.sync_from_backend(backend.as_ref());
        }
        if let Some(desc) = runtime.shared.subsession_descriptor() {
            descriptors.insert(desc.child_session_id.clone(), desc);
        }
        for child in runtime.shared.child_subsession_descriptors() {
            descriptors
                .entry(child.child_session_id.clone())
                .or_insert(child);
        }
    }
    descriptors
}

/// Maps a host-published [`SubsessionState`] to the coarse [`SessionStatus`]
/// used by snapshots, `session/list`, and resumability checks.
pub(super) fn session_status_for_subsession(
    state: loom_protocol::subsession::SubsessionState,
) -> SessionStatus {
    match state {
        loom_protocol::subsession::SubsessionState::Killed => SessionStatus::Killed,
        loom_protocol::subsession::SubsessionState::Paused => SessionStatus::Paused,
        loom_protocol::subsession::SubsessionState::Running => SessionStatus::Running,
        _ => SessionStatus::Idle,
    }
}

/// Enriches a cold-read snapshot with live owner or parent-published
/// subsession metadata and status without creating a runtime owner or
/// acquiring any writer lease.
pub(super) async fn enrich_cold_snapshot(state: &Arc<ConnectionState>, snapshot: &mut Snapshot) {
    if let Some(runtime) = state.ownership.get(&snapshot.session_id).await {
        if let Ok(backend) = runtime.backend.try_lock() {
            runtime.shared.sync_from_backend(backend.as_ref());
        }
        let is_killed = runtime.shared.is_killed();
        let pause_reason = runtime.shared.pause_reason();
        let subsession = runtime.shared.subsession_descriptor();
        let subsessions = runtime.shared.child_subsession_descriptors();
        let active = runtime.shared.state.lock().await.is_turn_running();
        snapshot.pause_reason = pause_reason;
        snapshot.subsession = subsession;
        snapshot.subsessions = subsessions;
        snapshot.status = if is_killed {
            SessionStatus::Killed
        } else if active {
            SessionStatus::Running
        } else if snapshot.pause_reason.is_some() {
            SessionStatus::Paused
        } else {
            SessionStatus::Idle
        };
        snapshot.resumable = crate::runtime::is_resumable_state(
            snapshot.status,
            snapshot.subsession.as_ref(),
            snapshot.resumable,
        );
        return;
    }
    let live = collect_live_subsessions(state).await;
    if let Some(desc) = live.get(&snapshot.session_id) {
        snapshot.pause_reason = desc.pause_reason.clone();
        snapshot.status = session_status_for_subsession(desc.state);
        snapshot.subsession = Some(desc.clone());
        snapshot.resumable = crate::runtime::is_resumable_state(
            snapshot.status,
            snapshot.subsession.as_ref(),
            snapshot.resumable,
        );
    }
}

/// Deduplicates trigger items across merged groups by `(group.prefix, item.id)`,
/// preserving first-seen order and dropping groups whose items were all duplicates.
fn dedupe_trigger_groups(groups: &mut Vec<TriggerGroup>) {
    let mut seen: HashSet<(String, String)> = HashSet::new();
    groups.retain_mut(|group| {
        let had_items = !group.items.is_empty();
        group
            .items
            .retain(|item| seen.insert((group.prefix.clone(), item.id.clone())));
        !had_items || !group.items.is_empty()
    });
}

/// Handles `trigger/list`, combining optional server-level `TriggerProvider`
/// groups with backend-supplied groups when available.
pub(super) async fn trigger_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: TriggerListParams = parse_params(request)?;
    let mut groups: Vec<TriggerGroup> = Vec::new();
    if let Some(provider) = &state.config.trigger_provider {
        groups.extend(provider(
            &params.session_id,
            params.prefix.as_deref(),
            params.query.as_deref(),
        ));
    }
    if let Some(runtime) = state.ownership.get(&params.session_id).await {
        if let Ok(backend) = runtime.backend.try_lock() {
            groups.extend(backend.list_triggers(params.prefix.as_deref(), params.query.as_deref()));
        }
    } else if state.config.trigger_provider.is_none() {
        let runtime = load_or_get(state, &params.session_id).await?;
        let backend = runtime.backend.lock().await;
        groups.extend(backend.list_triggers(params.prefix.as_deref(), params.query.as_deref()));
    }
    if let Some(prefix) = params.prefix.as_deref() {
        groups.retain(|group| group.prefix == prefix);
    }
    dedupe_trigger_groups(&mut groups);
    to_value(TriggerListResult { groups })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use loom_artifacts::FileBlobStore;
    use loom_core::{
        AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError,
        PermissionBroker,
    };
    use loom_protocol::methods;
    use loom_protocol::triggers::{TriggerItem, TriggerKind};
    use loom_session::{FileSessionStore, SessionStore};
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Mutex as AsyncMutex;

    use crate::backend::{BackendRequest, SessionBackend, SteerSink};
    use crate::runtime::RuntimeShared;
    use crate::server::ServerConfig;

    struct NullSteer;
    impl SteerSink for NullSteer {
        fn steer(&self, _input: AgentInput) -> bool {
            true
        }
    }

    struct TriggerTestBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        groups: Vec<TriggerGroup>,
    }

    #[async_trait]
    impl SessionBackend for TriggerTestBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        fn list_triggers(&self, _prefix: Option<&str>, _query: Option<&str>) -> Vec<TriggerGroup> {
            self.groups.clone()
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    fn trigger_item(id: &str, label: &str) -> TriggerItem {
        TriggerItem {
            id: id.to_string(),
            label: label.to_string(),
            insert_text: format!("@{id} "),
            description: String::new(),
            kind: TriggerKind::Profile,
            group: None,
            color: None,
            disambiguator: None,
        }
    }

    #[tokio::test]
    async fn trigger_list_deduplicates_overlapping_provider_and_backend_items() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let session_id = store.create().unwrap().id;
        let (outbound, _rx) = tokio::sync::mpsc::channel(8);
        let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
            .with_store(store.clone())
            .with_trigger_provider(Arc::new(|_sid, _prefix, _query| {
                vec![
                    TriggerGroup {
                        prefix: "@".to_string(),
                        kind: TriggerKind::Profile,
                        title: "Profiles".to_string(),
                        items: vec![
                            trigger_item("shared", "provider-shared"),
                            trigger_item("only-provider", "provider-only"),
                        ],
                    },
                    TriggerGroup {
                        prefix: "#".to_string(),
                        kind: TriggerKind::Resource,
                        title: "Resources".to_string(),
                        items: vec![trigger_item("shared", "resource-shared")],
                    },
                ]
            }));
        let factory: crate::backend::BackendFactory =
            Arc::new(|_req: BackendRequest| Err(LoomError::new(ErrorKind::Internal, "unused")));
        let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
        let shared = Arc::new(RuntimeShared::new(
            session_id.clone(),
            store.clone(),
            outbound,
            8,
        ));
        let backend_groups = vec![
            // Completely duplicated group should be dropped.
            TriggerGroup {
                prefix: "@".to_string(),
                kind: TriggerKind::Profile,
                title: "Duplicate".to_string(),
                items: vec![trigger_item("shared", "backend-dup")],
            },
            // Partially overlapping group retains only non-duplicate items in order.
            TriggerGroup {
                prefix: "@".to_string(),
                kind: TriggerKind::Profile,
                title: "Extra Profiles".to_string(),
                items: vec![
                    trigger_item("only-provider", "backend-dup"),
                    trigger_item("only-backend", "backend-only"),
                ],
            },
            // Originally empty group is preserved.
            TriggerGroup {
                prefix: "!".to_string(),
                kind: TriggerKind::Custom,
                title: "Empty".to_string(),
                items: Vec::new(),
            },
        ];
        state
            .ownership
            .insert(
                session_id.clone(),
                Arc::new(SessionRuntime {
                    shared,
                    backend: AsyncMutex::new(Box::new(TriggerTestBackend {
                        session_id: session_id.clone(),
                        store,
                        groups: backend_groups,
                    })),
                    extension_ui: None,
                    extensions_enabled: true,
                    ownership: crate::runtime::RuntimeOwnership::Standalone,
                    detached: std::sync::atomic::AtomicBool::new(false),
                    background_tasks: StdMutex::new(Vec::new()),
                }),
            )
            .await;

        let val = trigger_list(
            &state,
            &Request::new(1, methods::TRIGGER_LIST).with_params(json!({
                "session_id": session_id
            })),
        )
        .await
        .unwrap();
        let parsed: TriggerListResult = serde_json::from_value(val).unwrap();
        assert_eq!(parsed.groups.len(), 4);
        assert_eq!(parsed.groups[0].prefix, "@");
        let first_labels: Vec<&str> = parsed.groups[0]
            .items
            .iter()
            .map(|i| i.label.as_str())
            .collect();
        assert_eq!(first_labels, vec!["provider-shared", "provider-only"]);
        assert_eq!(parsed.groups[1].prefix, "#");
        assert_eq!(parsed.groups[1].items[0].id, "shared");
        assert_eq!(parsed.groups[2].prefix, "@");
        assert_eq!(parsed.groups[2].title, "Extra Profiles");
        assert_eq!(parsed.groups[2].items.len(), 1);
        assert_eq!(parsed.groups[2].items[0].id, "only-backend");
        assert_eq!(parsed.groups[3].prefix, "!");
        assert!(parsed.groups[3].items.is_empty());
    }
}
