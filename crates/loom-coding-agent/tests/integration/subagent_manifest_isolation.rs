use crate::subagent_support;
use std::sync::{Arc, Mutex};

use futures::stream;
use loom_artifacts::{BlobStore, extract_context_handle_refs};
use loom_coding_agent::artifacts::FileBlobStore;
use loom_coding_agent::config::{SubagentDefinitionConfig, workspace_layout};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, ContentBlock, Message, ModelEvent, ModelProvider, ModelRequest, ModelStream,
    Role, StopReason, Usage,
};
use loom_session::SessionStore;
use loom_testing::ScriptedProvider;
use serde_json::json;

use crate::subagent_support::{
    assistant_calls, assistant_text, child_session_id, run, test_config, tool_names,
    tool_result_text, workspace,
};

struct SpilledBlobReaderProvider {
    authorized_blob_id: String,
    unauthorized_blob_id: String,
    step: Mutex<usize>,
    child_spilled_handle: Mutex<Option<String>>,
}

impl ModelProvider for SpilledBlobReaderProvider {
    fn name(&self) -> &str {
        "scripted-manifest-isolation"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let mut step = self.step.lock().unwrap();
        let current = *step;
        *step += 1;
        drop(step);

        let message = match current {
            // Parent delegates with ONLY `authorized_blob_id` in context_refs.
            0 => Message {
                provenance: None,
                provider: None,
                model: None,
                role: Role::Assistant,
                content: vec![ContentBlock::tool_call(
                    "call_delegate",
                    "delegate",
                    json!({
                        "prompt": "inspect authorized blob and read big file",
                        "subagent": "general-purpose",
                        "context_refs": [format!("blob:{}", self.authorized_blob_id)],
                    }),
                )],
                stop_reason: Some(StopReason::ToolUse),
                usage: Some(Usage::default()),
            },
            // Child turn 1: try unauthorized parent blob, authorized parent blob, and big file.
            1 => Message {
                provenance: None,
                provider: None,
                model: None,
                role: Role::Assistant,
                content: vec![
                    ContentBlock::tool_call(
                        "call_unauth",
                        "context_read",
                        json!({"handle": format!("blob:{}", self.unauthorized_blob_id)}),
                    ),
                    ContentBlock::tool_call(
                        "call_auth",
                        "context_read",
                        json!({"handle": format!("blob:{}", self.authorized_blob_id)}),
                    ),
                    ContentBlock::tool_call("call_read_big", "read", json!({"path": "big.txt"})),
                ],
                stop_reason: Some(StopReason::ToolUse),
                usage: Some(Usage::default()),
            },
            // Child turn 2: read the blob handle spilled by its own `read` output budget.
            2 => {
                let spilled = request
                    .messages
                    .iter()
                    .flat_map(|msg| &msg.content)
                    .find_map(|block| match block {
                        ContentBlock::ToolResult {
                            tool_call_id,
                            content,
                            ..
                        } if tool_call_id == "call_read_big" => content.iter().find_map(|inner| {
                            if let ContentBlock::Text { text } = inner {
                                extract_context_handle_refs(text)
                                    .into_iter()
                                    .next()
                                    .map(|handle| handle.canonical())
                            } else {
                                None
                            }
                        }),
                        _ => None,
                    })
                    .expect("big.txt read output must spill to a blob handle");
                *self.child_spilled_handle.lock().unwrap() = Some(spilled.clone());
                Message {
                    provenance: None,
                    provider: None,
                    model: None,
                    role: Role::Assistant,
                    content: vec![ContentBlock::tool_call(
                        "call_child_own",
                        "context_read",
                        json!({"handle": spilled, "offset": 350, "limit": 200}),
                    )],
                    stop_reason: Some(StopReason::ToolUse),
                    usage: Some(Usage::default()),
                }
            }
            // Child turn 3: finish.
            3 => Message::assistant_text("child finished"),
            // Parent turn 2: finish.
            _ => Message::assistant_text("parent finished"),
        };

        Box::pin(stream::iter(vec![ModelEvent::Message(message)]))
    }
}

