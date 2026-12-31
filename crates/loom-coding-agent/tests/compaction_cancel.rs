use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_coding_agent::config::{CompactionSettings, Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, ProviderSummarizer};
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, LoomError, Message, ModelEvent, ModelParams,
    ModelProvider, ModelRequest, ModelStream, Role, ThinkingConfig, ToolChoice,
};
use loom_session::{EntryKind, Summarizer};
use loom_testing::ScriptedProvider;
use serde_json::json;
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::text(text),
    ]))]
}

fn make_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
}

#[tokio::test]
async fn provider_summarizer_sanitizes_model_params() {
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("summary")]));
    let mut extra = serde_json::Map::new();
    extra.insert("custom".to_string(), json!({"enabled": true}));
    let params = ModelParams {
        max_tokens: Some(1024),
        temperature: Some(0.2),
        thinking: Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(512),
        }),
        response_schema: Some(json!({"type": "object"})),
        top_p: Some(0.9),
        stop: Some(vec!["STOP".to_string()]),
        tool_choice: Some(ToolChoice::Tool {
            name: "final_answer".to_string(),
        }),
        extra: Some(extra),
    };
    let summarizer = ProviderSummarizer::new(provider.clone(), "test-model", params.clone());

    let summary = summarizer.summarize(&[Message::user("hi")]).await.unwrap();
    assert_eq!(summary, "summary");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].tools.is_empty());
    let sent = &requests[0].params;
    assert_eq!(sent.tool_choice, None);
    assert_eq!(sent.response_schema, None);
    assert_eq!(sent.stop, None);
    assert_eq!(sent.extra, None);
    assert_eq!(sent.max_tokens, Some(1024));
    assert_eq!(sent.temperature, Some(0.2));
    assert_eq!(sent.thinking, params.thinking);
    assert_eq!(sent.top_p, Some(0.9));
}

struct BlockingProvider {
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl ModelProvider for BlockingProvider {
    fn name(&self) -> &str {
        "blocking"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let cancel = request.attempt.cancel.clone();
        self.requests.lock().unwrap().push(request);
        Box::pin(futures::stream::once(async move {
            cancel.cancelled().await;
            ModelEvent::Error(LoomError::cancel())
        }))
    }
}

async fn wait_for_request(requests: &Arc<Mutex<Vec<ModelRequest>>>) {
    loop {
        if !requests.lock().unwrap().is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn threshold_config() -> Config {
    let mut config = test_config();
    config.models.get_mut("test-model").unwrap().context_window = Some(4);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    config
}

/// Seed two completed turns directly in the store and return the first user
/// entry id.
fn seed_two_turns(session: &CodingSession, _workspace: &std::path::Path) -> String {
    let store = session.store();
    let id = session.session_id().to_string();
    let mut first_user = None;
    for message in [
        Message::user("u1"),
        Message::assistant_text("a1"),
        Message::user("u2"),
        Message::assistant_text("a2"),
    ] {
        let entry = store.append(&id, EntryKind::Message { message }).unwrap();
        if first_user.is_none()
            && matches!(&entry.kind, EntryKind::Message { message } if message.role == Role::User)
        {
            first_user = Some(entry.id.clone());
        }
    }
    first_user.unwrap()
}

#[tokio::test]
async fn run_turn_cancels_pretoken_compaction_promptly() {
    let (_dir, workspace) = make_workspace();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(BlockingProvider {
        requests: requests.clone(),
    });
    let mut session = CodingSession::builder(&workspace)
        .config(threshold_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    seed_two_turns(&session, &workspace);

    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let requests_task = requests.clone();
    let waiter = tokio::spawn(async move {
        wait_for_request(&requests_task).await;
        cancel_task.cancel();
    });

    let mut events = Vec::new();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        session.run_turn("u3", cancel.clone(), &mut |event| {
            events.push(event.clone());
        }),
    )
    .await;
    waiter.abort();

    let result = result.expect("cancellation must abort pre-turn compaction promptly");
    assert_eq!(result.unwrap(), loom_core::AgentEndReason::Cancelled);
    assert!(events.iter().any(|event| matches!(
        event,
        loom_core::AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Cancelled
        }
    )));
    let loaded = session.load_session().unwrap();
    assert!(
        loaded.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Message { message }
                if message.role == Role::User
                    && message.content.iter().any(|block| matches!(
                        block,
                        ContentBlock::Text { text } if text == "u3"
                    ))
        )),
        "accepted user input must be persisted before compaction runs"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].attempt.cancel.is_cancelled(),
        "summarizer request must carry the turn cancellation token"
    );
}

