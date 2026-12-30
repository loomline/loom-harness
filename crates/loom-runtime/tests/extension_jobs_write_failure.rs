//! Regression tests proving `RuntimeJobExecutor` never swallows started or
//! terminal write failures, never poisons `started_written`/`terminal_written`
//! on transient store errors, and tracks stable `branch_id` for idempotency.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use loom_core::{LoomError, Message, ModelEvent, ModelParams};
use loom_ext::abi::{AbiExecutionScope, JobService, ServiceError};
use loom_ext_host::{ExtensionRuntimeSettings, JobStatus, ScopedJobService};
use loom_runtime::{ModelRuntimeContext, RuntimeJobExecutor};
use loom_session::{EntryId, EntryKind, Session, SessionEntry, SessionStore, SessionSummary};
use loom_testing::{MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};

struct FlakyAppendStore {
    inner: Arc<MemorySessionStore>,
    fail_append: AtomicBool,
}

impl FlakyAppendStore {
    fn new(inner: Arc<MemorySessionStore>) -> Self {
        Self {
            inner,
            fail_append: AtomicBool::new(false),
        }
    }

    fn set_fail_append(&self, fail: bool) {
        self.fail_append.store(fail, Ordering::SeqCst);
    }
}

impl SessionStore for FlakyAppendStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, session_id: &str) -> Result<Session, LoomError> {
        self.inner.load(session_id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.inner.list()
    }

    fn append(&self, session_id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        if self.fail_append.load(Ordering::SeqCst) {
            return Err(LoomError::session("injected store append failure"));
        }
        self.inner.append(session_id, kind)
    }

    fn append_from(
        &self,
        session_id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        if self.fail_append.load(Ordering::SeqCst) {
            return Err(LoomError::session("injected store append failure"));
        }
        self.inner.append_from(session_id, parent_id, kind)
    }

    fn set_leaf(&self, session_id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(session_id, leaf)
    }

    fn fork(&self, session_id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(session_id, entry_id)
    }

    fn delete(&self, session_id: &str) -> Result<(), LoomError> {
        self.inner.delete(session_id)
    }
}

fn model_job_request(purpose: &str, idem_key: &str) -> Value {
    json!({
        "purpose": purpose,
        "idempotency_key": idem_key,
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "ping" }] }
        ]
    })
}

fn job_records(store: &dyn SessionStore, session_id: &str) -> Vec<Value> {
    store
        .load(session_id)
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::Custom {
                namespace: Some(ns),
                data,
            } if ns == "ext:jobs" => Some(data),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn failing_store_on_started_write_propagates_and_retries_cleanly() {
    let mem = Arc::new(MemorySessionStore::new());
    let flaky = Arc::new(FlakyAppendStore::new(Arc::clone(&mem)));
    let session = mem.create().unwrap();
    let session_id = session.id.clone();
    let expected_branch_id = session.branch_id.clone();

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("job-done"),
    )]]));
    let executor = Arc::new(RuntimeJobExecutor::new(
        Arc::clone(&flaky) as Arc<dyn SessionStore>,
        ExtensionRuntimeSettings::default(),
    ));
    executor.set_model_context(Some(ModelRuntimeContext {
        provider,
        model: "test-model".to_string(),
        params: ModelParams::default(),
        max_output_tokens: Some(128),
        execution: None,
    }));

    let service = ScopedJobService::new().with_runtime_handle(tokio::runtime::Handle::current());
    service.set_executor(executor);
    let scope = AbiExecutionScope::root(&session_id);

    // 1. Fail on started record append: submit must fail and NOT poison state.
    flaky.set_fail_append(true);
    let err = service
        .submit_model_job(
            &scope,
            "ext-jobs",
            1,
            model_job_request("work", "retry-key"),
        )
        .await
        .expect_err("started write failure must propagate");
    assert!(matches!(err, ServiceError::Internal(_)), "got {err:?}");
    assert!(err.to_string().contains("injected store append failure"));
    assert!(job_records(mem.as_ref(), &session_id).is_empty());

    // 2. Recover store and retry with same job_id/idempotency_key: must succeed cleanly.
    flaky.set_fail_append(false);
    let mut req = model_job_request("work", "retry-key");
    req["job_id"] = json!("job-retry");
    let job_id = service
        .submit_model_job(&scope, "ext-jobs", 1, req)
        .await
        .expect("retry after store recovery must succeed");
    assert_eq!(job_id, "job-retry");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(rec) = service.get_record(&session_id, &job_id)
            && rec.status == JobStatus::Completed
        {
            assert_eq!(rec.branch_id.as_deref(), Some(expected_branch_id.as_str()));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "job did not complete"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let records = job_records(mem.as_ref(), &session_id);
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[0]["status"], "started");
    assert_eq!(records[0]["branch_id"], expected_branch_id);
    assert_eq!(records[1]["status"], "completed");
    assert_eq!(records[1]["branch_id"], expected_branch_id);
}

