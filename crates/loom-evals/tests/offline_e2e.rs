//! Deterministic offline end-to-end evaluation scenarios:
//! 1. Full `evals/*.toml` suite through `loom-evals` runner.
//! 2. Multi-turn tool call + approval suspension + correlation-verified
//!    resolution + recovery.
//! 3. Multi-client app-server fan-out + disconnect/reconnect snapshot adoption.
//! 4. Cross-provider wire prompt-cache simulation (`>= 90%` warm prefix hit
//!    ratio across Anthropic, OpenAI Chat, and OpenAI Responses).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_app_client::{
    AppClient, ClientConfig, ClientEvent, CursorAdvance, EventStream, InteractionResolution,
    PendingInteraction, PromptContent, SessionCursor, SessionEvent, StreamingBehavior,
    connect_stream,
};
use loom_core::{
    CancellationToken, ContentBlock, LoomError, Message, ModelEvent, ModelParams, ModelProvider,
    ModelRequest, PermissionDecision, Role, StopReason, Tool, ToolContext, ToolDefinition,
    ToolResult,
};
use loom_embed::{
    EmbeddingBuilder, ModelCapabilities, ModelCatalog, ModelInfo, RuntimeConfig, RuntimeHooks,
    SessionOwnershipRegistry,
};
use loom_evals::run_paths;
use loom_providers::{
    Modality, build_anthropic_messages_request_with_cache, build_openai_chat_request,
    build_openai_responses_request,
};
use loom_runtime::PermissionOverlayFn;
use loom_testing::{
    MemoryBlobStore, MemorySessionStore, ScriptedProvider, WireProviderFormat, simulate_wire_cache,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::task::JoinHandle;
use tokio::time::timeout;

struct EchoOpTool;

#[async_trait]
impl Tool for EchoOpTool {
    fn name(&self) -> &str {
        "echo_op"
    }

    fn description(&self) -> &str {
        "Deterministic test tool for approval and recovery flows"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]})
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let value = args.get("value").and_then(Value::as_str).unwrap_or("ok");
        ToolResult::text(format!("echoed:{value}"))
    }
}

struct ClientConn {
    client: AppClient,
    events: EventStream,
    server: JoinHandle<Result<(), LoomError>>,
}

impl ClientConn {
    async fn stop(self) {
        let Self {
            client,
            events,
            server,
        } = self;
        drop(client);
        drop(events);
        let joined = timeout(Duration::from_secs(5), server)
            .await
            .expect("server shutdown timeout")
            .expect("server join");
        assert!(joined.is_ok(), "serve result: {joined:?}");
    }
}

async fn connect_embedded(builder: &EmbeddingBuilder) -> ClientConn {
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (reader, writer) = tokio::io::split(server_io);
    let builder = builder.clone();
    let server = tokio::spawn(async move { builder.serve_app_server(reader, writer).await });
    let (client, events) = connect_stream(client_io, ClientConfig::new("eval-client", "0.1.0"))
        .await
        .expect("connect");
    client.initialize().await.expect("initialize");
    ClientConn {
        client,
        events,
        server,
    }
}

fn catalog_for(model: &str) -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        model,
        "openai",
        ModelCapabilities {
            context_window: 32_000,
            max_output_tokens: 2_048,
            input_modalities: vec![Modality::Text],
            output_modalities: vec![Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: true,
            structured_output: Default::default(),
            pricing: None,
        },
    ));
    catalog
}

fn tool_call_reply(id: &str, name: &str, args: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, args)],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
    })]
}

fn text_reply(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

async fn wait_for_pending(events: &mut EventStream) -> PendingInteraction {
    timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await.expect("event stream open") {
                ClientEvent::Session(params) => {
                    if let SessionEvent::InteractionPending { interaction } = params.event {
                        return interaction;
                    }
                }
                _ => continue,
            }
        }
    })
    .await
    .expect("timeout waiting for pending interaction")
}