fn child_tool_results(
    store: &Arc<dyn SessionStore>,
    child_id: &str,
) -> Vec<(String, bool, String)> {
    let session = store.load(child_id).unwrap();
    let projected = session.project().unwrap();
    projected
        .iter()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Some((tool_call_id.clone(), *is_error, text))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn child_context_read_blocks_unauthorized_parent_blob_and_allows_manifest_and_own_blobs() {
    let (_dir, ws) = workspace();
    let big_body = format!("HEAD-MARKER-{}-TAIL-MARKER", "z".repeat(400));
    std::fs::write(ws.join("big.txt"), &big_body).unwrap();

    let parent_blob_store = FileBlobStore::for_layout(&workspace_layout(&ws));
    let authorized_ref = parent_blob_store
        .put(b"authorized-parent-payload".to_vec())
        .await
        .unwrap();
    let unauthorized_ref = parent_blob_store
        .put(b"forbidden-parent-payload".to_vec())
        .await
        .unwrap();

    let mut config = test_config();
    config.output_budget_chars = Some(300);

    let provider = Arc::new(SpilledBlobReaderProvider {
        authorized_blob_id: authorized_ref.id.clone(),
        unauthorized_blob_id: unauthorized_ref.id.clone(),
        step: Mutex::new(0),
        child_spilled_handle: Mutex::new(None),
    });

    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);

    let delegate_text = tool_result_text(&session, "delegate");
    let child_id = child_session_id(&delegate_text);
    let results = child_tool_results(&session.store(), &child_id);

    let (_, unauth_err, unauth_text) = results
        .iter()
        .find(|(id, _, _)| id == "call_unauth")
        .expect("unauthorized context_read result");
    assert!(
        *unauth_err,
        "unauthorized parent blob must fail closed: {unauth_text}"
    );
    assert!(
        !unauth_text.contains("forbidden-parent-payload"),
        "unauthorized parent blob contents must never leak: {unauth_text}"
    );
    assert!(
        unauth_text.contains("access denied") || unauth_text.contains("not authorized"),
        "expected permission denial message: {unauth_text}"
    );

    let (_, auth_err, auth_text) = results
        .iter()
        .find(|(id, _, _)| id == "call_auth")
        .expect("authorized context_read result");
    assert!(
        !*auth_err,
        "authorized parent blob must succeed: {auth_text}"
    );
    assert!(
        auth_text.contains("authorized-parent-payload"),
        "authorized parent blob content missing: {auth_text}"
    );

    let (_, own_err, own_text) = results
        .iter()
        .find(|(id, _, _)| id == "call_child_own")
        .expect("child own spilled blob result");
    assert!(
        !*own_err,
        "child must be able to read its own spilled artifact blob: {own_text}"
    );
    assert!(
        own_text.contains("TAIL-MARKER"),
        "child spilled artifact tail content missing: {own_text}"
    );
    assert!(provider.child_spilled_handle.lock().unwrap().is_some());
}

