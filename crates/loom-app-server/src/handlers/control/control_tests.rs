use std::sync::Arc;

use loom_artifacts::FileBlobStore;
use loom_core::{ErrorKind, ExecutionRef, ExecutionTrigger, LoomError};
use loom_protocol::jsonrpc::Request;
use loom_protocol::methods;
use loom_protocol::results::SessionListResult;
use loom_protocol::subsession::{SubsessionDescriptor, SubsessionPhase, SubsessionState};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::json;

use super::session_list;
use crate::runtime::{RuntimeShared, SessionRuntime};
use crate::server::{ConnectionState, ServerConfig};

struct NullSteer;
impl crate::backend::SteerSink for NullSteer {
    fn steer(&self, _input: loom_core::AgentInput) -> bool {
        true
    }
}

struct ParentBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    children: Vec<SubsessionDescriptor>,
}

#[async_trait::async_trait]
impl crate::backend::SessionBackend for ParentBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }
    fn model(&self) -> Option<String> {
        None
    }
    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }
    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn loom_core::PermissionBroker>>) {}
    fn steering_handle(&self) -> Box<dyn crate::backend::SteerSink> {
        Box::new(NullSteer)
    }
    fn child_subsession_descriptors(&self) -> Vec<SubsessionDescriptor> {
        self.children.clone()
    }
    async fn run_turn(
        &mut self,
        _input: loom_core::AgentInput,
        _cancel: loom_core::CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
    ) -> Result<loom_core::AgentEndReason, LoomError> {
        Ok(loom_core::AgentEndReason::Completed)
    }
    async fn compact(&mut self, _cancel: loom_core::CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

fn append_abandoned_invocation(store: &dyn SessionStore, session_id: &str) {
    let inv_id = format!("inv-{session_id}");
    store
        .append(
            session_id,
            EntryKind::InvocationStarted {
                execution: ExecutionRef::new(session_id, "runtime", inv_id.clone()),
                parent_invocation_id: None,
                root_invocation_id: inv_id,
                trigger: ExecutionTrigger::Custom("prompt".to_string()),
                client_request_id: None,
            },
        )
        .unwrap();
}

fn subsession_desc(
    parent_id: &str,
    child_id: &str,
    state: SubsessionState,
) -> SubsessionDescriptor {
    SubsessionDescriptor {
        child_session_id: child_id.to_string(),
        parent_session_id: parent_id.to_string(),
        root_session_id: None,
        label: child_id.to_string(),
        description: String::new(),
        state,
        pause_reason: None,
        phase: SubsessionPhase::Running,
        started_at_ms: None,
        ended_at_ms: None,
        duration_ms: None,
        model: None,
        color: None,
        tool_use_id: None,
        pending_approvals: 0,
        interactive: true,
        depth: Some(1),
        usage: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
    }
}

#[tokio::test]
async fn session_list_maps_live_subsession_state_for_resumable() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let parent_id = store.create().unwrap().id;
    let running_id = store.create().unwrap().id;
    let killed_id = store.create().unwrap().id;
    let paused_id = store.create().unwrap().id;
    let idle_abandoned_id = store.create().unwrap().id;

    for id in [&running_id, &killed_id, &paused_id, &idle_abandoned_id] {
        append_abandoned_invocation(store.as_ref(), id);
    }

    let (outbound, _rx) = tokio::sync::mpsc::channel(8);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store.clone());
    let factory: crate::backend::BackendFactory =
        Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
    let children = vec![
        subsession_desc(&parent_id, &running_id, SubsessionState::Running),
        subsession_desc(&parent_id, &killed_id, SubsessionState::Killed),
        subsession_desc(&parent_id, &paused_id, SubsessionState::Paused),
        subsession_desc(&parent_id, &idle_abandoned_id, SubsessionState::Idle),
    ];
    let runtime = Arc::new(SessionRuntime {
        shared: Arc::new(RuntimeShared::new(
            parent_id.clone(),
            store.clone(),
            outbound,
            8,
        )),
        backend: tokio::sync::Mutex::new(Box::new(ParentBackend {
            session_id: parent_id.clone(),
            store,
            children,
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    state.ownership.insert(parent_id, runtime).await;

    let val = session_list(
        &state,
        &Request::new(1, methods::SESSION_LIST).with_params(json!({})),
    )
    .await
    .unwrap();
    let parsed: SessionListResult = serde_json::from_value(val).unwrap();
    let by_id = |id: &str| {
        parsed
            .sessions
            .iter()
            .find(|entry| entry.session_id == id)
            .unwrap()
    };

    let running = by_id(&running_id);
    assert_eq!(running.status.as_deref(), Some("running"));
    assert!(!running.resumable);

    let killed = by_id(&killed_id);
    assert_eq!(killed.status.as_deref(), Some("killed"));
    assert!(!killed.resumable);

    let paused = by_id(&paused_id);
    assert_eq!(paused.status.as_deref(), Some("paused"));
    assert!(paused.resumable);

    let idle = by_id(&idle_abandoned_id);
    assert_eq!(idle.status.as_deref(), Some("idle"));
    assert!(idle.resumable);
}

#[tokio::test]
async fn branch_op_cancel_guard_rejects_while_command_running() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let (outbound, _rx) = tokio::sync::mpsc::channel(8);
    let runtime = Arc::new(SessionRuntime {
        shared: Arc::new(RuntimeShared::new(
            session_id.clone(),
            store.clone(),
            outbound,
            8,
        )),
        backend: tokio::sync::Mutex::new(Box::new(ParentBackend {
            session_id,
            store,
            children: Vec::new(),
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    runtime.shared.state.lock().await.set_non_turn_op_for_test(
        crate::runtime::ExclusiveOpKind::Command,
        loom_core::CancellationToken::new(),
    );
    let err = match super::BranchOpCancelGuard::begin(&runtime, "busy").await {
        Ok(_) => panic!("BranchOpCancelGuard::begin must reject while command is running"),
        Err(err) => err,
    };
    assert_eq!(err.code, loom_protocol::error_codes::INVALID_STATE);
    runtime
        .shared
        .state
        .lock()
        .await
        .clear_exclusive_op_for_test();
    let guard = super::BranchOpCancelGuard::begin(&runtime, "busy")
        .await
        .expect("succeeds once command completes");
    guard.clear().await;
}

#[tokio::test]
async fn concurrent_session_set_name_retries_coalesce_on_cold_and_live_paths() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let cold_id = store.create().unwrap().id;
    let live_id = store.create().unwrap().id;
    let (outbound, _rx) = tokio::sync::mpsc::channel(16);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store.clone());
    let factory: crate::backend::BackendFactory =
        Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));

    // Cold path: concurrent retries with the same client_request_id and
    // expected_revision must coalesce without stale_revision or duplicates.
    let cold_rev = store.load(&cold_id).unwrap().commit_seq.as_u64();
    let mut cold_tasks = Vec::new();
    for i in 0..8 {
        let s = state.clone();
        let sid = cold_id.clone();
        cold_tasks.push(tokio::spawn(async move {
            super::session_set_name(
                &s,
                &Request::new(i, methods::SESSION_SET_NAME).with_params(json!({
                    "session_id": sid,
                    "name": "Cold Title",
                    "expected_revision": cold_rev,
                    "client_request_id": "cold-req-1"
                })),
            )
            .await
        }));
    }
    for task in cold_tasks {
        let val = task
            .await
            .unwrap()
            .expect("cold retry must coalesce cleanly");
        assert_eq!(val["name"], "Cold Title");
    }
    let cold_session = store.load(&cold_id).unwrap();
    let cold_name_entries = cold_session
        .entries
        .iter()
        .filter(|e| matches!(&e.kind, EntryKind::SessionMetadata { key, .. } if key == "name"))
        .count();
    assert_eq!(
        cold_name_entries, 1,
        "cold retries must commit exactly one name entry"
    );

    // Live path: hold the backend lock while launching concurrent retries with
    // the same client_request_id and expected_revision.
    let runtime = Arc::new(SessionRuntime {
        shared: Arc::new(RuntimeShared::new(
            live_id.clone(),
            store.clone(),
            outbound,
            8,
        )),
        backend: tokio::sync::Mutex::new(Box::new(ParentBackend {
            session_id: live_id.clone(),
            store: store.clone(),
            children: Vec::new(),
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    state
        .ownership
        .insert(live_id.clone(), runtime.clone())
        .await;
    let live_rev = store.load(&live_id).unwrap().commit_seq.as_u64();
    let backend_guard = runtime.backend.lock().await;
    let mut live_tasks = Vec::new();
    for i in 0..8 {
        let s = state.clone();
        let sid = live_id.clone();
        live_tasks.push(tokio::spawn(async move {
            super::session_set_name(
                &s,
                &Request::new(100 + i, methods::SESSION_SET_NAME).with_params(json!({
                    "session_id": sid,
                    "name": "Live Title",
                    "expected_revision": live_rev,
                    "client_request_id": "live-req-1"
                })),
            )
            .await
        }));
    }
    tokio::task::yield_now().await;
    drop(backend_guard);
    for task in live_tasks {
        let val = task
            .await
            .unwrap()
            .expect("live retry must coalesce cleanly");
        assert_eq!(val["name"], "Live Title");
    }
    let live_session = store.load(&live_id).unwrap();
    let live_name_entries = live_session
        .entries
        .iter()
        .filter(|e| matches!(&e.kind, EntryKind::SessionMetadata { key, .. } if key == "name"))
        .count();
    assert_eq!(
        live_name_entries, 1,
        "live retries must commit exactly one name entry"
    );
    assert_eq!(
        runtime.shared.state.lock().await.info.name.as_deref(),
        Some("Live Title")
    );
}
