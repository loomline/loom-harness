use super::*;
use loom_artifacts::FileBlobStore;
use loom_core::Message;
use loom_protocol::methods;
use loom_session::{
    CommitReceipt, EntryId, FileSessionStore, SessionBookmark, SessionEntry, SessionSummary,
    WriterLease, session_bookmarks, set_session_bookmark,
};
use serde_json::json;
use std::sync::Barrier;

fn test_state(dir: &std::path::Path, store: Arc<dyn SessionStore>) -> Arc<ConnectionState> {
    let (outbound, _rx) = tokio::sync::mpsc::channel(8);
    let config =
        crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.join("blobs"))))
            .with_store(store);
    let factory: crate::backend::BackendFactory =
        Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
    Arc::new(ConnectionState::new(config, factory, outbound))
}

#[tokio::test]
async fn session_set_label_sets_clears_and_validates_entries() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let first = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("initial message"),
            },
        )
        .unwrap();
    let state = test_state(dir.path(), store.clone());

    let unknown = session_set_label(
        &state,
        &Request::new(1, methods::SESSION_SET_LABEL).with_params(json!({
            "session_id": session_id,
            "entry_id": "missing",
            "label": "pin"
        })),
    )
    .await;
    assert!(unknown.is_err());

    let bad_ctrl = session_set_label(
        &state,
        &Request::new(2, methods::SESSION_SET_LABEL).with_params(json!({
            "session_id": session_id,
            "entry_id": first.id,
            "label": "bad\nlabel"
        })),
    )
    .await;
    assert!(bad_ctrl.is_err());

    let stale = session_set_label(
        &state,
        &Request::new(3, methods::SESSION_SET_LABEL).with_params(json!({
            "session_id": session_id,
            "entry_id": first.id,
            "label": "pin",
            "expected_revision": 999
        })),
    )
    .await;
    assert!(stale.is_err());

    let set_val = session_set_label(
        &state,
        &Request::new(4, methods::SESSION_SET_LABEL).with_params(json!({
            "session_id": session_id,
            "entry_id": first.id,
            "label": "  checkpoint  "
        })),
    )
    .await
    .unwrap();
    let set_res: SessionSetLabelResult = serde_json::from_value(set_val).unwrap();
    assert_eq!(set_res.label.as_deref(), Some("checkpoint"));
    assert!(set_res.revision >= 1);

    let cleared_val = session_set_label(
        &state,
        &Request::new(5, methods::SESSION_SET_LABEL).with_params(json!({
            "session_id": session_id,
            "entry_id": first.id,
            "label": "   "
        })),
    )
    .await
    .unwrap();
    let cleared_res: SessionSetLabelResult = serde_json::from_value(cleared_val).unwrap();
    assert_eq!(cleared_res.label, None);
    assert!(cleared_res.revision >= set_res.revision);
}

#[tokio::test]
async fn session_set_label_allows_non_active_branch_entries() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let root = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("root"),
            },
        )
        .unwrap();
    let branch_a = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("branch a"),
            },
        )
        .unwrap();
    store.set_leaf(&session_id, &root.id).unwrap();
    let _branch_b = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("branch b"),
            },
        )
        .unwrap();
    let state = test_state(dir.path(), store.clone());

    let result = session_set_label(
        &state,
        &Request::new(1, methods::SESSION_SET_LABEL).with_params(json!({
            "session_id": session_id,
            "entry_id": branch_a.id,
            "label": "off-branch"
        })),
    )
    .await
    .unwrap();
    let parsed: SessionSetLabelResult = serde_json::from_value(result).unwrap();
    assert_eq!(parsed.label.as_deref(), Some("off-branch"));
}