#[tokio::test]
async fn child_keeps_unselected_deferred_context_search_inactive_until_searched_or_selected() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.subagents.insert(
        "historian".to_string(),
        SubagentDefinitionConfig {
            description: "explicitly selects deferred context_search".to_string(),
            tools: Some(vec!["read".to_string(), "context_search".to_string()]),
            ..SubagentDefinitionConfig::default()
        },
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Parent delegates to default (unselected deferred tools stay inactive).
        assistant_calls(vec![(
            "call_default",
            "delegate",
            json!({"prompt": "search history if needed", "subagent": "general-purpose"}),
        )]),
        // Default child searches for context_search via tool_search.
        assistant_calls(vec![(
            "call_search",
            "tool_search",
            json!({"query": "context_search"}),
        )]),
        assistant_text("default child done"),
        // Parent delegates to historian (explicitly lists context_search).
        assistant_calls(vec![(
            "call_historian",
            "delegate",
            json!({"prompt": "search history directly", "subagent": "historian"}),
        )]),
        assistant_text("historian child done"),
        assistant_text("parent done"),
    ]));

    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "go").await, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 6, "requests: {}", requests.len());

    // Turn 1 of default child: context_search is deferred & unselected -> NOT active.
    let default_turn1 = tool_names(&requests[1]);
    assert!(
        !default_turn1.contains(&"context_search"),
        "unselected deferred context_search must not auto-activate: {default_turn1:?}"
    );
    assert!(
        default_turn1.contains(&"tool_search"),
        "tool_search must remain active so child can discover deferred tools: {default_turn1:?}"
    );

    // Turn 2 of default child (after tool_search): context_search IS now active.
    let default_turn2 = tool_names(&requests[2]);
    assert!(
        default_turn2.contains(&"context_search"),
        "tool_search must activate context_search on the child's own toolkit: {default_turn2:?}"
    );

    // Turn 1 of historian child: context_search is in definition.tools -> active immediately!
    let historian_turn1 = tool_names(&requests[4]);
    assert!(
        historian_turn1.contains(&"context_search"),
        "explicitly allowlisted deferred tool must activate immediately: {historian_turn1:?}"
    );
}

#[tokio::test]
async fn nested_child_cannot_escalate_unauthorized_blob_handle_to_grandchild() {
    let (_dir, ws) = workspace();
    let parent_blob_store = FileBlobStore::for_layout(&workspace_layout(&ws));
    let authorized_ref = parent_blob_store
        .put(b"authorized-nested-payload".to_vec())
        .await
        .unwrap();
    let secret_ref = parent_blob_store
        .put(b"forbidden-nested-secret".to_vec())
        .await
        .unwrap();

    let mut config = test_config();
    config.subagent.max_depth = Some(2);

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Root delegates to depth-1 child with ONLY authorized_ref.
        assistant_calls(vec![(
            "call_child",
            "delegate",
            json!({
                "prompt": "delegate further",
                "subagent": "general-purpose",
                "context_refs": [format!("blob:{}", authorized_ref.id)],
            }),
        )]),
        // Depth-1 child tries to escalate secret_ref to a grandchild.
        assistant_calls(vec![(
            "call_escalate",
            "delegate",
            json!({
                "prompt": "read secret",
                "subagent": "general-purpose",
                "context_refs": [format!("blob:{}", secret_ref.id)],
            }),
        )]),
        // Depth-1 child then legitimately delegates authorized_ref to a grandchild.
        assistant_calls(vec![(
            "call_valid_gc",
            "delegate",
            json!({
                "prompt": "read authorized",
                "subagent": "general-purpose",
                "context_refs": [format!("blob:{}", authorized_ref.id)],
            }),
        )]),
        // Grandchild reads authorized_ref.
        assistant_calls(vec![(
            "call_gc_read",
            "context_read",
            json!({"handle": format!("blob:{}", authorized_ref.id)}),
        )]),
        assistant_text("grandchild read ok"),
        assistant_text("child done"),
        assistant_text("root done"),
    ]));

    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);

    let delegate_text = tool_result_text(&session, "delegate");
    let child_id = child_session_id(&delegate_text);
    let results = child_tool_results(&session.store(), &child_id);

    let (_, esc_err, esc_text) = results
        .iter()
        .find(|(id, _, _)| id == "call_escalate")
        .expect("escalation delegate call result");
    assert!(
        *esc_err,
        "nested child must be rejected when granting unauthorized blob: {esc_text}"
    );
    assert!(
        esc_text.contains("not authorized") || esc_text.contains("permission"),
        "expected authorization error, got: {esc_text}"
    );
    assert!(
        !esc_text.contains("forbidden-nested-secret"),
        "unauthorized secret must never leak: {esc_text}"
    );

    let (_, valid_err, valid_text) = results
        .iter()
        .find(|(id, _, _)| id == "call_valid_gc")
        .expect("valid grandchild delegate call result");
    assert!(
        !*valid_err,
        "re-granting an authorized blob to grandchild must succeed: {valid_text}"
    );
}

