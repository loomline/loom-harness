use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use loom_core::{
    AgentEndReason, CancellationToken, CommitSeq, LoomError, Message, ModelEvent, TIMING_TARGET,
};
use loom_runtime::RuntimeHooks;
use loom_session::{
    CommitReceipt, DurabilityLevel, EntryId, EntryKind, Session, SessionEntry, SessionStore,
    SessionSummary, WriterLease,
};
use loom_testing::{MemorySessionStore, ScriptedProvider};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Dispatch, Event, Metadata, Subscriber};

use crate::session_support::{TestEnv, bypass_config};

#[derive(Debug, Clone, Default)]
struct CapturedTiming {
    turn: Option<u64>,
    session_id: Option<String>,
    invocation_id: Option<String>,
    ttft_ms: Option<u64>,
    stream_ms: Option<u64>,
    preflight_ms: Option<u64>,
    tool_exec_ms: Option<u64>,
    session_io_ms: Option<u64>,
}

impl Visit for CapturedTiming {
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "turn" => self.turn = Some(value),
            "ttft_ms" => self.ttft_ms = Some(value),
            "stream_ms" => self.stream_ms = Some(value),
            "preflight_ms" => self.preflight_ms = Some(value),
            "tool_exec_ms" => self.tool_exec_ms = Some(value),
            "session_io_ms" => self.session_io_ms = Some(value),
            _ => {}
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if let Ok(v) = u64::try_from(value) {
            self.record_u64(field, v);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "session_id" => self.session_id = Some(value.to_string()),
            "invocation_id" => self.invocation_id = Some(value.to_string()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "session_id" => {
                self.session_id = Some(format!("{value:?}").trim_matches('"').to_string());
            }
            "invocation_id" => {
                self.invocation_id = Some(format!("{value:?}").trim_matches('"').to_string());
            }
            _ => {}
        }
    }
}

struct SessionTimingCollector {
    next_id: AtomicU64,
    session_id: String,
    events: Mutex<Vec<CapturedTiming>>,
}

impl SessionTimingCollector {
    fn new(session_id: &str) -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            session_id: session_id.to_string(),
            events: Mutex::new(Vec::new()),
        })
    }

    fn events(&self) -> Vec<CapturedTiming> {
        self.events.lock().unwrap().clone()
    }
}

struct CollectorWrapper(Arc<SessionTimingCollector>);

impl Subscriber for CollectorWrapper {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == TIMING_TARGET || metadata.is_span()
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(self.0.next_id.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}
    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if event.metadata().target() != TIMING_TARGET {
            return;
        }
        let mut captured = CapturedTiming::default();
        event.record(&mut captured);
        if captured.session_id.as_deref() == Some(self.0.session_id.as_str()) {
            self.0.events.lock().unwrap().push(captured);
        }
    }

    fn enter(&self, _span: &Id) {}
    fn exit(&self, _span: &Id) {}
}

struct WithDispatch<F> {
    future: F,
    dispatch: Dispatch,
}

impl<F: Future + Unpin> Future for WithDispatch<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let dispatch = self.dispatch.clone();
        tracing::dispatcher::with_default(&dispatch, || Pin::new(&mut self.future).poll(cx))
    }
}

struct SlowSessionStore {
    inner: MemorySessionStore,
    delay: Duration,
}

impl SlowSessionStore {
    fn new(delay: Duration) -> Self {
        Self {
            inner: MemorySessionStore::new(),
            delay,
        }
    }
}

impl SessionStore for SlowSessionStore {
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
        std::thread::sleep(self.delay);
        self.inner.append(id, kind)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        std::thread::sleep(self.delay);
        self.inner.append_from(id, parent_id, kind)
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, leaf)
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(id, entry_id)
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
        std::thread::sleep(self.delay);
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

#[tokio::test]
async fn runtime_turn_emits_session_io_timing_for_secondary_host_subscriber() {
    let env = TestEnv::new();
    let options = env
        .options()
        .with_session_store(Arc::new(SlowSessionStore::new(Duration::from_millis(6))));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let mut config = bypass_config("gpt-4o-mini");
    config.model = Some("gpt-4o-mini".into());
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    let collector = SessionTimingCollector::new(session.session_id());
    let dispatch = Dispatch::new(CollectorWrapper(Arc::clone(&collector)));
    let reason = WithDispatch {
        future: Box::pin(session.run_turn("ping", CancellationToken::new(), &mut |_| {})),
        dispatch,
    }
    .await
    .unwrap();

    assert_eq!(reason, AgentEndReason::Completed);
    let captured = collector.events();

    let turn_ev = captured
        .iter()
        .find(|ev| ev.turn == Some(1))
        .expect("core turn timing event should be emitted");
    assert!(turn_ev.ttft_ms.is_some());
    assert!(turn_ev.ttft_ms.unwrap() <= turn_ev.stream_ms.unwrap());
    assert_eq!(turn_ev.preflight_ms, Some(0));
    assert_eq!(turn_ev.tool_exec_ms, Some(0));

    let io_ev = captured
        .iter()
        .find(|ev| ev.turn.is_none())
        .expect("session_io_ms timing event should be emitted");
    assert!(io_ev.invocation_id.is_some());
    let io_ms = io_ev.session_io_ms.expect("session_io_ms field missing");
    assert!(
        io_ms >= 5,
        "expected session_io_ms to reflect store write latency, got {io_ms}"
    );
}

#[tokio::test]
async fn runtime_turn_error_before_first_token_emits_session_io_and_absent_ttft() {
    let env = TestEnv::new();
    let options = env
        .options()
        .with_session_store(Arc::new(SlowSessionStore::new(Duration::from_millis(4))));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        LoomError::provider("upstream failure"),
    )]]));
    let mut config = bypass_config("gpt-4o-mini");
    config.model = Some("gpt-4o-mini".into());
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    let collector = SessionTimingCollector::new(session.session_id());
    let dispatch = Dispatch::new(CollectorWrapper(Arc::clone(&collector)));
    let reason = WithDispatch {
        future: Box::pin(session.run_turn("ping", CancellationToken::new(), &mut |_| {})),
        dispatch,
    }
    .await
    .unwrap();

    assert_eq!(reason, AgentEndReason::Error);
    let captured = collector.events();

    let turn_ev = captured
        .iter()
        .find(|ev| ev.turn == Some(1))
        .expect("core turn timing event should be emitted on error");
    assert_eq!(turn_ev.ttft_ms, None);

    let io_ev = captured
        .iter()
        .find(|ev| ev.turn.is_none())
        .expect("session_io_ms event should be emitted on error");
    assert!(io_ev.session_io_ms.unwrap_or(0) >= 3);
}
