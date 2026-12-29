use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::channel::oneshot;
use futures::executor::block_on;
use loom_core::{ErrorKind, LoomError, Message};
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
            "loom-session-compaction-race-test-{}-{}",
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

struct ReleaseSummarizer {
    started: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

impl ReleaseSummarizer {
    fn new() -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        (
            Self {
                started: Mutex::new(Some(started_tx)),
                release: Mutex::new(Some(release_rx)),
            },
            started_rx,
            release_tx,
        )
    }
}

#[async_trait]
impl Summarizer for ReleaseSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        if let Some(sender) = self.started.lock().unwrap().take() {
            let _ = sender.send(());
        }
        let receiver = self
            .release
            .lock()
            .unwrap()
            .take()
            .expect("release receiver");
        let _ = receiver.await;
        Ok("branch summary".into())
    }
}

#[test]
fn compaction_rejects_append_when_leaf_changes_while_summarizing() {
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
    let before = store.load(&session.id).unwrap();
    let root_entry_id = before.entries[0].id.clone();
    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(100)
    };
    let options = CompactionOptions {
        force: true,
        ..CompactionOptions::default()
    };
    let (summarizer, started, release) = ReleaseSummarizer::new();
    let cancel = loom_core::CancellationToken::new();
    let run = compact_session_with_options_and_cancel(
        &store,
        &session.id,
        &config,
        &summarizer,
        &options,
        &cancel,
    );
    let switch_store = store.clone();
    let switch_session = session.id.clone();
    let switch_branch = async move {
        let _ = started.await;
        switch_store.fork(&switch_session, &root_entry_id).unwrap();
        let _ = release.send(());
    };
    let (result, ()) = block_on(async { futures::future::join(run, switch_branch).await });

    let error = result.expect_err("compaction must not append onto a switched branch");
    assert_eq!(error.kind, ErrorKind::Session, "{error:?}");
    let after = store.load(&session.id).unwrap();
    assert!(
        !after
            .entries
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::Compaction { .. })),
        "no compaction entry may be appended after the branch changed"
    );
    after
        .project()
        .expect("current branch must stay projectable");
}
