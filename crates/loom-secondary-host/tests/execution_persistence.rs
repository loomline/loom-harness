//! Phase 1 secondary-host proof suite: zero `loom-coding-agent` dependency,
//! custom `SessionStore` passing `run_session_store_conformance`, custom
//! `HostStateBackend`, `ScopedArtifactFacade`, and zero-file/zero-lock
//! in-memory mode.

mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_artifacts::ScopedArtifactFacade;
use loom_core::{
    AgentEndReason, CancellationToken, CommitSeq, ContentBlock, ErrorKind, LoomError, Message,
    ModelEvent, StateDelta, StateKey, StateOperation, StateScope, Tool, ToolContext, ToolResult,
};
use loom_runtime::{HostStateBackend, RuntimeHooks, RuntimeSession, SessionOptions, SessionPaths};
use loom_session::{
    CommitReceipt, DurabilityLevel, EntryId, EntryKind, Session, SessionEntry, SessionStore,
    SessionSummary, WriterLease,
};
use loom_testing::{
    MemoryBlobStore, MemorySessionStore, ScriptedProvider, run_session_store_conformance,
};
use serde_json::{Value, json};
use support::{HostEnv, host_config};

/// Custom secondary-host `SessionStore` adapter demonstrating that an external
/// host can supply its own store implementation and pass the conformance suite.
struct CustomSecondarySessionStore {
    inner: MemorySessionStore,
}

impl CustomSecondarySessionStore {
    fn new() -> Self {
        Self {
            inner: MemorySessionStore::new(),
        }
    }
}

impl SessionStore for CustomSecondarySessionStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        self.inner.load(id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.inner.list()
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

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, leaf)
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(id, entry_id)
    }

    fn fork_and_append(
        &self,
        id: &str,
        entry_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        self.inner.fork_and_append(id, entry_id, kind)
    }

    fn fork_checked(
        &self,
        id: &str,
        expected_leaf: Option<&EntryId>,
        entry_id: &EntryId,
        kind: Option<EntryKind>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        self.inner.fork_checked(id, expected_leaf, entry_id, kind)
    }

    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        self.inner.append_transaction(id, decide)
    }

    fn supports_writer_leases(&self) -> bool {
        self.inner.supports_writer_leases()
    }

    fn acquire_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        self.inner.acquire_writer(id)
    }

    fn takeover_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        self.inner.takeover_writer(id)
    }

    fn release_writer(&self, lease: &WriterLease) -> Result<(), LoomError> {
        self.inner.release_writer(lease)
    }

    fn current_writer_epoch(&self, id: &str) -> Result<u64, LoomError> {
        self.inner.current_writer_epoch(id)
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

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
    }
}

struct SecondaryHostStateBackend {
    inner: Mutex<(BTreeMap<StateKey, Value>, BTreeMap<StateScope, CommitSeq>)>,
}

impl SecondaryHostStateBackend {
    fn new() -> Self {
        Self {
            inner: Mutex::new((BTreeMap::new(), BTreeMap::new())),
        }
    }
}

impl HostStateBackend for SecondaryHostStateBackend {
    fn get(&self, key: &StateKey) -> Result<Option<Value>, LoomError> {
        Ok(self.inner.lock().unwrap().0.get(key).cloned())
    }

    fn revision(&self, scope: StateScope) -> Result<CommitSeq, LoomError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .1
            .get(&scope)
            .copied()
            .unwrap_or(CommitSeq::ZERO))
    }

    fn commit_deltas(
        &self,
        scope: StateScope,
        expected_revision: CommitSeq,
        deltas: &[StateDelta],
    ) -> Result<CommitSeq, LoomError> {
        let mut guard = self.inner.lock().unwrap();
        let current = guard.1.get(&scope).copied().unwrap_or(CommitSeq::ZERO);
        if current != expected_revision {
            return Err(LoomError::stale_revision("host backend revision mismatch"));
        }
        for delta in deltas {
            match &delta.operation {
                StateOperation::Set(v) => {
                    guard.0.insert(delta.key.clone(), v.clone());
                }
                StateOperation::Delete => {
                    guard.0.remove(&delta.key);
                }
                _ => {}
            }
        }
        let next = current.next();
        guard.1.insert(scope, next);
        Ok(next)
    }
}

struct UserPreferenceTool;

#[async_trait]
impl Tool for UserPreferenceTool {
    fn name(&self) -> &str {
        "set_user_pref"
    }

    fn description(&self) -> &str {
        "writes a user-scoped state key"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        ctx.record_state_delta(StateDelta {
            key: StateKey::new(StateScope::User, "prefs", "locale"),
            operation: StateOperation::Set(json!("en-US")),
            base_revision: None,
        })
        .unwrap();
        ToolResult::text("preference stored")
    }
}

#[test]
fn custom_secondary_host_store_passes_conformance() {
    run_session_store_conformance(CustomSecondarySessionStore::new);
}

