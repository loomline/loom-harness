//! Integration tests verifying that `RuntimeSession` keeps turns, metadata,
//! model changes, forks, leaf switches, and session switches on the active
//! non-`main` branch without leaking writes back onto `main`.

mod session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, LoomError, Message, ModelEvent, StateDelta,
    StateKey, StateOperation, StateScope, Tool, ToolContext, ToolResult, Usage,
};
use loom_runtime::{
    RuntimeHooks, RuntimeSession,
    session::{RebuildHook, RebuildView},
};
use loom_session::{
    DEFAULT_BRANCH_ID, DurabilityLevel, EntryKind, FileSessionStore, SessionStore, Summarizer,
    project_client, project_model, replay_branch_state,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, bypass_config};

struct StateRecordingTool;

#[async_trait]
impl Tool for StateRecordingTool {
    fn name(&self) -> &str {
        "record_feature_state"
    }

    fn description(&self) -> &str {
        "records session-scoped state on the active branch"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        ctx.record_state_delta(StateDelta {
            key: StateKey::new(StateScope::Session, "branch_test", "visited"),
            operation: StateOperation::Set(json!("feature-tool-ran")),
            base_revision: None,
        })
        .unwrap();
        ToolResult::text("tool-done-on-feature")
    }
}

struct FixedSummarizer;

#[async_trait]
impl Summarizer for FixedSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        Ok("abandoned feature tail summary".to_string())
    }
}

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn seed_main_and_feature_branch(
    store: &dyn SessionStore,
    feature_branch: &str,
) -> (String, String, String, String) {
    let created = store.create().unwrap();
    let sid = created.id;
    let m1 = store
        .append(
            &sid,
            EntryKind::Message {
                message: Message::user("shared root"),
            },
        )
        .unwrap();
    let m2 = store
        .append(
            &sid,
            EntryKind::Message {
                message: Message::assistant_text("main-only answer"),
            },
        )
        .unwrap();
    let feature_receipt = store
        .commit_batch(
            &sid,
            None,
            feature_branch,
            vec![EntryKind::Message {
                message: Message::assistant_text("feature-seed"),
            }],
            Some(&m1.id),
            None,
            DurabilityLevel::PowerLoss,
        )
        .unwrap();
    let f1 = feature_receipt.entries[0].id.clone();
    (sid, m1.id, m2.id, f1)
}

