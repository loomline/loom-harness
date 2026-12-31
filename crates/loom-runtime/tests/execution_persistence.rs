//! Fault-injection, single-writer fencing, state conflict/merge, idempotency,
//! and explicit recovery-mode integration tests for `RuntimeSession`.

mod session_support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, CommitSeq, ContentBlock, ErrorKind,
    ExecutionRef, InteractionResolution, LoomError, Message, ModelEvent, OperationIntentRecord,
    OperationOutcomeStatus, ReplaySafety, StateDelta, StateKey, StateOperation, StateScope,
    SuspensionRequest, Tool, ToolContext, ToolResult,
};
use loom_runtime::{
    ContinuationPolicy, HostStateBackend, RuntimeHooks, RuntimeSession, SuspensionResumePlan,
};
use loom_session::{
    CommitReceipt, DEFAULT_BRANCH_ID, DurabilityLevel, EntryId, EntryKind, InvocationEndStatus,
    Session, SessionEntry, SessionStore, SessionSummary, Summarizer, WriterLease,
    replay_branch_state,
};
use loom_testing::{MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use session_support::{TestEnv, bypass_config};

#[derive(Default)]
struct FaultState {
    fail_admission: AtomicBool,
    fail_intents: AtomicBool,
    fail_outcome_on_call: Mutex<Option<usize>>,
    outcome_commits: AtomicUsize,
    fail_state_delta: AtomicBool,
    intent_commits: AtomicUsize,
}

#[derive(Clone)]
struct FaultInjectingStore {
    inner: Arc<MemorySessionStore>,
    faults: Arc<FaultState>,
}

impl FaultInjectingStore {
    fn new(inner: Arc<MemorySessionStore>) -> Self {
        Self {
            inner,
            faults: Arc::new(FaultState::default()),
        }
    }

    fn check_entries(&self, entries: &[EntryKind]) -> Result<(), LoomError> {
        let has_admission = entries
            .iter()
            .any(|e| matches!(e, EntryKind::InvocationStarted { .. }));
        if has_admission && self.faults.fail_admission.load(Ordering::SeqCst) {
            return Err(LoomError::session("injected admission commit failure"));
        }

        let has_intent = entries
            .iter()
            .any(|e| matches!(e, EntryKind::OperationIntent { .. }));
        if has_intent {
            self.faults.intent_commits.fetch_add(1, Ordering::SeqCst);
            if self.faults.fail_intents.load(Ordering::SeqCst) {
                return Err(LoomError::session("injected intent commit failure"));
            }
        }

        let has_outcome = entries
            .iter()
            .any(|e| matches!(e, EntryKind::OperationOutcome { .. }));
        if has_outcome {
            let n = self.faults.outcome_commits.fetch_add(1, Ordering::SeqCst) + 1;
            if *self.faults.fail_outcome_on_call.lock().unwrap() == Some(n) {
                return Err(LoomError::session(format!(
                    "injected outcome commit failure on call {n}"
                )));
            }
        }

        let has_state = entries
            .iter()
            .any(|e| matches!(e, EntryKind::StateDelta { .. }));
        if has_state && self.faults.fail_state_delta.load(Ordering::SeqCst) {
            return Err(LoomError::session("injected state delta commit failure"));
        }

        Ok(())
    }
}

impl SessionStore for FaultInjectingStore {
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
        self.check_entries(std::slice::from_ref(&kind))?;
        self.inner.append(id, kind)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        self.check_entries(std::slice::from_ref(&kind))?;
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
        self.check_entries(std::slice::from_ref(&kind))?;
        self.inner.fork_and_append(id, entry_id, kind)
    }

    fn fork_checked(
        &self,
        id: &str,
        expected_leaf: Option<&EntryId>,
        entry_id: &EntryId,
        kind: Option<EntryKind>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        if let Some(kind) = &kind {
            self.check_entries(std::slice::from_ref(kind))?;
        }
        self.inner.fork_checked(id, expected_leaf, entry_id, kind)
    }

    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        let mut wrapped = |session: &Session| {
            let entry = decide(session)?;
            if let Some(kind) = &entry {
                self.check_entries(std::slice::from_ref(kind))?;
            }
            Ok(entry)
        };
        self.inner.append_transaction(id, &mut wrapped)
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
        self.check_entries(&entries)?;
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

struct CountingTool {
    name: &'static str,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "counts invocations"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolResult::text("ok")
    }
}