#[tokio::test]
async fn session_set_label_and_clear_preserve_bookmarks() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let first = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("initial message"),
            },
        )
        .unwrap();
    set_session_bookmark(store.as_ref(), &session_id, &first.id, Some("keep-me")).unwrap();
    let state = test_state(dir.path(), store.clone());

    let set_val = session_set_label(
        &state,
        &Request::new(1, methods::SESSION_SET_LABEL).with_params(json!({
            "session_id": session_id,
            "entry_id": first.id,
            "label": "tree-pin"
        })),
    )
    .await
    .unwrap();
    let set_res: SessionSetLabelResult = serde_json::from_value(set_val).unwrap();
    assert_eq!(set_res.label.as_deref(), Some("tree-pin"));

    let session = store.load(&session_id).unwrap();
    assert_eq!(
        session_bookmarks(&session),
        vec![SessionBookmark {
            entry_id: first.id.clone(),
            label: Some("keep-me".to_string()),
        }]
    );
    let tree = build_session_tree(&session).unwrap();
    let node = tree.nodes.iter().find(|n| n.id == first.id).unwrap();
    assert_eq!(node.label.as_deref(), Some("initial message"));
    assert_eq!(node.user_label.as_deref(), Some("tree-pin"));

    session_set_label(
        &state,
        &Request::new(2, methods::SESSION_SET_LABEL).with_params(json!({
            "session_id": session_id,
            "entry_id": first.id,
            "label": Value::Null
        })),
    )
    .await
    .unwrap();
    let updated = store.load(&session_id).unwrap();
    assert_eq!(
        session_bookmarks(&updated),
        vec![SessionBookmark {
            entry_id: first.id.clone(),
            label: Some("keep-me".to_string()),
        }]
    );
    let tree_after = build_session_tree(&updated).unwrap();
    let node_after = tree_after.nodes.iter().find(|n| n.id == first.id).unwrap();
    assert_eq!(node_after.user_label, None);
}

#[tokio::test]
async fn session_set_label_cold_rejected_while_deleting() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let first = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("initial"),
            },
        )
        .unwrap();
    let state = test_state(dir.path(), store.clone());
    state.ownership.mark_deleting(session_id.clone()).await;

    let err = session_set_label(
        &state,
        &Request::new(1, methods::SESSION_SET_LABEL).with_params(json!({
            "session_id": session_id,
            "entry_id": first.id,
            "label": "should-fail"
        })),
    )
    .await
    .expect_err("deleting session must reject cold label write");
    assert_eq!(err.code, error_codes::SESSION_NOT_FOUND);

    state.ownership.clear_deleting(&session_id).await;
}

struct BarrierStore {
    inner: Arc<dyn SessionStore>,
    load_barrier: Arc<Barrier>,
}

impl SessionStore for BarrierStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }
    fn load(&self, id: &str) -> Result<Session, LoomError> {
        let session = self.inner.load(id)?;
        self.load_barrier.wait();
        Ok(session)
    }
    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        self.inner.append(id, kind)
    }
    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        self.inner.append_from(id, parent_id, kind)
    }
    fn set_leaf(&self, id: &str, entry_id: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, entry_id)
    }
    fn fork(&self, id: &str, from_entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(id, from_entry_id)
    }
    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.inner.list()
    }
    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
    }
    fn commit_batch(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        branch_id: &str,
        entries: Vec<EntryKind>,
        parent_id: Option<&EntryId>,
        expected_revision: Option<CommitSeq>,
        durability: DurabilityLevel,
    ) -> Result<CommitReceipt, LoomError> {
        self.inner.commit_batch(
            id,
            lease,
            branch_id,
            entries,
            parent_id,
            expected_revision,
            durability,
        )
    }
}

