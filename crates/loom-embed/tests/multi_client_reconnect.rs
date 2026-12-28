use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_app_client::{
    AppClient, ClientConfig, ClientEvent, CursorAdvance, EventStream, InteractionResolution,
    PendingInteraction, PromptContent, SessionCursor, SessionEvent, StreamingBehavior,
    connect_stream,
};
use loom_core::{
    ContentBlock, LoomError, Message, ModelEvent, ModelProvider, PermissionDecision, Role,
    StopReason, Tool, ToolContext, ToolResult,
};
use loom_embed::{
    EmbeddingBuilder, ModelCapabilities, ModelCatalog, ModelInfo, RuntimeConfig, RuntimeHooks,
    SessionOwnershipRegistry,
};
use loom_providers::Modality;
use loom_runtime::PermissionOverlayFn;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const STATE_DIR_NAME: &str = ".embed-state";

struct GuardedTool;

#[async_trait]
impl Tool for GuardedTool {
    fn name(&self) -> &str {
        "guarded_op"
    }

    fn description(&self) -> &str {
        "Test guarded operation"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"value": {"type": "string"}}})
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let value = args.get("value").and_then(Value::as_str).unwrap_or("ok");
        ToolResult::text(format!("ran:{value}"))
    }
}

struct Connection {
    client: AppClient,
    events: EventStream,
    server: JoinHandle<Result<(), LoomError>>,
}

impl Connection {
    async fn stop(self) {
        let Connection {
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

async fn connect_embedded(builder: &EmbeddingBuilder) -> Connection {
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (reader, writer) = tokio::io::split(server_io);
    let builder = builder.clone();
    let server = tokio::spawn(async move { builder.serve_app_server(reader, writer).await });
    let (client, events) = connect_stream(client_io, ClientConfig::new("embed-client", "0.1.0"))
        .await
        .expect("connect");
    client.initialize().await.expect("initialize");
    Connection {
        client,
        events,
        server,
    }
}

fn model_catalog(model: &str) -> ModelCatalog {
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
            prompt_caching: false,
            structured_output: Default::default(),
            pricing: None,
        },
    ));
    catalog
}

fn tool_call_events(id: &str, name: &str, args: Value) -> Vec<ModelEvent> {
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

fn text_events(text: &str) -> Vec<ModelEvent> {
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
async fn shared_ownership_fans_out_resolves_authoritatively_and_reconnects() {
    let dir = tempdir().unwrap();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        tool_call_events("call-1", "guarded_op", json!({"value": "alpha"})),
        text_events("completed after approval"),
    ]));
    let store = Arc::new(MemorySessionStore::default());
    let blobs = Arc::new(MemoryBlobStore::default());
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let mut hooks = RuntimeHooks::default();
    hooks.base_tools.push(Arc::new(GuardedTool));
    hooks.permission_overlay = Some(Arc::new(PermissionOverlayFn::new(
        |request: &loom_core::PermissionRequest, base, _has_rule| {
            if request.tool_name == "guarded_op" {
                PermissionDecision::Ask {
                    reason: "confirm guarded_op".to_string(),
                }
            } else {
                base
            }
        },
    )));

    let builder = EmbeddingBuilder::new(dir.path())
        .with_state_dir_name(STATE_DIR_NAME)
        .with_config(RuntimeConfig {
            model: Some("embed-test".to_string()),
            provider: Some("openai".to_string()),
            ..RuntimeConfig::default()
        })
        .with_model_catalog(model_catalog("embed-test"))
        .with_provider(provider)
        .with_session_store(store)
        .with_blob_store(blobs)
        .with_hooks(hooks)
        .with_ownership(ownership)
        .without_extensions();

    let mut conn1 = connect_embedded(&builder).await;
    let mut conn2 = connect_embedded(&builder).await;

    let session_id = conn1.client.session_create(None).await.unwrap().session_id;
    let sub1 = conn1
        .client
        .session_subscribe(&session_id, None)
        .await
        .unwrap();
    let sub2 = conn2
        .client
        .session_subscribe(&session_id, None)
        .await
        .unwrap();

    let mut cursor1 = SessionCursor::from_snapshot(&sub1.snapshot);
    let mut cursor2 = SessionCursor::from_snapshot(&sub2.snapshot);

    // Send prompt from connection 1 with idempotency key and expected revision.
    conn1
        .client
        .session_prompt_with_options(
            &session_id,
            vec![PromptContent::Text {
                text: "run guarded".to_string(),
            }],
            StreamingBehavior::FollowUp,
            Some("req-embed-1".to_string()),
            Some(sub1.snapshot.commit_seq),
        )
        .await
        .expect("prompt");

    // Both connections receive the fanned-out InteractionPending event.
    let pending1 = wait_for_pending(&mut conn1.events).await;
    let pending2 = wait_for_pending(&mut conn2.events).await;
    assert_eq!(pending1.id, pending2.id);
    assert_eq!(pending1.session_id.as_deref(), Some(session_id.as_str()));
    assert!(pending1.argument_digest.is_some());

    // Connection 2 resolves authoritatively forwarding all correlation fields.
    let resolved = conn2
        .client
        .interaction_resolve_for(&pending2, InteractionResolution::approved())
        .await
        .expect("resolve for");
    assert_eq!(resolved.interaction_id, pending2.id);

    // Both connections observe completion.
    wait_for_agent_end(&mut conn1.events, &mut cursor1).await;
    wait_for_agent_end(&mut conn2.events, &mut cursor2).await;

    // Disconnect connection 2 and reconnect cleanly with a fresh connection.
    let saved_cursor = cursor2.clone();
    conn2.stop().await;

    let conn3 = connect_embedded(&builder).await;
    let resumed = conn3
        .client
        .session_resume(&SessionCursor::new(&session_id, saved_cursor.log_epoch, 0))
        .await
        .expect("resume after reconnect");
    assert_eq!(resumed.snapshot.session_id, session_id);
    assert!(resumed.snapshot.pending_interactions.is_empty());

    let mut cursor3 = SessionCursor::from_snapshot(&resumed.snapshot);
    assert_eq!(
        cursor3.advance(&loom_app_client::SessionEventParams {
            session_id: session_id.clone(),
            log_epoch: resumed.snapshot.log_epoch,
            seq: resumed.snapshot.seq,
            event_id: "evt-dup".to_string(),
            timestamp: 0,
            execution: Some(loom_core::ExecutionRef::new(
                &session_id,
                "agent-root",
                "inv-dup",
            )),
            frame: Some(loom_core::ExecutionFrame::default()),
            event: SessionEvent::AgentStart,
        }),
        CursorAdvance::Duplicate
    );

    conn1.stop().await;
    conn3.stop().await;
}