struct StateMutatingTool {
    name: &'static str,
    scope: StateScope,
    key: &'static str,
    mode: &'static str,
    value: Value,
}

#[async_trait]
impl Tool for StateMutatingTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "emits state deltas"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        let state_key = StateKey::new(self.scope, "test_ns", self.key);
        let op = match self.mode {
            "set" => StateOperation::Set(self.value.clone()),
            "append" => StateOperation::Append(vec![self.value.clone()]),
            "counter" => StateOperation::CounterAdd(self.value.as_i64().unwrap_or(1)),
            _ => StateOperation::Delete,
        };
        ctx.record_state_delta(StateDelta {
            key: state_key.clone(),
            operation: op,
            base_revision: None,
        })
        .unwrap();
        let seen = ctx.get_state(&state_key);
        ToolResult::text(seen.map_or_else(|| "none".to_string(), |v| v.to_string()))
    }
}

struct StaticSummarizer;

#[async_trait]
impl Summarizer for StaticSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        Ok("compacted summary".to_string())
    }
}

struct MemoryHostStateBackend {
    inner: Mutex<(BTreeMap<StateKey, Value>, BTreeMap<StateScope, CommitSeq>)>,
}

impl MemoryHostStateBackend {
    fn new() -> Self {
        Self {
            inner: Mutex::new((BTreeMap::new(), BTreeMap::new())),
        }
    }
}

impl HostStateBackend for MemoryHostStateBackend {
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
            return Err(LoomError::stale_revision(format!(
                "expected {expected_revision}, got {current}"
            )));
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

#[tokio::test]
async fn admission_failure_accepts_nothing_and_calls_no_model() {
    let env = TestEnv::new();
    let fault_store = Arc::new(FaultInjectingStore::new(Arc::clone(&env.store)));
    fault_store
        .faults
        .fail_admission
        .store(true, Ordering::SeqCst);

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("should never be called"),
    )]]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().with_session_store(fault_store.clone());

    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    let err = session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap_err();
    assert!(err.message.contains("admission commit failure"));
    assert_eq!(provider.requests().len(), 0);

    let loaded = env.store.load(session.session_id()).unwrap();
    assert!(loaded.project().unwrap().is_empty());
    assert!(
        !loaded
            .entries
            .iter()
            .any(|e| matches!(e.kind, EntryKind::InvocationStarted { .. }))
    );
}

#[tokio::test]
async fn intent_commit_failure_runs_zero_tools_and_fails_closed() {
    let env = TestEnv::new();
    let fault_store = Arc::new(FaultInjectingStore::new(Arc::clone(&env.store)));
    fault_store
        .faults
        .fail_intents
        .store(true, Ordering::SeqCst);

    let tool_calls = Arc::new(AtomicUsize::new(0));
    let tool = Arc::new(CountingTool {
        name: "side_effect",
        calls: tool_calls.clone(),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "side_effect", json!({})),
            ContentBlock::tool_call("c2", "side_effect", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("unreachable"))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().with_session_store(fault_store.clone());
    let hooks = RuntimeHooks::new().with_base_tools(vec![tool as Arc<dyn Tool>]);

    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        options,
        hooks,
    )
    .unwrap();

    let mut events = Vec::new();
    let reason = session
        .run_turn("go", CancellationToken::new(), &mut |e| {
            events.push(e.clone())
        })
        .await
        .unwrap();

    assert_eq!(reason, AgentEndReason::Error);
    assert_eq!(tool_calls.load(Ordering::SeqCst), 0);
    assert_eq!(provider.requests().len(), 1);
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Error { error } if error.message.contains("intent commit failure")
    )));
}