#[tokio::test]
async fn secondary_host_injects_custom_store_host_state_and_scoped_artifacts() {
    let env = HostEnv::new();
    let custom_store = Arc::new(CustomSecondarySessionStore::new());
    let host_state = Arc::new(SecondaryHostStateBackend::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let writer_facade = ScopedArtifactFacade::new(blobs.clone());
    let allowed = writer_facade
        .put_verified(b"secondary host artifact body".to_vec())
        .await
        .unwrap();
    let denied = writer_facade
        .put_verified(b"restricted blob".to_vec())
        .await
        .unwrap();

    let scoped_facade = Arc::new(
        ScopedArtifactFacade::new(blobs.clone())
            .with_allowlist([allowed.id.clone()])
            .with_max_page_bytes(9),
    );
    let page = scoped_facade.read_page(&allowed.id, 0, 50).await.unwrap();
    assert_eq!(page.content, "secondary");
    assert!(page.has_more);
    assert_eq!(
        scoped_facade
            .read_page(&denied.id, 0, 50)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Permission
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("u1", "set_user_pref", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("all set"))],
    ]));

    let options = env
        .options()
        .with_session_store(custom_store.clone())
        .with_blob_store(blobs)
        .with_host_state_backend(host_state.clone())
        .with_artifact_facade(scoped_facade)
        .without_extensions();

    let mut session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider),
        options,
        RuntimeHooks::new().with_base_tools(vec![Arc::new(UserPreferenceTool) as Arc<dyn Tool>]),
    );

    let reason = session
        .run_turn("update pref", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        host_state
            .get(&StateKey::new(StateScope::User, "prefs", "locale"))
            .unwrap(),
        Some(json!("en-US"))
    );
}

#[tokio::test]
async fn disabled_durable_state_and_extensions_create_zero_files_or_locks() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let state_dir_name = "custom-host-state";

    let mem_store = Arc::new(MemorySessionStore::new());
    let mem_blobs = Arc::new(MemoryBlobStore::new());
    let paths = SessionPaths::new(&workspace, state_dir_name);
    let config = host_config("host-model", Some("bypass"));
    let env = HostEnv::new();
    let resolved = env.resolved(&config, "host-model");
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("memory-only reply"),
    )]]));

    let options = SessionOptions::new()
        .with_session_store(mem_store)
        .with_blob_store(mem_blobs)
        .with_acquire_writer_lease(false)
        .without_extensions();

    let mut session = RuntimeSession::new(
        paths,
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    let reason = session
        .run_turn("hi", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(session.writer_lease().is_none());

    // Zero files or lock files created inside the workspace state directory.
    assert!(
        !workspace.join(state_dir_name).exists(),
        "in-memory host mode must not create state directory or lock files"
    );
    let entries: Vec<_> = std::fs::read_dir(&workspace).unwrap().collect();
    assert!(
        entries.is_empty(),
        "in-memory host mode must leave workspace untouched"
    );
}

#[tokio::test]
async fn secondary_host_non_main_branch_turn_and_metadata_survive_reload() {
    for acquire_lease in [true, false] {
        let env = HostEnv::new();
        let custom_store = Arc::new(CustomSecondarySessionStore::new());
        let created = custom_store.create().unwrap();
        let sid = created.id;
        let m1 = custom_store
            .append(
                &sid,
                EntryKind::Message {
                    message: Message::user("shared root"),
                },
            )
            .unwrap();
        let m2 = custom_store
            .append(
                &sid,
                EntryKind::Message {
                    message: Message::assistant_text("main-head"),
                },
            )
            .unwrap();
        let feature_seed = custom_store
            .commit_batch(
                &sid,
                None,
                "feature",
                vec![EntryKind::Message {
                    message: Message::assistant_text("feature-base"),
                }],
                Some(&m1.id),
                None,
                DurabilityLevel::Process,
            )
            .unwrap();
        let f1_id = feature_seed.entries[0].id.clone();
        let baseline_commits = custom_store.load(&sid).unwrap().commits.len();

        let host_state = Arc::new(SecondaryHostStateBackend::new());
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Message(Message::assistant(vec![
                ContentBlock::tool_call("u1", "set_user_pref", json!({})),
            ]))],
            vec![ModelEvent::Message(Message::assistant_text(
                "feature-answer",
            ))],
        ]));
        let config = host_config("host-model", Some("bypass"));
        let resolved = env.resolved(&config, "host-model");
        let options = env
            .options()
            .with_session_store(custom_store.clone())
            .with_host_state_backend(host_state)
            .with_acquire_writer_lease(acquire_lease)
            .without_extensions();

        let mut session = RuntimeSession::resume(
            env.paths(),
            config.clone(),
            resolved.clone(),
            &sid,
            Some(provider),
            options.clone(),
            RuntimeHooks::new()
                .with_base_tools(vec![Arc::new(UserPreferenceTool) as Arc<dyn Tool>]),
        )
        .unwrap();
        assert_eq!(session.branch_id(), "feature");

        let reason = session
            .run_turn("feature question", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
        session
            .set_session_metadata("secondary", "branch", json!("feature"))
            .unwrap();

        let after_turn = custom_store.load(&sid).unwrap();
        assert_eq!(after_turn.branch_id, "feature");
        assert_eq!(
            after_turn.branches.get(loom_session::DEFAULT_BRANCH_ID),
            Some(&Some(m2.id.clone()))
        );
        for commit in &after_turn.commits[baseline_commits..] {
            assert_eq!(
                commit.branch_id, "feature",
                "acquire_lease={acquire_lease}: commit leaked off feature: {commit:?}"
            );
        }

        session.switch_leaf(&f1_id, false).await.unwrap();
        session
            .set_session_metadata("secondary", "switched", json!(true))
            .unwrap();
        drop(session);

        let reloaded = custom_store.load(&sid).unwrap();
        assert_eq!(reloaded.branch_id, "feature");
        assert_eq!(
            reloaded.branches.get(loom_session::DEFAULT_BRANCH_ID),
            Some(&Some(m2.id.clone()))
        );
        for commit in &reloaded.commits[baseline_commits..] {
            assert_eq!(commit.branch_id, "feature");
        }
        assert_eq!(
            loom_session::session_metadata_value(&reloaded, "secondary", "switched"),
            Some(json!(true))
        );
        assert_eq!(
            reloaded.project().unwrap(),
            vec![
                Message::user("shared root"),
                Message::assistant_text("feature-base"),
            ]
        );
    }
}