async fn wait_for_agent_end(events: &mut EventStream, cursor: &mut SessionCursor) {
    timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await.expect("event stream open") {
                ClientEvent::Session(params) => {
                    let _ = cursor.advance(&params);
                    if matches!(params.event, SessionEvent::AgentEnd { .. }) {
                        return;
                    }
                }
                _ => continue,
            }
        }
    })
    .await
    .expect("timeout waiting for agent end");
}

#[tokio::test]
async fn shipped_eval_scenarios_all_pass() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let evals_dir = manifest_dir.join("../../evals");
    let results = run_paths(&[evals_dir]).await;
    assert!(
        results.len() >= 6,
        "expected shipped eval scenarios including multi_turn_recovery, got {}",
        results.len()
    );
    for result in results {
        assert!(
            result.passed,
            "scenario {:?} failed: {:?}",
            result.name, result.failures
        );
    }
}

#[tokio::test]
async fn multi_turn_approval_suspension_correlation_and_recovery_e2e() {
    let dir = tempdir().unwrap();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        tool_call_reply("call-1", "echo_op", json!({"value": "first"})),
        text_reply("first approved and complete"),
        text_reply("recovered turn after reconnect"),
    ]));
    let store = Arc::new(MemorySessionStore::default());
    let blobs = Arc::new(MemoryBlobStore::default());
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let mut hooks = RuntimeHooks::default();
    hooks.base_tools.push(Arc::new(EchoOpTool));
    hooks.permission_overlay = Some(Arc::new(PermissionOverlayFn::new(
        |request: &loom_core::PermissionRequest, base, _has_rule| {
            if request.tool_name == "echo_op" {
                PermissionDecision::Ask {
                    reason: "approve echo_op".to_string(),
                }
            } else {
                base
            }
        },
    )));

    let builder = EmbeddingBuilder::new(dir.path())
        .with_state_dir_name(".eval-state")
        .with_config(RuntimeConfig {
            model: Some("eval-model".to_string()),
            provider: Some("openai".to_string()),
            ..RuntimeConfig::default()
        })
        .with_model_catalog(catalog_for("eval-model"))
        .with_provider(provider)
        .with_session_store(store)
        .with_blob_store(blobs)
        .with_hooks(hooks)
        .with_ownership(ownership)
        .without_extensions();

    let mut conn1 = connect_embedded(&builder).await;
    let session_id = conn1.client.session_create(None).await.unwrap().session_id;
    let sub1 = conn1
        .client
        .session_subscribe(&session_id, None)
        .await
        .unwrap();
    let mut cursor1 = SessionCursor::from_snapshot(&sub1.snapshot);

    conn1
        .client
        .session_prompt_with_options(
            &session_id,
            vec![PromptContent::Text {
                text: "run echo_op".to_string(),
            }],
            StreamingBehavior::FollowUp,
            Some("req-approval-1".to_string()),
            Some(sub1.snapshot.commit_seq),
        )
        .await
        .expect("prompt");

    let pending = wait_for_pending(&mut conn1.events).await;
    assert_eq!(pending.session_id.as_deref(), Some(session_id.as_str()));
    assert!(pending.argument_digest.is_some());

    // Tampered correlation digest must fail closed without resolving.
    let mut tampered = pending.clone();
    tampered.argument_digest = Some("sha256:0000000000000000".to_string());
    let mismatch = conn1
        .client
        .interaction_resolve_for(&tampered, InteractionResolution::Approved)
        .await;
    assert!(mismatch.is_err(), "tampered argument_digest must fail");

    // Authoritative resolution with matching correlation succeeds.
    let resolved = conn1
        .client
        .interaction_resolve_for(&pending, InteractionResolution::Approved)
        .await
        .expect("valid resolve");
    assert_eq!(
        resolved.status,
        loom_app_client::InteractionResolveStatus::Resolved
    );

    wait_for_agent_end(&mut conn1.events, &mut cursor1).await;
    conn1.stop().await;

    // Fresh client reconnects, adopts snapshot, and completes a recovery turn.
    let mut conn2 = connect_embedded(&builder).await;
    let loaded = conn2.client.session_load(&session_id).await.unwrap();
    assert!(loaded.snapshot.pending_interactions.is_empty());
    assert!(
        loaded
            .snapshot
            .messages
            .iter()
            .any(|m| m.message.role == Role::Tool),
        "expected persisted tool result in snapshot"
    );

    let sub2 = conn2
        .client
        .session_subscribe(&session_id, None)
        .await
        .unwrap();
    let mut cursor2 = SessionCursor::from_snapshot(&sub2.snapshot);
    conn2
        .client
        .session_prompt(
            &session_id,
            vec![PromptContent::Text {
                text: "confirm recovery".to_string(),
            }],
            StreamingBehavior::FollowUp,
        )
        .await
        .expect("recovery prompt");
    wait_for_agent_end(&mut conn2.events, &mut cursor2).await;

    let read = conn2.client.session_read(&session_id).await.unwrap();
    assert!(read.snapshot.commit_seq > loaded.snapshot.commit_seq);
    conn2.stop().await;
}