#[tokio::test]
async fn outcome_commit_failure_fails_closed_before_next_model_call() {
    let env = TestEnv::new();
    let fault_store = Arc::new(FaultInjectingStore::new(Arc::clone(&env.store)));
    *fault_store.faults.fail_outcome_on_call.lock().unwrap() = Some(1);

    let tool_calls = Arc::new(AtomicUsize::new(0));
    let tool = Arc::new(CountingTool {
        name: "op_tool",
        calls: tool_calls.clone(),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "op_tool", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text(
            "must never run",
        ))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().with_session_store(fault_store);
    let hooks = RuntimeHooks::new().with_base_tools(vec![tool as Arc<dyn Tool>]);

    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        options,
        hooks,
    )
    .unwrap();

    let mut events = Vec::new();
    let reason = session
        .run_turn("run", CancellationToken::new(), &mut |e| {
            events.push(e.clone())
        })
        .await
        .unwrap();

    assert_eq!(reason, AgentEndReason::Error);
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(provider.requests().len(), 1);
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Error { error } if error.message.contains("outcome commit failure")
    )));
}

#[tokio::test]
async fn sibling_outcome_persists_and_resume_load_closes_only_orphan() {
    let env = TestEnv::new();
    let created = env.store.create().unwrap();
    let session_id = created.id.clone();

    let inv_exec =
        ExecutionRef::new(&session_id, "runtime", "inv-crash").with_branch(Some(DEFAULT_BRANCH_ID));
    let op1 = inv_exec.for_operation("op-1");
    let op2 = inv_exec.for_operation("op-2");
    env.store
        .commit_batch(
            &session_id,
            None,
            DEFAULT_BRANCH_ID,
            vec![
                EntryKind::InvocationStarted {
                    execution: inv_exec.clone(),
                    parent_invocation_id: None,
                    root_invocation_id: "inv-crash".to_string(),
                    trigger: loom_core::ExecutionTrigger::UserInput,
                    client_request_id: None,
                },
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: op1.clone(),
                        tool_call_id: "c1".to_string(),
                        tool_name: "write_a".to_string(),
                        source_ordinal: 0,
                        attempt: 1,
                        argument_digest: "sha256:aaa".to_string(),
                        arguments: None,
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: op2.clone(),
                        tool_call_id: "c2".to_string(),
                        tool_name: "write_b".to_string(),
                        source_ordinal: 1,
                        attempt: 1,
                        argument_digest: "sha256:bbb".to_string(),
                        arguments: None,
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::ReplaySafe {
                            idempotency_key: "stable-key".to_string(),
                        },
                    },
                },
                // Sibling 1 settled before crash; sibling 2 has no outcome.
                EntryKind::OperationOutcome {
                    outcome: loom_core::OperationOutcomeRecord {
                        execution: op1,
                        tool_call_id: "c1".to_string(),
                        tool_name: "write_a".to_string(),
                        attempt: 1,
                        status: OperationOutcomeStatus::Completed,
                        result: Some(loom_core::ToolResult::text("done-a")),
                        error_kind: None,
                        artifacts: Vec::new(),
                        suspension: None,
                    },
                },
            ],
            None,
            None,
            DurabilityLevel::PowerLoss,
        )
        .unwrap();

    // Pure cold read acquires no lease and writes zero entries.
    let before_commits = env.store.load(&session_id).unwrap().commits.len();
    let snapshot = RuntimeSession::read_only(env.store.as_ref(), &session_id).unwrap();
    assert_eq!(snapshot.session.commits.len(), before_commits);
    assert_eq!(snapshot.session.writer_epoch, 0);

    // Cold resume_load closes ONLY op-2 as Interrupted { outcome_unknown: true }
    // and never calls the model.
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("continuation reply"),
    )]]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let (mut session, report) = RuntimeSession::resume_load(loom_runtime::ResumeLoadRequest {
        paths: env.paths(),
        config,
        resolved_model: resolved,
        session_id: session_id.clone(),
        provider: Some(provider.clone()),
        options: env.options(),
        hooks: RuntimeHooks::new(),
        takeover: false,
    })
    .unwrap();

    assert_eq!(report.closed_orphan_operations, vec!["op-2".to_string()]);
    assert_eq!(report.abandoned_invocation_id.as_deref(), Some("inv-crash"));
    assert_eq!(provider.requests().len(), 0);

    let after_resume = env.store.load(&session_id).unwrap();
    let outcomes: Vec<_> = after_resume
        .entries
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::OperationOutcome { outcome } => Some(outcome),
            _ => None,
        })
        .collect();
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0].status, OperationOutcomeStatus::Completed);
    assert_eq!(
        outcomes[1].status,
        OperationOutcomeStatus::Interrupted {
            outcome_unknown: true
        }
    );

    // Explicit continue_work closes abandoned invocation and links new invocation_id.
    let (cont_id, reason) = session
        .continue_work(
            ContinuationPolicy::default(),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_ne!(cont_id.invocation_id, "inv-crash");
    assert_eq!(cont_id.parent_invocation_id.as_deref(), Some("inv-crash"));
    assert_eq!(cont_id.root_invocation_id, "inv-crash");
    assert_eq!(provider.requests().len(), 1);

    let after_cont = env.store.load(&session_id).unwrap();
    assert!(after_cont.entries.iter().any(|e| matches!(
        &e.kind,
        EntryKind::InvocationEnded { execution, status: InvocationEndStatus::Interrupted, .. }
            if execution.invocation_id == "inv-crash"
    )));
}

