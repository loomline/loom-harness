#[path = "session_support/mod.rs"]
mod session_support;

use std::sync::Arc;

use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ContextTrust, ErrorDisposition, ErrorKind,
    ErrorPhase, ErrorVisibility, FailureOrigin, FailureRecord, LoomError, Message, ModelEvent,
    SideEffectState, ToolFailure,
};
use loom_runtime::{
    ERROR_EVIDENCE_KIND, ErrorEvidenceConfig, ErrorEvidenceStore, PRIORITY_ERROR_EVIDENCE,
    RuntimeErrorEvidenceHook, RuntimeHooks,
};
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_support::{TestEnv, bypass_config};

fn tool_call_msg(id: &str, name: &str) -> Message {
    Message::assistant(vec![ContentBlock::tool_call(id, name, json!({}))])
}

fn tool_result_err(id: &str, name: &str, text: &str, synthetic: bool) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_call_id: id.to_string(),
        tool_name: Some(name.to_string()),
        content: vec![ContentBlock::text(text)],
        is_error: true,
        synthetic,
        failure: Some(ToolFailure::new(
            FailureOrigin::Tool,
            ErrorKind::ToolError,
            false,
            SideEffectState::None,
        )),
    }
}

fn tool_result_ok(id: &str, name: &str, text: &str) -> ContentBlock {
    ContentBlock::tool_result(
        id,
        Some(name.to_string()),
        vec![ContentBlock::text(text)],
        false,
    )
}

fn collect_sources_and_text(
    items: &[loom_core::ContextItem],
) -> Vec<(String, ContextTrust, String)> {
    items
        .iter()
        .map(|item| {
            let text = item
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            (item.provenance.source.clone(), item.provenance.trust, text)
        })
        .collect()
}

#[test]
fn trailing_parallel_tool_batch_surfaces_error_even_when_sibling_succeeds() {
    let hook = RuntimeErrorEvidenceHook::new(ErrorEvidenceConfig::default().with_max_items(4));

    // Single Role::Tool message containing [c1: err, c2: ok].
    let combined_batch = vec![
        Message::user("run batch"),
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "read", json!({})),
            ContentBlock::tool_call("c2", "grep", json!({})),
        ]),
        Message::tool_results(vec![
            tool_result_err("c1", "read", "ENOENT missing file", false),
            tool_result_ok("c2", "grep", "3 matches"),
        ]),
    ];
    let items = hook.collect(&combined_batch);
    assert_eq!(
        items.len(),
        2,
        "expected trusted summary + untrusted detail: {items:?}"
    );
    let collected = collect_sources_and_text(&items);
    assert!(collected.iter().any(|(src, trust, text)| {
        src == "tool:read"
            && *trust == ContextTrust::Untrusted
            && text.contains("ENOENT missing file")
    }));

    // Adjacent Role::Tool messages containing [c1: err] then [c2: ok].
    let adjacent_batch = vec![
        Message::user("run batch"),
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "read", json!({})),
            ContentBlock::tool_call("c2", "grep", json!({})),
        ]),
        Message::tool_results(vec![tool_result_err(
            "c1",
            "read",
            "ENOENT adjacent",
            false,
        )]),
        Message::tool_results(vec![tool_result_ok("c2", "grep", "ok")]),
    ];
    let adj_items = hook.collect(&adjacent_batch);
    assert_eq!(
        adj_items.len(),
        2,
        "must scan entire trailing Role::Tool run"
    );
    assert!(
        collect_sources_and_text(&adj_items)
            .iter()
            .any(|(src, _, text)| { src == "tool:read" && text.contains("ENOENT adjacent") })
    );
}

#[test]
fn resolved_tool_error_clears_on_next_batch_and_new_user_turn() {
    let hook = RuntimeErrorEvidenceHook::new(ErrorEvidenceConfig::default().with_retain_turns(5));

    // Next tool batch succeeds -> stops at Assistant(c2), returns empty.
    let next_batch_ok = vec![
        Message::user("fix it"),
        tool_call_msg("c1", "read"),
        Message::tool_results(vec![tool_result_err("c1", "read", "ENOENT old", false)]),
        tool_call_msg("c2", "read"),
        Message::tool_results(vec![tool_result_ok("c2", "read", "file contents")]),
    ];
    assert!(
        hook.collect(&next_batch_ok).is_empty(),
        "next tool batch succeeding must clear error_evidence even with high retain_turns"
    );

    // New user turn after prior turn's error -> breaks immediately, returns empty.
    let new_user_turn = vec![
        Message::user("turn 1"),
        tool_call_msg("c1", "read"),
        Message::tool_results(vec![tool_result_err("c1", "read", "ENOENT turn1", false)]),
        Message::assistant_text("handled"),
        Message::user("turn 2"),
    ];
    assert!(
        hook.collect(&new_user_turn).is_empty(),
        "new user turn must not re-inject prior turn's tool error"
    );

    // Retry right after failing tool batch (trailing messages are still Role::Tool) still surfaces it.
    let retry_after_err = vec![
        Message::user("turn 1"),
        tool_call_msg("c1", "read"),
        Message::tool_results(vec![tool_result_err("c1", "read", "ENOENT retry", false)]),
    ];
    let items = hook.collect(&retry_after_err);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].priority, PRIORITY_ERROR_EVIDENCE);
    assert_eq!(items[0].provenance.kind, ERROR_EVIDENCE_KIND);
}