#[tokio::test]
async fn session_set_label_fences_concurrent_cold_writes_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let file_store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = file_store.create().unwrap().id;
    let first = file_store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("initial"),
            },
        )
        .unwrap();
    let initial_rev = file_store.load(&session_id).unwrap().commit_seq.as_u64();
    // Both concurrent calls call `load` twice before `commit_batch` (once in
    // `check_expected_revision`, once in `append_entry_label`). A 2-party
    // barrier on two dedicated blocking threads forces both to pass
    // pre-check on the same initial revision without starving async workers.
    let store: Arc<dyn SessionStore> = Arc::new(BarrierStore {
        inner: file_store,
        load_barrier: Arc::new(Barrier::new(2)),
    });
    let state = test_state(dir.path(), store);
    let handle = tokio::runtime::Handle::current();

    let s1 = state.clone();
    let s2 = state.clone();
    let sid1 = session_id.clone();
    let sid2 = session_id.clone();
    let eid1 = first.id.clone();
    let eid2 = first.id.clone();
    let h1 = handle.clone();
    let h2 = handle.clone();
    let t1 = tokio::task::spawn_blocking(move || {
        h1.block_on(session_set_label(
            &s1,
            &Request::new(1, methods::SESSION_SET_LABEL).with_params(json!({
                "session_id": sid1,
                "entry_id": eid1,
                "label": "first",
                "expected_revision": initial_rev
            })),
        ))
    });
    let t2 = tokio::task::spawn_blocking(move || {
        h2.block_on(session_set_label(
            &s2,
            &Request::new(2, methods::SESSION_SET_LABEL).with_params(json!({
                "session_id": sid2,
                "entry_id": eid2,
                "label": "second",
                "expected_revision": initial_rev
            })),
        ))
    });
    let outcomes = [t1.await.unwrap(), t2.await.unwrap()];
    let ok_count = outcomes.iter().filter(|r| r.is_ok()).count();
    let conflict_count = outcomes
        .iter()
        .filter(|r| matches!(r, Err(err) if err.code == error_codes::CONFLICT))
        .count();
    assert_eq!(ok_count, 1, "expected exactly one winner: {outcomes:?}");
    assert_eq!(
        conflict_count, 1,
        "expected exactly one conflict: {outcomes:?}"
    );
}

struct NullSteer;
impl crate::backend::SteerSink for NullSteer {
    fn steer(&self, _input: loom_core::AgentInput) -> bool {
        true
    }
}

struct SwitchLeafGuardBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    switch_calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl crate::facets::ControlFacet for SwitchLeafGuardBackend {
    async fn switch_leaf(
        &mut self,
        _entry_id: &str,
        _summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        self.switch_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(None)
    }
}