#[tokio::test]
async fn single_writer_fencing_and_takeover_fences_previous_owner() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");

    let session1 = RuntimeSession::new(
        env.paths(),
        config.clone(),
        resolved.clone(),
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();
    let sid = session1.session_id().to_string();

    // Second unforced open must fail closed with session_active.
    let err = match RuntimeSession::resume(
        env.paths(),
        config.clone(),
        resolved.clone(),
        &sid,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options(),
        RuntimeHooks::new(),
    ) {
        Ok(_) => panic!("second writer must fail with session_active"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::Conflict);
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("session_active")
    );

    // Raw store unleased write while session1 holds lease must also fail.
    let raw_err = env
        .store
        .append(
            &sid,
            EntryKind::Message {
                message: Message::user("bypass"),
            },
        )
        .unwrap_err();
    assert_eq!(raw_err.kind, ErrorKind::Conflict);

    // Takeover fences session1.
    let (session2, report) = RuntimeSession::resume_load(loom_runtime::ResumeLoadRequest {
        paths: env.paths(),
        config,
        resolved_model: resolved,
        session_id: sid.clone(),
        provider: Some(Arc::new(ScriptedProvider::new(vec![]))),
        options: env.options(),
        hooks: RuntimeHooks::new(),
        takeover: true,
    })
    .unwrap();
    assert!(report.writer_epoch >= 2);
    assert_ne!(session1.writer_lease(), session2.writer_lease());

    let fenced = session1
        .commit_entries(
            vec![EntryKind::Message {
                message: Message::user("stale"),
            }],
            DurabilityLevel::Process,
        )
        .unwrap_err();
    assert_eq!(fenced.kind, ErrorKind::Conflict);
    assert_eq!(
        fenced
            .details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("writer_fenced")
    );
}