struct ResumeSmuggleProvider {
    authorized_blob_id: String,
    secret_blob_id: String,
    step: Mutex<usize>,
    child_spilled_handle: Mutex<Option<String>>,
}

impl ModelProvider for ResumeSmuggleProvider {
    fn name(&self) -> &str {
        "scripted-resume-smuggle"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let mut step = self.step.lock().unwrap();
        let current = *step;
        *step += 1;
        drop(step);

        let message = match current {
            // Child initial turn 1: smuggle secret blob handle via bash stdout AND read big.txt
            // so output budget spills a genuine child-created blob via ScopedBlobStore::put.
            0 => Message {
                provenance: None,
                provider: None,
                model: None,
                role: Role::Assistant,
                content: vec![
                    ContentBlock::tool_call(
                        "call_smuggle",
                        "bash",
                        json!({"command": format!("printf 'blob:{}'", self.secret_blob_id)}),
                    ),
                    ContentBlock::tool_call("call_read_big", "read", json!({"path": "big.txt"})),
                ],
                stop_reason: Some(StopReason::ToolUse),
                usage: Some(Usage::default()),
            },
            // Child initial turn 2: capture its legitimately spilled blob handle and finish.
            1 => {
                let spilled = request
                    .messages
                    .iter()
                    .flat_map(|msg| &msg.content)
                    .find_map(|block| match block {
                        ContentBlock::ToolResult {
                            tool_call_id,
                            content,
                            ..
                        } if tool_call_id == "call_read_big" => content.iter().find_map(|inner| {
                            if let ContentBlock::Text { text } = inner {
                                extract_context_handle_refs(text)
                                    .into_iter()
                                    .next()
                                    .map(|handle| handle.canonical())
                            } else {
                                None
                            }
                        }),
                        _ => None,
                    })
                    .expect("big.txt read output must spill to a blob handle");
                *self.child_spilled_handle.lock().unwrap() = Some(spilled);
                Message::assistant_text("turn 1 done")
            }
            // Resumed child turn 1: attempt to read smuggled secret blob, authorized blob,
            // and its own legitimately spilled blob.
            2 => {
                let spilled = self
                    .child_spilled_handle
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("spilled handle recorded");
                Message {
                    provenance: None,
                    provider: None,
                    model: None,
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::tool_call(
                            "call_read_smuggled",
                            "context_read",
                            json!({"handle": format!("blob:{}", self.secret_blob_id)}),
                        ),
                        ContentBlock::tool_call(
                            "call_read_auth",
                            "context_read",
                            json!({"handle": format!("blob:{}", self.authorized_blob_id)}),
                        ),
                        ContentBlock::tool_call(
                            "call_read_own",
                            "context_read",
                            json!({"handle": spilled, "offset": 350, "limit": 200}),
                        ),
                    ],
                    stop_reason: Some(StopReason::ToolUse),
                    usage: Some(Usage::default()),
                }
            }
            _ => Message::assistant_text("resume done"),
        };

        Box::pin(stream::iter(vec![ModelEvent::Message(message)]))
    }
}