#[tokio::test]
async fn compact_with_cancel_aborts_blocking_summarizer() {
    let (_dir, workspace) = make_workspace();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(BlockingProvider {
        requests: requests.clone(),
    });
    let mut session = CodingSession::builder(&workspace)
        .config(threshold_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    seed_two_turns(&session, &workspace);

    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let requests_task = requests.clone();
    let waiter = tokio::spawn(async move {
        wait_for_request(&requests_task).await;
        cancel_task.cancel();
    });
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        session.compact_with_cancel(true, cancel.clone()),
    )
    .await;
    waiter.abort();

    let result = result.expect("cancellation must abort compact promptly");
    let error = result.expect_err("expected cancellation");
    assert_eq!(error.kind, ErrorKind::Cancelled, "{error:?}");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].attempt.cancel.is_cancelled());
    assert!(
        !session
            .load_session()
            .unwrap()
            .entries
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
    );
}

#[tokio::test]
async fn fork_with_cancel_aborts_blocking_summarizer() {
    let (_dir, workspace) = make_workspace();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(BlockingProvider {
        requests: requests.clone(),
    });
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let first_user_id = seed_two_turns(&session, &workspace);
    let leaf_before = session.load_session().unwrap().leaf;

    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let requests_task = requests.clone();
    let waiter = tokio::spawn(async move {
        wait_for_request(&requests_task).await;
        cancel_task.cancel();
    });
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        session.fork_with_cancel(&first_user_id, cancel.clone()),
    )
    .await;
    waiter.abort();

    let result = result.expect("cancellation must abort fork summary promptly");
    let error = result.expect_err("expected cancellation");
    assert_eq!(error.kind, ErrorKind::Cancelled, "{error:?}");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].attempt.cancel.is_cancelled());
    assert_eq!(session.load_session().unwrap().leaf, leaf_before);
}

#[tokio::test]
async fn coding_compaction_handler_completes_committed_compaction_on_post_commit_cancel() {
    use loom_coding_agent::compaction::CodingCompactionHandler;
    use loom_compaction::{CompactionHandler, CompactionRequest};
    use loom_core::CompactionTrigger;
    use loom_session::{CompactionConfig, Session, SessionEntry, SessionStore, SessionSummary};
    use loom_testing::MemorySessionStore;

    struct PostCommitCancelStore {
        inner: Arc<dyn SessionStore>,
        armed: Mutex<Option<CancellationToken>>,
    }

    impl SessionStore for PostCommitCancelStore {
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
            let entry = self.inner.append(id, kind)?;
            if matches!(entry.kind, EntryKind::Compaction { .. })
                && let Some(cancel) = self.armed.lock().unwrap().take()
            {
                cancel.cancel();
            }
            Ok(entry)
        }
        fn append_from(
            &self,
            id: &str,
            parent_id: &loom_session::EntryId,
            kind: EntryKind,
        ) -> Result<SessionEntry, LoomError> {
            self.inner.append_from(id, parent_id, kind)
        }
        fn set_leaf(&self, id: &str, leaf: &loom_session::EntryId) -> Result<(), LoomError> {
            self.inner.set_leaf(id, leaf)
        }
        fn fork(&self, id: &str, entry_id: &loom_session::EntryId) -> Result<Session, LoomError> {
            self.inner.fork(id, entry_id)
        }
        fn append_transaction(
            &self,
            id: &str,
            decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
        ) -> Result<Option<SessionEntry>, LoomError> {
            let entry = self.inner.append_transaction(id, decide)?;
            if let Some(ref committed) = entry
                && matches!(committed.kind, EntryKind::Compaction { .. })
                && let Some(cancel) = self.armed.lock().unwrap().take()
            {
                cancel.cancel();
            }
            Ok(entry)
        }
    }

    struct StaticSummarizer;
    #[async_trait::async_trait]
    impl Summarizer for StaticSummarizer {
        async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
            Ok("coding summary".to_string())
        }
    }

    let base_store = Arc::new(MemorySessionStore::new());
    let store = Arc::new(PostCommitCancelStore {
        inner: base_store,
        armed: Mutex::new(None),
    });
    let session = store.create().unwrap();
    for msg in [
        Message::user("u1"),
        Message::assistant_text("a1"),
        Message::user("u2"),
        Message::assistant_text("a2"),
    ] {
        store
            .append(&session.id, EntryKind::Message { message: msg })
            .unwrap();
    }
    let mut cfg = CompactionConfig::new(1000);
    cfg.keep_turns = 1;
    let handler = CodingCompactionHandler::new(
        store.clone(),
        session.id.clone(),
        cfg,
        Arc::new(StaticSummarizer),
    );
    let cancel = CancellationToken::new();
    *store.armed.lock().unwrap() = Some(cancel.clone());

    let projected = handler
        .compact(CompactionRequest::new(CompactionTrigger::Manual, &cancel))
        .await
        .expect("committed CodingCompactionHandler compaction must return Ok on post-commit cancel")
        .expect("compacted projection must be returned");
    assert!(cancel.is_cancelled());
    assert!(projected.iter().any(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text.contains("coding summary")))
    }));
}