#[tokio::test]
async fn multi_client_fanout_disconnect_and_snapshot_adoption_e2e() {
    let dir = tempdir().unwrap();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        text_reply("broadcast one"),
        text_reply("broadcast two"),
    ]));
    let store = Arc::new(MemorySessionStore::default());
    let blobs = Arc::new(MemoryBlobStore::default());
    let ownership = Arc::new(SessionOwnershipRegistry::new());

    let builder = EmbeddingBuilder::new(dir.path())
        .with_state_dir_name(".eval-state")
        .with_config(RuntimeConfig {
            model: Some("eval-model".to_string()),
            provider: Some("openai".to_string()),
            ..RuntimeConfig::default()
        })
        .with_model_catalog(catalog_for("eval-model"))
        .with_provider(provider)
        .with_session_store(store)
        .with_blob_store(blobs)
        .with_ownership(ownership)
        .without_extensions();

    let mut conn_a = connect_embedded(&builder).await;
    let mut conn_b = connect_embedded(&builder).await;

    let session_id = conn_a.client.session_create(None).await.unwrap().session_id;
    let sub_a = conn_a
        .client
        .session_subscribe(&session_id, None)
        .await
        .unwrap();
    let sub_b = conn_b
        .client
        .session_subscribe(&session_id, None)
        .await
        .unwrap();
    let mut cursor_a = SessionCursor::from_snapshot(&sub_a.snapshot);
    let mut cursor_b = SessionCursor::from_snapshot(&sub_b.snapshot);

    conn_a
        .client
        .session_prompt(
            &session_id,
            vec![PromptContent::Text {
                text: "first".to_string(),
            }],
            StreamingBehavior::FollowUp,
        )
        .await
        .expect("prompt 1");
    wait_for_agent_end(&mut conn_a.events, &mut cursor_a).await;
    wait_for_agent_end(&mut conn_b.events, &mut cursor_b).await;

    // Disconnect client B while client A runs another turn.
    conn_b.stop().await;

    conn_a
        .client
        .session_prompt(
            &session_id,
            vec![PromptContent::Text {
                text: "second".to_string(),
            }],
            StreamingBehavior::FollowUp,
        )
        .await
        .expect("prompt 2");
    wait_for_agent_end(&mut conn_a.events, &mut cursor_a).await;

    // Client B reconnects with stale cursor (log_epoch mismatch forces snapshot adoption).
    let conn_b2 = connect_embedded(&builder).await;
    let mut stale_cursor = cursor_b.clone();
    stale_cursor.log_epoch = stale_cursor.log_epoch.wrapping_add(999);
    let resumed = conn_b2
        .client
        .session_resume(&stale_cursor)
        .await
        .expect("resume");
    assert!(
        !resumed.replayed,
        "epoch mismatch must require snapshot adoption"
    );
    stale_cursor.adopt_snapshot(&resumed.snapshot);
    let mut adopted_cursor = stale_cursor;
    assert_eq!(adopted_cursor.log_epoch, resumed.snapshot.log_epoch);
    assert_eq!(adopted_cursor.seq, resumed.snapshot.seq);
    assert!(resumed.snapshot.messages.len() >= 4);

    // Confirm advance ignores events already behind adopted snapshot seq.
    assert!(
        matches!(
            adopted_cursor.advance(&loom_app_client::SessionEventParams {
                session_id: session_id.clone(),
                log_epoch: resumed.snapshot.log_epoch,
                seq: 0,
                event_id: "stale".to_string(),
                timestamp: 0,
                execution: None,
                frame: None,
                event: SessionEvent::AgentStart,
            }),
            CursorAdvance::Duplicate
        ),
        "stale event before adopted snapshot must be treated as duplicate"
    );

    conn_b2.stop().await;
    conn_a.stop().await;
}