#[tokio::test]
async fn resumed_non_main_branch_turn_persists_all_entries_on_same_branch() {
    let env = TestEnv::new();
    let file_store = Arc::new(FileSessionStore::new(env.workspace.join("sessions")));
    let (sid, _m1, main_head, _f1) = seed_main_and_feature_branch(file_store.as_ref(), "feature");
    let baseline_commits = file_store.load(&sid).unwrap().commits.len();

    let mut assistant_tool_call = Message::assistant(vec![ContentBlock::tool_call(
        "call-1",
        "record_feature_state",
        json!({}),
    )]);
    assistant_tool_call.usage = Some(Usage {
        input_tokens: 12,
        output_tokens: 5,
        ..Default::default()
    });
    let mut final_reply = Message::assistant_text("feature final answer");
    final_reply.usage = Some(Usage {
        input_tokens: 20,
        output_tokens: 8,
        ..Default::default()
    });

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(assistant_tool_call)],
        vec![ModelEvent::Message(final_reply)],
    ]));
    let mut config = bypass_config("gpt-4o-mini");
    config
        .providers
        .get_mut("openai")
        .unwrap()
        .models
        .push(loom_runtime::ProviderModelConfig {
            id: "gpt-4o".to_string(),
            context_window: Some(32_000),
            max_output_tokens: Some(4_000),
            supports_images: None,
            reasoning: None,
            prompt_caching: None,
            supports_tool_call: None,
            pricing: None,
            ..Default::default()
        });
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().with_session_store(file_store.clone());
    let hooks =
        RuntimeHooks::new().with_base_tools(vec![Arc::new(StateRecordingTool) as Arc<dyn Tool>]);

    let mut session = RuntimeSession::resume(
        env.paths(),
        config.clone(),
        resolved.clone(),
        &sid,
        Some(provider),
        options.clone(),
        hooks.clone(),
    )
    .unwrap();
    assert_eq!(session.branch_id(), "feature");

    let reason = session
        .run_turn("feature user prompt", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    session.set_session_name("Feature Work").unwrap();
    session.add_session_label("wip").unwrap();
    session
        .set_session_metadata("host", "ticket", json!("FEAT-42"))
        .unwrap();
    session.switch_model("gpt-4o").unwrap();

    drop(session);

    let reloaded_log = file_store.load(&sid).unwrap();
    assert_eq!(reloaded_log.branch_id, "feature");
    assert_eq!(
        reloaded_log.branches.get(DEFAULT_BRANCH_ID),
        Some(&Some(main_head.clone())),
        "main branch head must never move during feature turn or metadata writes"
    );
    assert_eq!(
        reloaded_log.branches.get("feature"),
        Some(&reloaded_log.leaf)
    );

    let new_commits = &reloaded_log.commits[baseline_commits..];
    assert!(!new_commits.is_empty());
    for commit in new_commits {
        assert_eq!(
            commit.branch_id, "feature",
            "every commit during feature turn/metadata must target feature: {commit:?}"
        );
    }

    let path = reloaded_log.current_path().unwrap();
    assert!(
        path.iter()
            .any(|e| matches!(e.kind, EntryKind::InvocationStarted { .. }))
    );
    assert!(
        path.iter()
            .any(|e| matches!(e.kind, EntryKind::OperationIntent { .. }))
    );
    assert!(
        path.iter()
            .any(|e| matches!(e.kind, EntryKind::OperationOutcome { .. }))
    );
    assert!(
        path.iter()
            .any(|e| matches!(e.kind, EntryKind::StateDelta { .. }))
    );
    assert!(
        path.iter()
            .any(|e| matches!(e.kind, EntryKind::Usage { .. }))
    );
    assert!(
        path.iter()
            .any(|e| matches!(e.kind, EntryKind::PromptSnapshot { .. }))
    );
    assert!(
        path.iter()
            .any(|e| matches!(e.kind, EntryKind::InvocationEnded { .. }))
    );
    assert!(
        path.iter().any(
            |e| matches!(e.kind, EntryKind::ModelChange { ref model, .. } if model == "gpt-4o")
        )
    );

    let model_proj = project_model(&reloaded_log).unwrap();
    assert_eq!(model_proj.branch_id, "feature");
    assert!(
        model_proj
            .messages
            .iter()
            .any(|m| message_text(m) == "feature-seed"),
        "feature context must remain in active projection"
    );
    assert!(
        model_proj
            .messages
            .iter()
            .any(|m| message_text(m) == "feature user prompt")
    );
    assert!(
        model_proj
            .messages
            .iter()
            .any(|m| message_text(m) == "feature final answer")
    );
    assert!(
        !model_proj
            .messages
            .iter()
            .any(|m| message_text(m) == "main-only answer"),
        "main-only history must not leak into feature projection"
    );

    let client_proj = project_client(&reloaded_log).unwrap();
    assert_eq!(client_proj.branch_id, "feature");
    let (replayed_state, _) = replay_branch_state(&reloaded_log).unwrap();
    assert_eq!(
        replayed_state.get(&StateKey::new(
            StateScope::Session,
            "branch_test",
            "visited"
        )),
        Some(&json!("feature-tool-ran"))
    );

    // Cold resume from disk must restore `feature` with full context and metadata.
    let resumed = RuntimeSession::resume(
        env.paths(),
        config,
        resolved,
        &sid,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        hooks,
    )
    .unwrap();
    assert_eq!(resumed.branch_id(), "feature");
    assert_eq!(
        resumed.session_name().unwrap().as_deref(),
        Some("Feature Work")
    );
    assert_eq!(resumed.session_labels().unwrap(), vec!["wip".to_string()]);
    assert_eq!(
        resumed.session_metadata("host").unwrap().get("ticket"),
        Some(&json!("FEAT-42"))
    );
    assert_eq!(resumed.project().unwrap(), model_proj.messages);
}

