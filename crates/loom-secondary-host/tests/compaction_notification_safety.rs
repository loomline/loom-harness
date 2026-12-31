//! Harness-only compaction safety test proving notification-safe cut boundaries
//! and non-thrashing compactions landing between `soft_limit` and `input_limit`
//! without `loom-coding-agent`.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_compaction::CompactionHandler;
use loom_core::{CompactionTrigger, ContentBlock, ErrorKind, LoomError, Message, Role};
use loom_runtime::RuntimeCompactionHandler;
use loom_runtime::context::RuntimeRequestProjector;
use loom_runtime::session::CompactionThrashState;
use loom_session::{
    CompactionConfig, EntryKind, ExtensionContentVisibility, SessionEntry, SessionStore,
    SubagentNotificationKind, Summarizer,
};
use loom_testing::MemorySessionStore;

struct FixedSizeSummarizer {
    summary_chars: usize,
}

#[async_trait]
impl Summarizer for FixedSizeSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        Ok("s".repeat(self.summary_chars))
    }
}

#[tokio::test]
async fn compaction_preserves_open_tool_span_with_notifications_and_avoids_false_thrash() {
    let store = Arc::new(MemorySessionStore::new());
    let sid = store.create().unwrap().id;

    let append = |kind| {
        store.append(&sid, kind).unwrap();
    };
    append(EntryKind::Message {
        message: Message::user(format!("initial request {}", "a".repeat(2_000))),
    });
    append(EntryKind::Message {
        message: Message::assistant_text("initial reply"),
    });
    append(EntryKind::Message {
        message: Message::user("follow-up"),
    });
    append(EntryKind::Message {
        message: Message::assistant(vec![ContentBlock::tool_call(
            "call-1",
            "fetch",
            serde_json::json!({}),
        )]),
    });
    append(EntryKind::SubagentNotification {
        child_session_id: "child-1".to_string(),
        kind: SubagentNotificationKind::Completed,
        text: "subagent update".repeat(40),
        definition: None,
        tool_use_id: None,
        usage: None,
    });
    append(EntryKind::TaskNotification {
        task_id: "task-1".to_string(),
        kind: "done".to_string(),
        text: "task update".repeat(40),
        summary: None,
        artifact_ref: None,
    });
    append(EntryKind::ExtensionContent {
        extension: "ext".to_string(),
        custom_type: "status".to_string(),
        visibility: ExtensionContentVisibility::ModelOnly,
        provenance: loom_core::MessageProvenance {
            source: "ext:ext".to_string(),
            trust: loom_core::ContextTrust::Untrusted,
            kind: "status".to_string(),
        },
        content: vec![ContentBlock::text("ext note".repeat(40))],
    });
    append(EntryKind::Message {
        message: Message::tool_results(vec![ContentBlock::tool_result(
            "call-1",
            Some("fetch".to_string()),
            vec![ContentBlock::text("result payload")],
            false,
        )]),
    });
    append(EntryKind::Message {
        message: Message::assistant_text("final reply"),
    });
    // Ensure a SessionEntry type import isn't unused if we inspect entries.
    let _: Vec<SessionEntry> = store.load(&sid).unwrap().entries;

    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_recent_tokens: 150,
        ..CompactionConfig::new(1_250) // input_limit = 1000, soft_limit = 850
    };
    let projector = Arc::new(
        RuntimeRequestProjector::standalone(0)
            .with_input_limit_tokens(Some(1_000))
            .with_soft_limit_tokens(Some(850)),
    );
    let thrash = Arc::new(Mutex::new(CompactionThrashState::new(2)));

    // 3_200 chars ~= 800 tokens (80% of input_limit, strictly below 1000).
    let handler = RuntimeCompactionHandler::new(
        store.clone(),
        &sid,
        config.clone(),
        Arc::new(FixedSizeSummarizer {
            summary_chars: 3_200,
        }),
    )
    .with_request_projector(Arc::clone(&projector))
    .with_thrash_state(Arc::clone(&thrash));

    let cancel = loom_core::CancellationToken::new();
    for _ in 0..2 {
        let projected = handler
            .compact(loom_compaction::CompactionRequest::new(
                CompactionTrigger::Manual,
                &cancel,
            ))
            .await
            .expect("80% utilization compaction must not trip thrashing")
            .expect("compaction produced replacement transcript");
        // Kept suffix must not contain an orphaned Role::Tool message.
        assert!(
            projected.iter().all(|m| m.role != Role::Tool),
            "compaction must not orphan a tool result in kept suffix: {projected:?}"
        );
    }

    // Over-limit compactions (>= input_limit = 1000) still trip thrashing pre-commit.
    let failing_handler = RuntimeCompactionHandler::new(
        store,
        &sid,
        config,
        Arc::new(FixedSizeSummarizer {
            summary_chars: 4_400, // ~1100 tokens >= 1000
        }),
    )
    .with_request_projector(projector)
    .with_thrash_state(thrash);

    assert!(
        failing_handler
            .compact(loom_compaction::CompactionRequest::new(
                CompactionTrigger::Manual,
                &cancel,
            ))
            .await
            .is_ok()
    );
    assert!(
        failing_handler
            .compact(loom_compaction::CompactionRequest::new(
                CompactionTrigger::Manual,
                &cancel,
            ))
            .await
            .is_ok()
    );
    let err = failing_handler
        .compact(loom_compaction::CompactionRequest::new(
            CompactionTrigger::Manual,
            &cancel,
        ))
        .await
        .expect_err("consecutive >= input_limit compactions must trip thrash");
    assert_eq!(err.kind, ErrorKind::CompactionThrashing);
}