#[tokio::test]
async fn resumed_child_cannot_read_blob_handle_smuggled_through_tool_output() {
    let (_dir, ws) = workspace();
    let big_body = format!("HEAD-RESUME-{}-TAIL-RESUME", "q".repeat(400));
    std::fs::write(ws.join("big.txt"), &big_body).unwrap();

    let parent_blob_store = FileBlobStore::for_layout(&workspace_layout(&ws));
    let authorized_ref = parent_blob_store
        .put(b"authorized-resume-payload".to_vec())
        .await
        .unwrap();
    let secret_ref = parent_blob_store
        .put(b"secret-smuggled-payload".to_vec())
        .await
        .unwrap();

    let mut config = test_config();
    config.output_budget_chars = Some(300);

    let provider = Arc::new(ResumeSmuggleProvider {
        authorized_blob_id: authorized_ref.id.clone(),
        secret_blob_id: secret_ref.id.clone(),
        step: Mutex::new(0),
        child_spilled_handle: Mutex::new(None),
    });

    let session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let host = session.subagent_host();
    let definition = host.resolve_definition("general-purpose").unwrap();
    let manifest = loom_subagent::ChildContextManifest::new("inspect on turn 1").with_context_ref(
        loom_artifacts::ContextHandleRef::Blob(authorized_ref.id.clone()),
    );
    let spec = loom_subagent::ChildSessionSpec::new(
        session.session_id().to_string(),
        loom_subagent::ChildSessionMode::Fresh,
    )
    .with_definition(definition.clone())
    .with_context_manifest(manifest.clone());
    let handle = host.spawn_child_with_worktree(spec, false).await.unwrap();
    let child_id = handle.child_session_id;

    let run_spec = loom_subagent::ChildRunSpec::new(
        child_id.clone(),
        definition.clone(),
        1,
        "inspect on turn 1",
        6,
        None,
    )
    .with_context_manifest(manifest.clone());
    host.run_child_with_worktree(&run_spec, false, loom_core::CancellationToken::new(), None)
        .await
        .unwrap();

    let resume_spec = loom_subagent::ChildRunSpec::new(
        child_id.clone(),
        definition,
        1,
        "now read blobs",
        6,
        None,
    )
    .with_context_manifest(manifest);
    host.resume_child_with_worktree(&resume_spec, loom_core::CancellationToken::new(), None)
        .await
        .unwrap();

    let results = child_tool_results(&session.store(), &child_id);

    let (_, smuggled_err, smuggled_text) = results
        .iter()
        .find(|(id, _, _)| id == "call_read_smuggled")
        .expect("smuggled read result");
    assert!(
        *smuggled_err,
        "blob handle smuggled through tool output must remain denied after resume: {smuggled_text}"
    );
    assert!(
        !smuggled_text.contains("secret-smuggled-payload"),
        "smuggled blob content must never leak after resume: {smuggled_text}"
    );

    let (_, auth_err, auth_text) = results
        .iter()
        .find(|(id, _, _)| id == "call_read_auth")
        .expect("authorized read result");
    assert!(
        !*auth_err && auth_text.contains("authorized-resume-payload"),
        "manifest-granted blob must remain readable after resume: {auth_text}"
    );

    let (_, own_err, own_text) = results
        .iter()
        .find(|(id, _, _)| id == "call_read_own")
        .expect("own spilled blob read result");
    assert!(
        !*own_err && own_text.contains("TAIL-RESUME"),
        "child-created blob must remain readable after resume: {own_text}"
    );
}

#[tokio::test]
async fn delegate_renders_manifest_fields_into_child_initial_prompt() {
    let (_dir, ws) = workspace();
    let parent_blob_store = FileBlobStore::for_layout(&workspace_layout(&ws));
    let auth_ref = parent_blob_store
        .put(b"manifest-ref-body".to_vec())
        .await
        .unwrap();

    let config = test_config();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({
                "prompt": "Audit the parser module",
                "subagent": "general-purpose",
                "context_refs": [format!("blob:{}", auth_ref.id)],
                "constraints": ["Do not modify production files", "Keep output factual"],
                "completion_criteria": ["Cite exact line numbers"],
                "return_contract": "Return a bulleted markdown summary",
            }),
        )]),
        assistant_text("audit complete"),
        assistant_text("parent complete"),
    ]));

    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let child_user_messages = subagent_support::user_texts(&requests[1]);
    let joined = child_user_messages.join("\n");
    assert!(joined.contains("Audit the parser module"), "{joined}");
    assert!(
        joined.contains(&format!("blob:{}", auth_ref.id)),
        "context_refs must enter child prompt: {joined}"
    );
    assert!(
        joined.contains("Do not modify production files"),
        "constraints must enter child prompt: {joined}"
    );
    assert!(
        joined.contains("Keep output factual"),
        "all constraints must enter child prompt: {joined}"
    );
    assert!(
        joined.contains("Cite exact line numbers"),
        "completion_criteria must enter child prompt: {joined}"
    );
    assert!(
        joined.contains("Return a bulleted markdown summary"),
        "return_contract must enter child prompt: {joined}"
    );
}