#[tokio::test]
async fn non_main_branch_fork_switch_leaf_and_session_switch_keep_branch_lockstep() {
    let env = TestEnv::new();
    let file_store = Arc::new(FileSessionStore::new(env.workspace.join("sessions")));
    let (sid1, _m1, main_head_1, f1_id) =
        seed_main_and_feature_branch(file_store.as_ref(), "feature");
    let (sid2, _m1_2, main_head_2, _f1_2) =
        seed_main_and_feature_branch(file_store.as_ref(), "experiment");
    let baseline_commits_1 = file_store.load(&sid1).unwrap().commits.len();
    let baseline_commits_2 = file_store.load(&sid2).unwrap().commits.len();

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text(
            "feature-t1-reply",
        ))],
        vec![ModelEvent::Message(Message::assistant_text(
            "feature-t2-reply",
        ))],
        vec![ModelEvent::Message(Message::assistant_text(
            "after-fork-reply-1",
        ))],
        vec![ModelEvent::Message(Message::assistant_text(
            "after-fork-reply-2",
        ))],
        vec![ModelEvent::Message(Message::assistant_text(
            "experiment-reply",
        ))],
        vec![ModelEvent::Message(Message::assistant_text(
            "fresh-main-reply",
        ))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env
        .options()
        .with_session_store(file_store.clone())
        .with_summarizer(Arc::new(FixedSummarizer));

    let mut session = RuntimeSession::resume(
        env.paths(),
        config,
        resolved,
        &sid1,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    assert_eq!(session.branch_id(), "feature");

    session
        .run_turn("feature-turn-1", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let after_t1 = file_store.load(&sid1).unwrap();
    let t1_leaf = after_t1.leaf.clone().expect("t1 leaf");

    session
        .run_turn("feature-turn-2", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    session
        .set_session_metadata("host", "phase", json!("before-fork"))
        .unwrap();

    // Fork back to t1_leaf on `feature`: summary + subsequent turn + metadata stay on `feature`.
    let summary = session.fork(&t1_leaf).await.unwrap();
    assert_eq!(summary.as_deref(), Some("abandoned feature tail summary"));
    assert_eq!(session.branch_id(), "feature");

    session
        .run_turn("after-fork-turn-1", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    session
        .run_turn("after-fork-turn-2", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    session
        .set_session_metadata("host", "phase", json!("after-fork"))
        .unwrap();

    // Compact while `feature` has > keep_turns completed turns so a real
    // EntryKind::Compaction is appended onto `feature` without touching `main`.
    let compacted = session
        .compact(true)
        .await
        .unwrap()
        .expect("compaction entry must be persisted on feature");
    assert!(matches!(compacted.kind, EntryKind::Compaction { .. }));
    assert_eq!(session.branch_id(), "feature");
    let after_compact = file_store.load(&sid1).unwrap();
    assert_eq!(after_compact.branch_id, "feature");
    assert_eq!(
        after_compact.branches.get(DEFAULT_BRANCH_ID),
        Some(&Some(main_head_1.clone()))
    );
    let compact_commit = after_compact.commits.last().expect("compaction commit");
    assert_eq!(compact_commit.branch_id, "feature");
    assert_eq!(compact_commit.record_ids, vec![compacted.id.clone()]);
    let compacted_proj = project_model(&after_compact).unwrap();
    assert_eq!(compacted_proj.branch_id, "feature");
    assert!(
        compacted_proj
            .messages
            .first()
            .is_some_and(|m| message_text(m).contains("[compaction summary]")),
        "compaction summary must project at head of feature branch"
    );

    // Switch leaf back to f1_id without summary and record metadata; still on `feature`.
    session.switch_leaf(&f1_id, false).await.unwrap();
    assert_eq!(session.branch_id(), "feature");
    session
        .set_session_metadata("host", "phase", json!("after-leaf-switch"))
        .unwrap();

    // Switch to second session on `experiment` branch; LeasedSessionStore must track `experiment`.
    session.switch_session(&sid2).await.unwrap();
    assert_eq!(session.branch_id(), "experiment");
    session
        .run_turn("experiment-prompt", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    session
        .set_session_metadata("host", "env", json!("exp"))
        .unwrap();

    // Reset to a brand-new session; branch switches back to `main`.
    let fresh_id = session.reset_to_new_session().unwrap();
    assert_eq!(session.branch_id(), DEFAULT_BRANCH_ID);
    session
        .run_turn("fresh-prompt", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    drop(session);

    // Verify session 1: every commit after seed stayed on `feature`, `main` untouched.
    let s1 = file_store.load(&sid1).unwrap();
    assert_eq!(s1.branch_id, "feature");
    assert_eq!(s1.branches.get(DEFAULT_BRANCH_ID), Some(&Some(main_head_1)));
    for commit in &s1.commits[baseline_commits_1..] {
        assert_eq!(
            commit.branch_id, "feature",
            "session 1 leaked commit: {commit:?}"
        );
    }
    assert_eq!(
        loom_session::session_metadata_value(&s1, "host", "phase"),
        Some(json!("after-leaf-switch"))
    );
    assert_eq!(
        s1.project().unwrap(),
        vec![
            Message::user("shared root"),
            Message::assistant_text("feature-seed"),
        ]
    );

    // Verify session 2: every commit after seed stayed on `experiment`, `main` untouched.
    let s2 = file_store.load(&sid2).unwrap();
    assert_eq!(s2.branch_id, "experiment");
    assert_eq!(s2.branches.get(DEFAULT_BRANCH_ID), Some(&Some(main_head_2)));
    for commit in &s2.commits[baseline_commits_2..] {
        assert_eq!(
            commit.branch_id, "experiment",
            "session 2 leaked commit: {commit:?}"
        );
    }
    assert!(
        s2.project()
            .unwrap()
            .iter()
            .any(|m| message_text(m) == "experiment-reply")
    );
    assert_eq!(
        loom_session::session_metadata_value(&s2, "host", "env"),
        Some(json!("exp"))
    );

    // Verify fresh session stayed on `main`.
    let fresh = file_store.load(&fresh_id).unwrap();
    assert_eq!(fresh.branch_id, DEFAULT_BRANCH_ID);
    assert!(
        fresh
            .commits
            .iter()
            .all(|commit| commit.branch_id == DEFAULT_BRANCH_ID)
    );
}

#[tokio::test]
async fn commit_batch_branch_switch_through_session_store_syncs_turn_writes() {
    let env = TestEnv::new();
    let file_store = Arc::new(FileSessionStore::new(env.workspace.join("sessions")));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("main-reply"))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-f1", "record_feature_state", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text(
            "feature-post-switch-reply",
        ))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().with_session_store(file_store.clone());
    let hooks =
        RuntimeHooks::new().with_base_tools(vec![Arc::new(StateRecordingTool) as Arc<dyn Tool>]);

    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap();
    let sid = session.session_id().to_string();

    session
        .run_turn("main prompt", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let before_switch = file_store.load(&sid).unwrap();
    let main_head = before_switch.leaf.clone().expect("main head");
    let root_id = before_switch.entries[0].id.clone();

    // Switch branches directly through `session.store().commit_batch(...)` while
    // `RuntimeSession` is still alive on `main`.
    session
        .store()
        .commit_batch(
            &sid,
            None,
            "feature",
            vec![EntryKind::Message {
                message: Message::user("feature-branch-seed"),
            }],
            Some(&root_id),
            None,
            DurabilityLevel::PowerLoss,
        )
        .unwrap();
    let commits_after_switch = file_store.load(&sid).unwrap().commits.len();

    // Subsequent turn + metadata writes must sync to `feature` with zero split-brain.
    let reason = session
        .run_turn(
            "feature-turn-after-store-switch",
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(session.branch_id(), "feature");
    session
        .set_session_metadata("host", "synced", json!(true))
        .unwrap();
    drop(session);

    let reloaded = file_store.load(&sid).unwrap();
    assert_eq!(reloaded.branch_id, "feature");
    assert_eq!(
        reloaded.branches.get(DEFAULT_BRANCH_ID),
        Some(&Some(main_head)),
        "main branch head must remain unchanged after switching via session.store().commit_batch"
    );
    for commit in &reloaded.commits[commits_after_switch..] {
        assert_eq!(
            commit.branch_id, "feature",
            "all turn/operation/metadata commits must land on feature: {commit:?}"
        );
    }
    let path = reloaded.current_path().unwrap();
    assert!(path.iter().any(|e| matches!(
        e.kind,
        EntryKind::InvocationStarted { ref execution, .. }
            if execution.branch_id.as_deref() == Some("feature")
    )));
    assert!(
        path.iter()
            .any(|e| matches!(e.kind, EntryKind::OperationIntent { .. }))
    );
    assert!(
        path.iter()
            .any(|e| matches!(e.kind, EntryKind::OperationOutcome { .. }))
    );
    assert!(path.iter().any(|e| matches!(
        e.kind,
        EntryKind::StateDelta { ref branch_id, .. } if branch_id == "feature"
    )));
    let proj = project_model(&reloaded).unwrap();
    assert!(
        proj.messages
            .iter()
            .any(|m| message_text(m) == "feature-post-switch-reply")
    );
    assert!(
        !proj
            .messages
            .iter()
            .any(|m| message_text(m) == "main-reply")
    );
}

struct FailingRebuildHook {
    fail_next: Arc<AtomicBool>,
}

impl RebuildHook for FailingRebuildHook {
    fn before_commit(&self, _view: &RebuildView<'_>) -> Result<(), LoomError> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(LoomError::config("injected rebuild rejection"));
        }
        Ok(())
    }
}

#[tokio::test]
async fn failed_switch_and_reset_rollback_preserve_non_main_branch() {
    let env = TestEnv::new();
    let file_store = Arc::new(FileSessionStore::new(env.workspace.join("sessions")));
    let (sid1, _m1, main_head_1, _f1) =
        seed_main_and_feature_branch(file_store.as_ref(), "feature");
    let (sid2, _m1_2, main_head_2, _f1_2) =
        seed_main_and_feature_branch(file_store.as_ref(), "other");
    let baseline_commits_1 = file_store.load(&sid1).unwrap().commits.len();
    let baseline_commits_2 = file_store.load(&sid2).unwrap().commits.len();

    let fail_next = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text(
            "after-failed-switch",
        ))],
        vec![ModelEvent::Message(Message::assistant_text(
            "after-failed-reset",
        ))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().with_session_store(file_store.clone());
    let hooks = RuntimeHooks::new().with_rebuild_hook(Arc::new(FailingRebuildHook {
        fail_next: Arc::clone(&fail_next),
    }));

    let mut session = RuntimeSession::resume(
        env.paths(),
        config,
        resolved,
        &sid1,
        Some(provider),
        options,
        hooks,
    )
    .unwrap();
    assert_eq!(session.branch_id(), "feature");

    // 1. Failing switch_session must roll back cleanly to sid1 on `feature`.
    fail_next.store(true, Ordering::SeqCst);
    let switch_err = session.switch_session(&sid2).await.unwrap_err();
    assert!(switch_err.message.contains("injected rebuild rejection"));
    assert_eq!(session.session_id(), sid1);
    assert_eq!(session.branch_id(), "feature");

    session
        .run_turn("post-failed-switch", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    session
        .set_session_metadata("host", "after_switch_rollback", json!(true))
        .unwrap();

    // 2. Failing reset_to_new_session must roll back cleanly to sid1 on `feature`.
    fail_next.store(true, Ordering::SeqCst);
    let reset_err = session.reset_to_new_session().unwrap_err();
    assert!(reset_err.message.contains("injected rebuild rejection"));
    assert_eq!(session.session_id(), sid1);
    assert_eq!(session.branch_id(), "feature");

    session
        .run_turn("post-failed-reset", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    session
        .set_session_metadata("host", "after_reset_rollback", json!(true))
        .unwrap();
    drop(session);

    let s1 = file_store.load(&sid1).unwrap();
    assert_eq!(s1.branch_id, "feature");
    assert_eq!(s1.branches.get(DEFAULT_BRANCH_ID), Some(&Some(main_head_1)));
    for commit in &s1.commits[baseline_commits_1..] {
        assert_eq!(commit.branch_id, "feature");
    }
    let s1_msgs = project_model(&s1).unwrap().messages;
    assert!(
        s1_msgs
            .iter()
            .any(|m| message_text(m) == "after-failed-switch")
    );
    assert!(
        s1_msgs
            .iter()
            .any(|m| message_text(m) == "after-failed-reset")
    );

    // Untouched target session `sid2` must have zero extra commits or branch changes.
    let s2 = file_store.load(&sid2).unwrap();
    assert_eq!(s2.branch_id, "other");
    assert_eq!(s2.commits.len(), baseline_commits_2);
    assert_eq!(s2.branches.get(DEFAULT_BRANCH_ID), Some(&Some(main_head_2)));
}