#[tokio::test]
async fn parallel_state_conflict_and_commutative_merge_survive_compaction() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");

    // 1. Concurrent Set on same key fails with state_conflict.
    let conflict_provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "set_a", json!({})),
            ContentBlock::tool_call("c2", "set_b", json!({})),
        ]),
    )]]));
    let mut conflict_session = RuntimeSession::new(
        env.paths(),
        config.clone(),
        resolved.clone(),
        Some(conflict_provider),
        env.options(),
        RuntimeHooks::new().with_base_tools(vec![
            Arc::new(StateMutatingTool {
                name: "set_a",
                scope: StateScope::Session,
                key: "shared",
                mode: "set",
                value: json!("a"),
            }) as Arc<dyn Tool>,
            Arc::new(StateMutatingTool {
                name: "set_b",
                scope: StateScope::Session,
                key: "shared",
                mode: "set",
                value: json!("b"),
            }),
        ]),
    )
    .unwrap();
    let mut events = Vec::new();
    let reason = conflict_session
        .run_turn("conflict", CancellationToken::new(), &mut |e| {
            events.push(e.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Error { error } if error.kind == ErrorKind::Conflict
    )));

    // 2. Concurrent Append & CounterAdd merge cleanly, persist, and survive compaction.
    let merge_provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("a1", "app_1", json!({})),
            ContentBlock::tool_call("a2", "app_2", json!({})),
            ContentBlock::tool_call("k1", "cnt_1", json!({})),
            ContentBlock::tool_call("k2", "cnt_2", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("merged"))],
    ]));
    let options = env.options().with_summarizer(Arc::new(StaticSummarizer));
    let mut merge_session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(merge_provider),
        options,
        RuntimeHooks::new().with_base_tools(vec![
            Arc::new(StateMutatingTool {
                name: "app_1",
                scope: StateScope::Session,
                key: "items",
                mode: "append",
                value: json!("x"),
            }) as Arc<dyn Tool>,
            Arc::new(StateMutatingTool {
                name: "app_2",
                scope: StateScope::Session,
                key: "items",
                mode: "append",
                value: json!("y"),
            }),
            Arc::new(StateMutatingTool {
                name: "cnt_1",
                scope: StateScope::Session,
                key: "count",
                mode: "counter",
                value: json!(2),
            }),
            Arc::new(StateMutatingTool {
                name: "cnt_2",
                scope: StateScope::Session,
                key: "count",
                mode: "counter",
                value: json!(5),
            }),
        ]),
    )
    .unwrap();
    let reason = merge_session
        .run_turn("merge", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    // Compact the session and verify durable StateDelta survives compaction.
    let _ = merge_session.compact(true).await.unwrap();
    let reloaded = env.store.load(merge_session.session_id()).unwrap();
    let (state, rev) = replay_branch_state(&reloaded).unwrap();
    assert!(rev.as_u64() > 0);
    assert_eq!(
        state.get(&StateKey::new(StateScope::Session, "test_ns", "items")),
        Some(&json!(["x", "y"]))
    );
    assert_eq!(
        state.get(&StateKey::new(StateScope::Session, "test_ns", "count")),
        Some(&json!(7))
    );
}