#[async_trait::async_trait]
impl crate::backend::SessionBackend for SwitchLeafGuardBackend {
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
    fn control_facet(&self) -> Option<&dyn crate::facets::ControlFacet> {
        Some(self)
    }
    fn control_facet_mut(&mut self) -> Option<&mut dyn crate::facets::ControlFacet> {
        Some(self)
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

#[tokio::test]
async fn session_switch_leaf_rejects_deleting_and_deleted_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let entry = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("anchor"),
            },
        )
        .unwrap();
    let (outbound, _rx) = tokio::sync::mpsc::channel(8);
    let config = crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(
        dir.path().join("blobs"),
    )))
    .with_store(store.clone());
    let factory: crate::backend::BackendFactory =
        Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
    let switch_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let runtime = Arc::new(SessionRuntime {
        shared: Arc::new(crate::runtime::RuntimeShared::new(
            session_id.clone(),
            store.clone(),
            outbound,
            8,
        )),
        backend: tokio::sync::Mutex::new(Box::new(SwitchLeafGuardBackend {
            session_id: session_id.clone(),
            store,
            switch_calls: switch_calls.clone(),
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    state
        .ownership
        .insert(session_id.clone(), runtime.clone())
        .await;

    // Race case: mark_deleting happens while session_switch_leaf waits on the backend lock.
    let held = runtime.backend.lock().await;
    let state_bg = state.clone();
    let sid_bg = session_id.clone();
    let eid_bg = entry.id.clone();
    let task = tokio::spawn(async move {
        session_switch_leaf(
            &state_bg,
            &Request::new(1, methods::SESSION_SWITCH_LEAF).with_params(json!({
                "session_id": sid_bg,
                "entry_id": eid_bg
            })),
        )
        .await
    });
    tokio::task::yield_now().await;
    runtime.shared.mark_deleting();
    drop(held);

    let err = task
        .await
        .unwrap()
        .expect_err("deleting session must reject switch_leaf");
    assert_eq!(err.code, error_codes::SESSION_NOT_FOUND);
    assert_eq!(switch_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Already deleted case also rejects without touching backend.
    runtime.shared.mark_deleted();
    let deleted_err = session_switch_leaf(
        &state,
        &Request::new(2, methods::SESSION_SWITCH_LEAF).with_params(json!({
            "session_id": session_id,
            "entry_id": entry.id
        })),
    )
    .await
    .expect_err("deleted session must reject switch_leaf");
    assert_eq!(deleted_err.code, error_codes::SESSION_NOT_FOUND);
    assert_eq!(switch_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn session_fork_and_switch_leaf_reject_revision_bump_under_backend_lock() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let entry = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("anchor"),
            },
        )
        .unwrap();
    let initial_rev = store.load(&session_id).unwrap().commit_seq.as_u64();
    let (outbound, _rx) = tokio::sync::mpsc::channel(8);
    let config = crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(
        dir.path().join("blobs"),
    )))
    .with_store(store.clone());
    let factory: crate::backend::BackendFactory =
        Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let runtime = Arc::new(SessionRuntime {
        shared: Arc::new(crate::runtime::RuntimeShared::new(
            session_id.clone(),
            store.clone(),
            outbound,
            8,
        )),
        backend: tokio::sync::Mutex::new(Box::new(SwitchLeafGuardBackend {
            session_id: session_id.clone(),
            store: store.clone(),
            switch_calls: calls.clone(),
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    state
        .ownership
        .insert(session_id.clone(), runtime.clone())
        .await;

    // Test session_switch_leaf: bump revision while waiting for backend lock.
    let held = runtime.backend.lock().await;
    let s_bg = state.clone();
    let sid_bg = session_id.clone();
    let eid_bg = entry.id.clone();
    let task = tokio::spawn(async move {
        session_switch_leaf(
            &s_bg,
            &Request::new(1, methods::SESSION_SWITCH_LEAF).with_params(json!({
                "session_id": sid_bg,
                "entry_id": eid_bg,
                "expected_revision": initial_rev
            })),
        )
        .await
    });
    tokio::task::yield_now().await;
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("concurrent-1"),
            },
        )
        .unwrap();
    drop(held);
    let err = task
        .await
        .unwrap()
        .expect_err("stale revision after lock must reject switch_leaf");
    assert_eq!(err.code, error_codes::CONFLICT);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Test session_fork: bump revision while waiting for backend lock.
    let mid_rev = store.load(&session_id).unwrap().commit_seq.as_u64();
    let held = runtime.backend.lock().await;
    let s_bg = state.clone();
    let sid_bg = session_id.clone();
    let task = tokio::spawn(async move {
        session_fork(
            &s_bg,
            &Request::new(2, methods::SESSION_FORK).with_params(json!({
                "session_id": sid_bg,
                "expected_revision": mid_rev
            })),
        )
        .await
    });
    tokio::task::yield_now().await;
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("concurrent-2"),
            },
        )
        .unwrap();
    drop(held);
    let err = task
        .await
        .unwrap()
        .expect_err("stale revision after lock must reject fork");
    assert_eq!(err.code, error_codes::CONFLICT);
}

#[tokio::test]
async fn wake_queued_during_switch_leaf_promotes_to_turn_on_completion() {
    struct WakePromotingSwitchBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        switch_entered: Arc<tokio::sync::Notify>,
        release_switch: Arc<tokio::sync::Notify>,
        wake_ran: Arc<tokio::sync::Notify>,
        wake_inputs: Arc<std::sync::Mutex<Vec<crate::backend::WakeInput>>>,
    }

    #[async_trait::async_trait]
    impl crate::facets::ControlFacet for WakePromotingSwitchBackend {
        async fn switch_leaf(
            &mut self,
            _entry_id: &str,
            _summarize: bool,
        ) -> Result<Option<String>, LoomError> {
            self.switch_entered.notify_one();
            self.release_switch.notified().await;
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl crate::backend::SessionBackend for WakePromotingSwitchBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn loom_core::PermissionBroker>>) {
        }
        fn steering_handle(&self) -> Box<dyn crate::backend::SteerSink> {
            Box::new(NullSteer)
        }
        fn control_facet(&self) -> Option<&dyn crate::facets::ControlFacet> {
            Some(self)
        }
        fn control_facet_mut(&mut self) -> Option<&mut dyn crate::facets::ControlFacet> {
            Some(self)
        }
        fn take_wake_inputs(&mut self) -> Vec<crate::backend::WakeInput> {
            std::mem::take(&mut *self.wake_inputs.lock().unwrap())
        }
        async fn run_turn(
            &mut self,
            _input: loom_core::AgentInput,
            _cancel: loom_core::CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
        ) -> Result<loom_core::AgentEndReason, LoomError> {
            Ok(loom_core::AgentEndReason::Completed)
        }
        async fn run_wake_turn(
            &mut self,
            _input: loom_core::AgentInput,
            _cancel: loom_core::CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
        ) -> Result<loom_core::AgentEndReason, LoomError> {
            self.wake_ran.notify_one();
            Ok(loom_core::AgentEndReason::Completed)
        }
        async fn compact(
            &mut self,
            _cancel: loom_core::CancellationToken,
        ) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let entry = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("anchor"),
            },
        )
        .unwrap();
    let (outbound, _rx) = tokio::sync::mpsc::channel(16);
    let config = crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(
        dir.path().join("blobs"),
    )))
    .with_store(store.clone());
    let factory: crate::backend::BackendFactory =
        Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
    let switch_entered = Arc::new(tokio::sync::Notify::new());
    let release_switch = Arc::new(tokio::sync::Notify::new());
    let wake_ran = Arc::new(tokio::sync::Notify::new());
    let wake_inputs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let runtime = Arc::new(SessionRuntime {
        shared: Arc::new(crate::runtime::RuntimeShared::new(
            session_id.clone(),
            store.clone(),
            outbound,
            16,
        )),
        backend: tokio::sync::Mutex::new(Box::new(WakePromotingSwitchBackend {
            session_id: session_id.clone(),
            store,
            switch_entered: switch_entered.clone(),
            release_switch: release_switch.clone(),
            wake_ran: wake_ran.clone(),
            wake_inputs: wake_inputs.clone(),
        })),
        extension_ui: None,
        extensions_enabled: false,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: std::sync::Mutex::new(Vec::new()),
    });
    state
        .ownership
        .insert(session_id.clone(), runtime.clone())
        .await;

    let switch_state = state.clone();
    let switch_sid = session_id.clone();
    let switch_eid = entry.id.clone();
    let switch_task = tokio::spawn(async move {
        session_switch_leaf(
            &switch_state,
            &Request::new(1, methods::SESSION_SWITCH_LEAF).with_params(json!({
                "session_id": switch_sid,
                "entry_id": switch_eid
            })),
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), switch_entered.notified())
        .await
        .expect("switch_leaf entered backend");

    // Simulate a wake input arriving while BranchOp holds the exclusive slot.
    {
        let mut rt_state = runtime.shared.state.lock().await;
        assert_eq!(
            rt_state.exclusive_op_kind(),
            Some(crate::runtime::ExclusiveOpKind::BranchOp)
        );
        rt_state.follow_ups.push_back(crate::runtime::QueuedTurn {
            turn_id: "wake-during-switch".to_string(),
            input: loom_core::AgentInput::text("wake now"),
            wake: true,
            entry_backed: false,
        });
        runtime.shared.sync_user_input_pending(&rt_state);
    }
    assert!(
        runtime
            .shared
            .user_input_pending
            .load(std::sync::atomic::Ordering::SeqCst)
    );

    release_switch.notify_one();
    switch_task
        .await
        .unwrap()
        .expect("switch_leaf must succeed");

    tokio::time::timeout(std::time::Duration::from_secs(2), wake_ran.notified())
        .await
        .expect("queued wake input must be promoted to a turn once switch_leaf completes");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let idle = runtime.shared.state.lock().await.is_idle();
            if idle {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("promoted wake turn finishes");
    assert!(
        !runtime
            .shared
            .user_input_pending
            .load(std::sync::atomic::Ordering::SeqCst),
        "user_input_pending must clear after promoted wake turn runs"
    );
}