#[test]
fn trailing_synthetic_tool_errors_are_ignored() {
    let hook = RuntimeErrorEvidenceHook::new(ErrorEvidenceConfig::default().with_max_items(4));
    let messages = vec![
        Message::user("go"),
        tool_call_msg("c1", "bash"),
        Message::tool_results(vec![tool_result_err("c1", "bash", "cancelled", true)]),
    ];
    assert!(hook.collect(&messages).is_empty());

    // Even if an earlier batch had a real error, a trailing batch with only
    // synthetic errors must NOT reach back across Assistant(c2) to surface c1.
    let nested = vec![
        Message::user("go"),
        tool_call_msg("c1", "read"),
        Message::tool_results(vec![tool_result_err("c1", "read", "old real error", false)]),
        tool_call_msg("c2", "bash"),
        Message::tool_results(vec![tool_result_err("c2", "bash", "MaxTokens", true)]),
    ];
    assert!(hook.collect(&nested).is_empty());
}

#[test]
fn failure_record_source_attribution_preserves_specific_identifiers_and_sanitizes() {
    let store = ErrorEvidenceStore::new(ErrorEvidenceConfig::default().with_max_items(8));
    let mk_record = |origin: FailureOrigin, msg: &str| {
        FailureRecord::from_error(
            &LoomError::new(ErrorKind::Upstream, msg),
            origin,
            ErrorDisposition::AbortTurn,
            SideEffectState::Unknown,
            ErrorVisibility::Both,
        )
    };

    store.record_failure_with_source(&mk_record(FailureOrigin::Tool, "tool boom"), Some("bash"));
    store.record_failure_with_source(
        &mk_record(FailureOrigin::Extension, "ext boom"),
        Some("acme-ext"),
    );
    store.record_failure_with_source(
        &mk_record(FailureOrigin::Delegation, "child boom"),
        Some("child-42"),
    );
    store.record_failure_with_source(
        &mk_record(FailureOrigin::Provider, "provider boom"),
        Some("openai"),
    );

    let items = RuntimeErrorEvidenceHook::from_store(store).collect(&[]);
    let sources: Vec<String> = items
        .iter()
        .filter(|i| i.provenance.trust == ContextTrust::Untrusted)
        .map(|i| i.provenance.source.clone())
        .collect();
    assert!(sources.contains(&"tool:bash".to_string()), "{sources:?}");
    assert!(sources.contains(&"ext:acme-ext".to_string()), "{sources:?}");
    assert!(
        sources.contains(&"delegation:child-42".to_string()),
        "{sources:?}"
    );
    assert!(
        sources.contains(&"provider:openai".to_string()),
        "{sources:?}"
    );
}

#[tokio::test]
async fn live_provider_failure_attributes_error_evidence_to_active_provider_name() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        LoomError::new(ErrorKind::Upstream, "gateway timeout")
            .with_retryable(false)
            .with_phase(ErrorPhase::Stream),
    )]]));
    let mut session = env.start(config, "gpt-4o-mini", Some(provider), RuntimeHooks::new());
    let reason = session
        .run_turn("ping", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);

    let items =
        RuntimeErrorEvidenceHook::from_store(session.error_evidence_store().clone()).collect(&[]);
    assert!(
        items.iter().any(|i| {
            i.provenance.trust == ContextTrust::Untrusted
                && i.provenance.source == "provider:openai"
        }),
        "expected provider:openai attribution, got: {items:?}"
    );
}

#[test]
fn reload_from_session_preserves_failure_record_source_attribution() {
    use loom_session::{EntryKind, SessionStore};
    use loom_testing::MemorySessionStore;

    let store = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let mut record = FailureRecord::from_error(
        &LoomError::new(ErrorKind::ToolError, "read failed"),
        FailureOrigin::Tool,
        ErrorDisposition::AbortTurn,
        SideEffectState::None,
        ErrorVisibility::Both,
    );
    record.source = Some("read".to_string());
    store
        .append(
            &session_id,
            EntryKind::InvocationEnded {
                execution: loom_core::ExecutionRef {
                    session_id: session_id.clone(),
                    ..Default::default()
                },
                status: loom_session::InvocationEndStatus::Error,
                error: Some(record),
            },
        )
        .unwrap();
    let session = store.load(&session_id).unwrap();
    let evidence_store = ErrorEvidenceStore::new(ErrorEvidenceConfig::default().with_max_items(4));
    evidence_store.reload_from_session(&session);
    let items = RuntimeErrorEvidenceHook::from_store(evidence_store).collect(&[]);
    let sources: Vec<String> = items
        .iter()
        .map(|item| item.provenance.source.clone())
        .collect();
    assert!(
        sources.contains(&"tool:read".to_string()),
        "rehydrated evidence must retain `tool:read`, got {sources:?}"
    );
}