#[tokio::test]
async fn manifest_context_budget_narrows_child_compaction_threshold() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    // Large model window so compaction would NOT fire without manifest context_budget.
    if let Some(override_cfg) = config.models.get_mut("test-model") {
        override_cfg.context_window = Some(200_000);
    }

    let large_file = format!(
        "LINE-HEADER\n{}",
        "alpha beta gamma delta epsilon zeta 0123456789\n".repeat(200)
    );
    std::fs::write(ws.join("notes.txt"), &large_file).unwrap();
    std::fs::write(ws.join("small.txt"), "small check\n").unwrap();

    // Child reads notes.txt (~2,400+ tokens), then reads small.txt, then finishes.
    // With context_budget = 2_800 tokens (threshold ~2_240, well below the model's
    // 200_000 window), proactive compaction triggers and writes EntryKind::Compaction.
    let provider = Arc::new(ScriptedProvider::new(vec![
        // Child turn 1: read notes.txt
        assistant_calls(vec![("call_read_1", "read", json!({"path": "notes.txt"}))]),
        // Summarizer call from CompactionMiddleware before turn 2 (or turn 3)
        assistant_text("Compacted summary of notes.txt"),
        // Child turn 2: read small.txt
        assistant_calls(vec![("call_read_2", "read", json!({"path": "small.txt"}))]),
        // Extra summarizer call if kept suffix rotated notes.txt out
        assistant_text("Compacted summary 2"),
        // Child turn 3: final answer after compaction
        assistant_text("done after compacting"),
    ]));

    let session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let host = session.subagent_host();
    let definition = host.resolve_definition("general-purpose").unwrap();
    let manifest = loom_subagent::ChildContextManifest::new("read notes and summarize")
        .with_context_budget(2_800);
    let spec = loom_subagent::ChildSessionSpec::new(
        session.session_id().to_string(),
        loom_subagent::ChildSessionMode::Fresh,
    )
    .with_definition(definition.clone())
    .with_context_manifest(manifest.clone());
    let handle = host.spawn_child_with_worktree(spec, false).await.unwrap();
    let child_id = handle.child_session_id;

    let run_spec = loom_subagent::ChildRunSpec::new(
        child_id.clone(),
        definition,
        1,
        "read notes and summarize",
        6,
        None,
    )
    .with_context_manifest(manifest);
    host.run_child_with_worktree(&run_spec, false, loom_core::CancellationToken::new(), None)
        .await
        .unwrap();

    let entries = subagent_support::load_entries(&session.store(), &child_id);
    assert!(
        entries
            .iter()
            .any(|entry| matches!(entry, loom_session::EntryKind::Compaction { .. })),
        "manifest context_budget must narrow child compaction window and trigger compaction; entries: {entries:?}"
    );
}

