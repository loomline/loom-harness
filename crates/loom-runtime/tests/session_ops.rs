mod session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_compaction::CompactionHandler;
use loom_core::{
    AgentEndReason, CancellationToken, CompactionTrigger, LoomError, ModelEvent, PermissionMode,
};
use loom_runtime::{CompactionSettings, RuntimeHooks};
use loom_session::{EntryKind, Summarizer};
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_support::{TestEnv, bypass_config};

struct StubSummarizer;

#[async_trait]
impl Summarizer for StubSummarizer {
    async fn summarize(&self, _messages: &[loom_core::Message]) -> Result<String, LoomError> {
        Ok("compaction summary".to_string())
    }
}

struct CountingCompactionHandler {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl CompactionHandler for CountingCompactionHandler {
    async fn compact(
        &self,
        _trigger: CompactionTrigger,
    ) -> Result<Option<Vec<loom_core::Message>>, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }
}

fn text_events(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(loom_core::Message::assistant_text(
        text,
    ))]
}

#[tokio::test]
async fn metadata_prefix_and_tree_helpers_append_entries() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![text_events("ok")]));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        RuntimeHooks::new(),
    );
    session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    assert_eq!(session.session_name().unwrap(), None);
    let name_entry = session.set_session_name("alpha").unwrap();
    assert!(!name_entry.is_empty());
    assert_eq!(session.session_name().unwrap().as_deref(), Some("alpha"));
    session.set_session_name("beta").unwrap();
    assert_eq!(session.session_name().unwrap().as_deref(), Some("beta"));
    session.clear_session_name().unwrap();
    assert_eq!(session.session_name().unwrap(), None);

    assert!(session.session_labels().unwrap().is_empty());
    session.add_session_label("one").unwrap();
    session.add_session_label("two").unwrap();
    assert_eq!(session.session_labels().unwrap(), vec!["one", "two"]);
    session.remove_session_label("one").unwrap();
    assert_eq!(session.session_labels().unwrap(), vec!["two"]);

    assert!(session.session_metadata("host").unwrap().is_empty());
    session
        .set_session_metadata("host", "k", json!({"n": 1}))
        .unwrap();
    assert_eq!(
        session.session_metadata("host").unwrap().get("k"),
        Some(&json!({"n": 1}))
    );
    session.remove_session_metadata("host", "k").unwrap();
    assert!(session.session_metadata("host").unwrap().is_empty());

    let tree = session.tree().unwrap();
    assert!(tree.leaf.is_some());
    assert!(!tree.active_path.is_empty());
    assert_eq!(tree.leaf, tree.active_path.last().cloned());
    assert!(
        tree.nodes
            .iter()
            .any(|node| node.on_path && node.kind == "message")
    );
    assert!(
        tree.nodes
            .iter()
            .any(|node| node.kind == "session_metadata")
    );
}

#[tokio::test]
async fn branch_switch_and_fork_use_session_layer_and_summarizer() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_events("first reply"),
        text_events("second reply"),
    ]));
    let options = env.options().with_summarizer(Arc::new(StubSummarizer));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        bypass_config("gpt-4o-mini"),
        env.resolved(&bypass_config("gpt-4o-mini"), "gpt-4o-mini"),
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    session
        .run_turn("first", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    session
        .run_turn("second", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let entries = env.store.entries(session.session_id()).unwrap();
    let first_user_id = entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == loom_core::Role::User => {
                Some(entry.id.clone())
            }
            _ => None,
        })
        .unwrap();

    let summary = session.fork(&first_user_id).await.unwrap();
    assert_eq!(summary.as_deref(), Some("compaction summary"));
    let entries = env.store.entries(session.session_id()).unwrap();
    assert!(entries.iter().any(|entry| matches!(
        &entry.kind,
        EntryKind::BranchSummary { summary, .. } if summary == "compaction summary"
    )));
    let projected = session.project().unwrap();
    assert!(projected.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, loom_core::ContentBlock::Text { text } if text.contains("compaction summary")))
    }));

    let summary = session.switch_leaf(&first_user_id, false).await.unwrap();
    assert!(summary.is_none());
    let latest = session.load_session().unwrap();
    assert_eq!(latest.leaf.as_deref(), Some(first_user_id.as_str()));
}

#[tokio::test]
async fn manual_compaction_appends_entry_and_honors_cancellation() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_events("first reply"),
        text_events("second reply"),
    ]));
    let options = env.options().with_summarizer(Arc::new(StubSummarizer));
    let mut config = bypass_config("gpt-4o-mini");
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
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
    for prompt in ["first", "second"] {
        session
            .run_turn(prompt, CancellationToken::new(), &mut |_| {})
            .await
            .unwrap();
    }
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(session.compact_with_cancel(true, cancel).await.is_err());
    assert!(session.compact(true).await.unwrap().is_some());
    let session_after = session.load_session().unwrap();
    let compaction = session_after
        .current_path()
        .unwrap()
        .into_iter()
        .find(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
        .cloned()
        .expect("compaction entry");
    assert!(matches!(compaction.kind, EntryKind::Compaction { .. }));
    let projected = session.project().unwrap();
    assert!(projected.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, loom_core::ContentBlock::Text { text } if text.contains("compaction summary")))
    }));
    assert!(session.compact(true).await.unwrap().is_none());
}

#[tokio::test]
async fn plan_and_permission_mode_setters_validate() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        RuntimeHooks::new(),
    );
    assert!(!session.is_plan_mode());
    assert!(session.set_plan_mode(true).is_err());
    assert!(session.set_plan_mode(false).is_ok());
    assert!(
        session
            .set_permission_mode(PermissionMode::new("custom-mode"))
            .is_err()
    );
    assert_eq!(session.permission_mode().as_str(), "bypass");
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::DONT_ASK))
        .unwrap();
    assert_eq!(session.permission_mode().as_str(), "dont-ask");

    let error = session.switch_model("   ").unwrap_err();
    assert!(!error.to_string().is_empty());
}

#[tokio::test]
async fn explicit_compaction_handler_is_used_by_middleware_configuration() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![text_events("ok")]));
    let calls = Arc::new(AtomicUsize::new(0));
    let hooks = RuntimeHooks::new().with_compaction_handler(Arc::new(CountingCompactionHandler {
        calls: calls.clone(),
    }));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        hooks,
    );
    let reason = session
        .run_turn("hi", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn run_command_expands_skill_with_directory_and_args() {
    let env = TestEnv::new();
    let skill_dir = env.config_dir.join("skills").join("review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review\n---\nCheck scripts/check.sh.\n",
    )
    .unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        RuntimeHooks::new(),
    );
    let expected_dir = std::fs::canonicalize(&skill_dir).unwrap();
    let expanded = session.run_command("review", "src/main.rs").await.unwrap();
    assert!(
        expanded.contains(&format!("Skill directory: {}", expected_dir.display())),
        "{expanded}"
    );
    assert!(expanded.contains("Check scripts/check.sh."), "{expanded}");
    assert!(
        expanded.ends_with("\n\nArguments:\nsrc/main.rs"),
        "{expanded}"
    );
}