#[tokio::test]
async fn client_request_id_is_idempotent() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("once"))],
        vec![ModelEvent::Message(Message::assistant_text("duplicate"))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();

    let first = session
        .run_turn_with_request_id(
            "hello",
            Some("req-42".to_string()),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(first, AgentEndReason::Completed);

    let second = session
        .run_turn_with_request_id(
            "hello",
            Some("req-42".to_string()),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(second, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(session.project().unwrap().len(), 2);
}

#[tokio::test]
async fn suspension_resume_preserves_invocation_and_operation_identity() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();

    let args = json!({});
    let digest = loom_core::canonical_arguments_digest(&args);
    let op_exec = ExecutionRef::new(session.session_id(), "runtime", "inv-77")
        .with_branch(Some(session.branch_id()))
        .for_operation("op-confirm");
    session
        .commit_entries(
            vec![
                EntryKind::Message {
                    message: Message::assistant(vec![ContentBlock::tool_call(
                        "call-1",
                        "dangerous",
                        args,
                    )]),
                },
                EntryKind::SuspensionRecord {
                    execution: op_exec.clone(),
                    request: SuspensionRequest::ConfirmationRequired {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-1".to_string(),
                            tool_call_id: "call-1".to_string(),
                            operation_id: "op-confirm".to_string(),
                            attempt: 1,
                            remaining_timeout_ms: Some(5000),
                            argument_digest: Some(digest.clone()),
                            ..loom_core::SuspensionHeader::default()
                        },
                        tool_name: "dangerous".to_string(),
                        reason: "needs approval".to_string(),
                        suggestions: Vec::new(),
                        scope_options: Vec::new(),
                    },
                },
            ],
            DurabilityLevel::PowerLoss,
        )
        .unwrap();

    let plan: SuspensionResumePlan = session
        .prepare_suspension_resume("ix-1", InteractionResolution::approved())
        .unwrap();
    assert_eq!(plan.execution.invocation_id, "inv-77");
    assert_eq!(plan.operation_id, "op-confirm");
    assert_eq!(plan.next_attempt, 2);
    assert_eq!(plan.tool_call_id, "call-1");
    assert_eq!(plan.tool_name.as_deref(), Some("dangerous"));
    assert_eq!(plan.argument_digest.as_deref(), Some(digest.as_str()));

    // Resolving a second time fails closed with Conflict.
    let err = session
        .prepare_suspension_resume("ix-1", InteractionResolution::approved())
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Conflict);
}

#[tokio::test]
async fn app_user_writes_fail_closed_without_backend_and_succeed_with_backend() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");

    // Disabled backend -> fail closed.
    let provider_fail = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call("u1", "write_app", json!({}))]),
    )]]));
    let mut no_backend = RuntimeSession::new(
        env.paths(),
        config.clone(),
        resolved.clone(),
        Some(provider_fail),
        env.options(),
        RuntimeHooks::new().with_base_tools(vec![Arc::new(StateMutatingTool {
            name: "write_app",
            scope: StateScope::App,
            key: "theme",
            mode: "set",
            value: json!("dark"),
        }) as Arc<dyn Tool>]),
    )
    .unwrap();
    let mut events = Vec::new();
    let reason = no_backend
        .run_turn("set app", CancellationToken::new(), &mut |e| {
            events.push(e.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Error { error } if matches!(error.kind, ErrorKind::Config | ErrorKind::Permission)
    )));

    // Enabled backend -> commits cleanly.
    let backend = Arc::new(MemoryHostStateBackend::new());
    let provider_ok = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("u1", "write_app", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("saved"))],
    ]));
    let mut with_backend = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider_ok),
        env.options().with_host_state_backend(backend.clone()),
        RuntimeHooks::new().with_base_tools(vec![Arc::new(StateMutatingTool {
            name: "write_app",
            scope: StateScope::App,
            key: "theme",
            mode: "set",
            value: json!("dark"),
        }) as Arc<dyn Tool>]),
    )
    .unwrap();
    let reason = with_backend
        .run_turn("set app", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        backend
            .get(&StateKey::new(StateScope::App, "test_ns", "theme"))
            .unwrap(),
        Some(json!("dark"))
    );
}

#[tokio::test]
async fn invocation_state_is_not_persisted_across_turns() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("i1", "write_inv", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("turn1"))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("i2", "write_inv", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("turn2"))],
    ]));
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        env.options(),
        RuntimeHooks::new().with_base_tools(vec![Arc::new(StateMutatingTool {
            name: "write_inv",
            scope: StateScope::Invocation,
            key: "scratch",
            mode: "set",
            value: json!("ephemeral"),
        }) as Arc<dyn Tool>]),
    )
    .unwrap();
    assert_eq!(
        session
            .run_turn("t1", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(
        session
            .run_turn("t2", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    let loaded = env.store.load(session.session_id()).unwrap();
    assert!(
        !loaded
            .entries
            .iter()
            .any(|e| matches!(e.kind, EntryKind::StateDelta { .. })),
        "invocation-scoped state must never be persisted to canonical session log"
    );
}