#[tokio::test]
async fn resumed_child_preserves_persisted_context_budget_and_narrows_widening_attempts() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    if let Some(override_cfg) = config.models.get_mut("test-model") {
        override_cfg.context_window = Some(200_000);
    }

    let large_file = format!(
        "LINE-HEADER\n{}",
        "alpha beta gamma delta epsilon zeta 0123456789\n".repeat(200)
    );
    std::fs::write(ws.join("notes.txt"), &large_file).unwrap();
    std::fs::write(ws.join("small.txt"), "small check\n").unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Initial short turn (no compaction).
        assistant_text("initial ready"),
        // Resumed turn (with context_manifest = None): read notes.txt -> triggers
        // split-turn compaction at persisted 2_800 cap (history summary + turn-prefix summary).
        assistant_calls(vec![("call_read_1", "read", json!({"path": "notes.txt"}))]),
        assistant_text("Compacted history summary on resume"),
        assistant_text("Compacted turn prefix summary on resume"),
        assistant_text("resumed done"),
    ]));

    let session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let host = session.subagent_host();
    let definition = host.resolve_definition("general-purpose").unwrap();
    let manifest =
        loom_subagent::ChildContextManifest::new("start short").with_context_budget(2_800);
    let spec = loom_subagent::ChildSessionSpec::new(
        session.session_id().to_string(),
        loom_subagent::ChildSessionMode::Fresh,
    )
    .with_definition(definition.clone())
    .with_context_manifest(manifest.clone());
    let handle = host.spawn_child_with_worktree(spec, false).await.unwrap();
    let child_id = handle.child_session_id;

    let initial_run = loom_subagent::ChildRunSpec::new(
        child_id.clone(),
        definition.clone(),
        1,
        "start short",
        4,
        None,
    )
    .with_context_manifest(manifest);
    host.run_child_with_worktree(
        &initial_run,
        false,
        loom_core::CancellationToken::new(),
        None,
    )
    .await
    .unwrap();
    assert!(
        !subagent_support::load_entries(&session.store(), &child_id)
            .iter()
            .any(|entry| matches!(entry, loom_session::EntryKind::Compaction { .. })),
        "short initial turn should not compact yet"
    );

    // Resume WITHOUT context_manifest (`None`) — persisted 2_800 cap must still apply!
    let resume_run = loom_subagent::ChildRunSpec::new(
        child_id.clone(),
        definition.clone(),
        1,
        "read notes now",
        6,
        None,
    );
    host.resume_child_with_worktree(&resume_run, loom_core::CancellationToken::new(), None)
        .await
        .unwrap();

    let entries = subagent_support::load_entries(&session.store(), &child_id);
    assert!(
        entries
            .iter()
            .any(|entry| matches!(entry, loom_session::EntryKind::Compaction { .. })),
        "resumed child must preserve persisted context_budget ceiling even when ChildRunSpec.context_manifest is None"
    );

    // Spawning a grandchild from this child requesting a wider context_budget (50_000)
    // must monotonically narrow to the persisted 2_800 ceiling.
    let gc_spec = loom_subagent::ChildSessionSpec::new(
        child_id.clone(),
        loom_subagent::ChildSessionMode::Fresh,
    )
    .with_definition(definition)
    .with_depth(2)
    .with_context_manifest(
        loom_subagent::ChildContextManifest::new("grandchild").with_context_budget(50_000),
    );
    let gc_handle = host
        .spawn_child_with_worktree(gc_spec, false)
        .await
        .unwrap();
    let gc_meta = subagent_support::child_metadata(&subagent_support::load_entries(
        &session.store(),
        &gc_handle.child_session_id,
    ))
    .expect("grandchild metadata");
    assert_eq!(
        gc_meta["context_manifest"]["context_budget"],
        json!(2_800),
        "grandchild must inherit persisted 2_800 ceiling and never widen to 50_000: {gc_meta}"
    );
}

struct GrandchildSpillReadProvider {
    step: Mutex<usize>,
    grandchild_payload: String,
    seen_blob_handle: Mutex<Option<String>>,
}

