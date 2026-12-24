mod subagent_support;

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

use subagent_support::{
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

    let mut session =
        CodingSession::new_with_provider(&ws, config, provider.clone() as Arc<dyn ModelProvider>)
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

    let mut session = CodingSession::new_with_provider(&ws, config, provider.clone()).unwrap();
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