#[tokio::test]
async fn failing_store_on_terminal_cancel_write_propagates_and_retries_cleanly() {
    let mem = Arc::new(MemorySessionStore::new());
    let flaky = Arc::new(FlakyAppendStore::new(Arc::clone(&mem)));
    let session = mem.create().unwrap();
    let session_id = session.id.clone();
    let expected_branch_id = session.branch_id.clone();

    struct PendingProvider;
    impl loom_core::ModelProvider for PendingProvider {
        fn name(&self) -> &str {
            "pending"
        }
        fn stream(&self, _req: loom_core::ModelRequest) -> loom_core::ModelStream {
            Box::pin(futures::stream::pending())
        }
    }

    let executor = Arc::new(RuntimeJobExecutor::new(
        Arc::clone(&flaky) as Arc<dyn SessionStore>,
        ExtensionRuntimeSettings::default(),
    ));
    executor.set_model_context(Some(ModelRuntimeContext {
        provider: Arc::new(PendingProvider),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        max_output_tokens: Some(128),
        execution: None,
    }));

    let service = ScopedJobService::new().with_runtime_handle(tokio::runtime::Handle::current());
    service.set_executor(executor);
    let scope = AbiExecutionScope::root(&session_id);

    let job_id = service
        .submit_model_job(&scope, "ext-jobs", 1, model_job_request("wait", "k-cancel"))
        .await
        .expect("started append succeeds");

    // Fail durable terminal write during cancel: error must surface and NOT
    // poison `terminal_written`.
    flaky.set_fail_append(true);
    let err = service
        .cancel_job(&scope, "ext-jobs", &job_id)
        .await
        .expect_err("terminal cancel write failure must propagate");
    assert!(matches!(err, ServiceError::Internal(_)), "got {err:?}");
    assert_eq!(job_records(mem.as_ref(), &session_id).len(), 1);

    // Recover store and retry cancel: terminal record now persists cleanly.
    flaky.set_fail_append(false);
    service
        .cancel_job(&scope, "ext-jobs", &job_id)
        .await
        .expect("cancel retry after store recovery must succeed");

    let records = job_records(mem.as_ref(), &session_id);
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[0]["status"], "started");
    assert_eq!(records[1]["status"], "cancelled");
    assert_eq!(records[1]["branch_id"], expected_branch_id);
}

#[tokio::test]
async fn idempotency_uses_stable_branch_id_across_turns() {
    let mem = Arc::new(MemorySessionStore::new());
    let session = mem.create().unwrap();
    let session_id = session.id.clone();

    mem.append(
        &session_id,
        EntryKind::Message {
            message: Message::user("turn 1"),
        },
    )
    .unwrap();

    struct PendingProvider;
    impl loom_core::ModelProvider for PendingProvider {
        fn name(&self) -> &str {
            "pending"
        }
        fn stream(&self, _req: loom_core::ModelRequest) -> loom_core::ModelStream {
            Box::pin(futures::stream::pending())
        }
    }

    let executor = Arc::new(RuntimeJobExecutor::new(
        Arc::clone(&mem) as Arc<dyn SessionStore>,
        ExtensionRuntimeSettings::default(),
    ));
    executor.set_model_context(Some(ModelRuntimeContext {
        provider: Arc::new(PendingProvider),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        max_output_tokens: Some(128),
        execution: None,
    }));

    let service = ScopedJobService::new().with_runtime_handle(tokio::runtime::Handle::current());
    service.set_executor(executor);
    let scope = AbiExecutionScope::root(&session_id);

    let first_id = service
        .submit_model_job(&scope, "ext-jobs", 1, model_job_request("bg", "stable-key"))
        .await
        .unwrap();

    // Advance branch head on the same logical branch_id.
    mem.append(
        &session_id,
        EntryKind::Message {
            message: Message::user("turn 2"),
        },
    )
    .unwrap();

    let second_id = service
        .submit_model_job(&scope, "ext-jobs", 1, model_job_request("bg", "stable-key"))
        .await
        .unwrap();
    assert_eq!(
        second_id, first_id,
        "idempotency must match on stable branch_id across turns on the same branch"
    );

    service.cancel_session(&session_id).await;
}