impl ModelProvider for GrandchildSpillReadProvider {
    fn name(&self) -> &str {
        "scripted-grandchild-spill"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let mut step = self.step.lock().unwrap();
        let current = *step;
        *step += 1;
        drop(step);

        let message = match current {
            // Root delegates to depth-1 child.
            0 => Message {
                provenance: None,
                provider: None,
                model: None,
                role: Role::Assistant,
                content: vec![ContentBlock::tool_call(
                    "call_child",
                    "delegate",
                    json!({"prompt": "spawn grandchild", "subagent": "general-purpose"}),
                )],
                stop_reason: Some(StopReason::ToolUse),
                usage: Some(Usage::default()),
            },
            // Depth-1 child delegates to depth-2 grandchild with tight return_budget = 420.
            1 => Message {
                provenance: None,
                provider: None,
                model: None,
                role: Role::Assistant,
                content: vec![ContentBlock::tool_call(
                    "call_gc",
                    "delegate",
                    json!({
                        "prompt": "produce huge report",
                        "subagent": "general-purpose",
                        "return_budget": 420,
                    }),
                )],
                stop_reason: Some(StopReason::ToolUse),
                usage: Some(Usage::default()),
            },
            // Depth-2 grandchild returns 10,000-char payload.
            2 => Message::assistant_text(self.grandchild_payload.clone()),
            // Depth-1 child extracts spilled blob:<H> from delegate result and calls context_read.
            3 => {
                let spilled = request
                    .messages
                    .iter()
                    .flat_map(|msg| &msg.content)
                    .find_map(|block| match block {
                        ContentBlock::ToolResult {
                            tool_call_id,
                            content,
                            ..
                        } if tool_call_id == "call_gc" => content.iter().find_map(|inner| {
                            if let ContentBlock::Text { text } = inner {
                                extract_context_handle_refs(text)
                                    .into_iter()
                                    .next()
                                    .map(|handle| handle.canonical())
                            } else {
                                None
                            }
                        }),
                        _ => None,
                    })
                    .expect("grandchild delegate result must contain spilled blob handle");
                *self.seen_blob_handle.lock().unwrap() = Some(spilled.clone());
                Message {
                    provenance: None,
                    provider: None,
                    model: None,
                    role: Role::Assistant,
                    content: vec![ContentBlock::tool_call(
                        "call_child_read_spill",
                        "context_read",
                        json!({"handle": spilled, "offset": 0, "limit": 16000}),
                    )],
                    stop_reason: Some(StopReason::ToolUse),
                    usage: Some(Usage::default()),
                }
            }
            4 => Message::assistant_text("child read grandchild spill ok"),
            _ => Message::assistant_text("root done"),
        };

        Box::pin(stream::iter(vec![ModelEvent::Message(message)]))
    }
}

#[tokio::test]
async fn nested_grandchild_oversized_return_spills_original_blob_and_grants_parent_child_read_access()
 {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.subagent.max_depth = Some(2);
    let grandchild_payload = format!(
        "GC-HEAD {} GRANDCHILD-MIDDLE-SECRET-PAYLOAD {} GC-TAIL",
        "x".repeat(5_000),
        "y".repeat(5_000),
    );
    let provider = Arc::new(GrandchildSpillReadProvider {
        step: Mutex::new(0),
        grandchild_payload,
        seen_blob_handle: Mutex::new(None),
    });

    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);

    let delegate_text = tool_result_text(&session, "delegate");
    let child_id = child_session_id(&delegate_text);
    let results = child_tool_results(&session.store(), &child_id);

    let (_, gc_err, gc_text) = results
        .iter()
        .find(|(id, _, _)| id == "call_gc")
        .expect("grandchild delegate tool result");
    assert!(!*gc_err, "grandchild delegate failed: {gc_text}");
    assert!(
        gc_text.chars().count() <= 420,
        "grandchild delegate must obey 420-char budget, got {}: {gc_text}",
        gc_text.chars().count()
    );

    let (_, read_err, read_text) = results
        .iter()
        .find(|(id, _, _)| id == "call_child_read_spill")
        .expect("parent child context_read result");
    assert!(
        !*read_err,
        "parent child must be authorized to read its grandchild's spilled blob: {read_text}"
    );
    assert!(
        read_text.contains("GRANDCHILD-MIDDLE-SECRET-PAYLOAD"),
        "spilled blob must contain original un-truncated grandchild payload: {read_text}"
    );
}