#[test]
fn cross_provider_wire_prompt_cache_hit_ratio_exceeds_ninety_percent() {
    const S3_MARKER: &str = "[ephemeral-tail]";
    let mut system = String::from("You are a deterministic offline eval agent.\n");
    for idx in 0..40 {
        system.push_str(&format!(
            "Invariant {idx:02}: Preserve S0/S1/S2 prefix stability across every step.\n"
        ));
    }
    let tools = vec![
        ToolDefinition {
            name: "read_doc".into(),
            description: "Read a document by id.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
        },
        ToolDefinition {
            name: "verify_doc".into(),
            description: "Verify invariants on a document.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "id": { "type": "string" }, "strict": { "type": "boolean" } },
                "required": ["id"]
            }),
        },
    ];

    let mut history = vec![Message::user("Run the 30-step deterministic check.")];
    let mut requests = Vec::with_capacity(30);
    for step in 0..30 {
        if step > 0 {
            let call_id = format!("eval-call-{step:02}");
            history.push(Message::assistant(vec![
                ContentBlock::text(format!("Step {step} executing.")),
                ContentBlock::tool_call(
                    call_id.clone(),
                    "verify_doc",
                    json!({"id": format!("doc-{step:02}"), "strict": true}),
                ),
            ]));
            history.push(Message::tool_results(vec![ContentBlock::tool_result(
                call_id,
                Some("verify_doc".into()),
                vec![ContentBlock::text(format!("doc-{step:02}: ok"))],
                false,
            )]));
        }
        requests.push(ModelRequest {
            model: "eval-cache-model".into(),
            system: Some(system.clone()),
            messages: history.clone(),
            ephemeral_tail: vec![Message::user(format!("{S3_MARKER} step={step}"))],
            tools: tools.clone(),
            params: ModelParams::default(),
            attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
            prompt_cache_key: Some("eval:cache-key".to_string()),
            ..Default::default()
        });
    }

    let anthropic: Vec<Value> = requests
        .iter()
        .map(|req| build_anthropic_messages_request_with_cache(req, true).unwrap())
        .collect();
    let openai_chat: Vec<Value> = requests
        .iter()
        .map(|req| build_openai_chat_request(req).unwrap())
        .collect();
    let openai_responses: Vec<Value> = requests
        .iter()
        .map(|req| build_openai_responses_request(req).unwrap())
        .collect();

    for (name, format, wire) in [
        ("Anthropic", WireProviderFormat::Anthropic, &anthropic),
        ("OpenAI Chat", WireProviderFormat::OpenAiChat, &openai_chat),
        (
            "OpenAI Responses",
            WireProviderFormat::OpenAiResponses,
            &openai_responses,
        ),
    ] {
        let report = simulate_wire_cache(format, wire, &[S3_MARKER]);
        assert_eq!(
            report.total_s3_breakpoint_violations, 0,
            "{name} must not place breakpoints on S3 tail"
        );
        assert_eq!(
            report.cache_key_changes, 0,
            "{name} cache key must remain stable"
        );
        assert!(
            report.warm_hit_ratio >= 0.90,
            "{name} warm hit ratio {:.4} must be >= 0.90",
            report.warm_hit_ratio
        );
    }
}
