use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::channel::oneshot;
use futures::executor::block_on;
use loom_core::{CancellationToken, ErrorKind, LoomError, Message};
use loom_session::compaction::compact_session_with_options_and_cancel;
use loom_session::{
    CompactionConfig, CompactionOptions, EntryKind, FileSessionStore, SessionStore, Summarizer,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-cancellation-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct BlockingSummarizer {
    started: Mutex<Option<oneshot::Sender<()>>>,
}

impl BlockingSummarizer {
    fn new() -> (Self, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        (
            Self {
                started: Mutex::new(Some(tx)),
            },
            rx,
        )
    }
}

#[async_trait]
impl Summarizer for BlockingSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        if let Some(sender) = self.started.lock().unwrap().take() {
            let _ = sender.send(());
        }
        std::future::pending::<()>().await;
        unreachable!()
    }
}

#[test]
fn default_summarize_with_cancel_races_blocking_implementation() {
    let (summarizer, started) = BlockingSummarizer::new();
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let messages = [Message::user("hi")];
    let run = summarizer.summarize_with_cancel(&messages, &cancel);
    let trigger = async move {
        let _ = started.await;
        cancel_task.cancel();
    };
    let (result, _) = block_on(futures::future::join(run, trigger));
    match result {
        Err(error) => assert_eq!(error.kind, ErrorKind::Cancelled, "{error:?}"),
        Ok(summary) => panic!("expected cancellation, got summary {summary:?}"),
    }
}

#[test]
fn compact_with_cancel_returns_cancelled_without_appending() {
    let dir = TempDir::new();
    let store = FileSessionStore::new(dir.path.clone());
    let session = store.create().unwrap();
    for message in [
        Message::user("u1"),
        Message::assistant_text("a1"),
        Message::user("u2"),
        Message::assistant_text("a2"),
    ] {
        store
            .append(&session.id, EntryKind::Message { message })
            .unwrap();
    }
    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(100)
    };
    let (summarizer, started) = BlockingSummarizer::new();
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let options = CompactionOptions {
        force: true,
        ..CompactionOptions::default()
    };
    let run = compact_session_with_options_and_cancel(
        &store,
        &session.id,
        &config,
        &summarizer,
        &options,
        &cancel,
    );
    let trigger = async move {
        let _ = started.await;
        cancel_task.cancel();
    };
    let (result, _) = block_on(futures::future::join(run, trigger));
    let error = result.expect_err("expected cancellation");
    assert_eq!(error.kind, ErrorKind::Cancelled, "{error:?}");
    assert!(
        !store
            .load(&session.id)
            .unwrap()
            .entries
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
    );
}
