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
            ..Default::default()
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
    hooks.tools.base_tools.push(Arc::new(EchoOpTool));
    hooks = hooks.with_permission_overlay(Arc::new(PermissionOverlayFn::new(
        |request: &loom_core::PermissionRequest, base, _has_rule| {
            if request.tool_name == "echo_op" {
                PermissionDecision::ask("approve echo_op")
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
        .interaction_resolve_for(&tampered, InteractionResolution::approved())
        .await;
    assert!(mismatch.is_err(), "tampered argument_digest must fail");

    // Authoritative resolution with matching correlation succeeds.
    let resolved = conn1
        .client
        .interaction_resolve_for(&pending, InteractionResolution::approved())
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

struct DynamicS3CounterHook {
    step: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl loom_core::Hook for DynamicS3CounterHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _hook_arg: &loom_core::RequestContext<'_>,
    ) -> Result<Vec<loom_core::ContextItem>, LoomError> {
        let step = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        Ok(vec![
            loom_core::ContextItem::new(
                vec![ContentBlock::text(format!(
                    "[runtime-s3-tail] step={step} goal=preserve-cache-key-continuity"
                ))],
                loom_core::MessageProvenance {
                    source: "eval:goal".to_string(),
                    trust: loom_core::ContextTrust::Trusted,
                    kind: "goal".to_string(),
                },
            )
            .with_priority(loom_core::ContextItem::PRIORITY_GOAL)
            .with_dedupe_key("eval:goal"),
        ])
    }
}

struct FixedTool {
    name: &'static str,
    description: &'static str,
    output: String,
    exposure: loom_core::ToolExposure,
}

#[async_trait]
impl Tool for FixedTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"id": {"type": "string"}}})
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn exposure(&self) -> loom_core::ToolExposure {
        self.exposure
    }

    fn annotations(&self) -> loom_core::ToolAnnotations {
        loom_core::ToolAnnotations {
            read_only_hint: true,
            ..loom_core::ToolAnnotations::default()
        }
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(self.output.clone())
    }
}

struct DeterministicSummarizer;

#[async_trait]
impl loom_session::Summarizer for DeterministicSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        Ok("## Goal\nVerify runtime prompt_cache_key continuity.\n\
            ## Failed Approaches & Error Evidence\nNone.\n\
            ## Recovery Handles\nentry:initial"
            .to_string())
    }
}

/// Drives a real `RuntimeSession` across S3 mutations, sticky deferred tool
/// activation, request-only microcompaction, and durable compaction, then
/// encodes every real request through Anthropic, OpenAI Chat, and OpenAI
/// Responses wire encoders and verifies:
/// - runtime-derived `prompt_cache_key` stays constant across BOTH microcompact
///   and durable compaction epoch switches;
/// - Anthropic keeps all 3 `cache_control` breakpoints strictly on tools,
///   system, and final S2 block (never S3) across the entire trajectory.
#[tokio::test]
async fn runtime_session_prompt_cache_key_and_breakpoints_hold_across_sticky_tools_microcompact_and_compaction()
 {
    use loom_evals::EvalReportCollector;
    use loom_runtime::{
        CompactionSettings, EnvKeys, EpochSwitchReason, PromptParts, ProviderModelConfig,
        ProviderSettings, RuntimeSession, SessionOptions, SessionPaths, build_catalog,
        deterministic_session_cache_key, no_env, resolve_model,
    };
    use loom_session::MicroCompactionConfig;
    use std::sync::Mutex;
    use std::time::Instant;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let clock_now = Arc::new(Mutex::new(Instant::now()));
    let clock_reader = Arc::clone(&clock_now);
    let collector = EvalReportCollector::new();

    // Scripted turns:
    // Turn 1: call `read_chunk` (large read-only result) -> reply.
    // Turn 2: call `tool_search` to activate deferred `trace_inspector` -> reply.
    // Turn 3 (after idle TTL advance -> Microcompact epoch): steady reply.
    // Durable compaction (`session.compact()`) -> DurableCompaction epoch.
    // Turn 4 & 5: post-compaction steady turns.
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_reply("c1", "read_chunk", json!({"id": "chunk-1"})),
        text_reply("read chunk 1"),
        tool_call_reply("ts1", "tool_search", json!({"query": "trace_inspector"})),
        text_reply("activated trace_inspector"),
        text_reply("microcompacted epoch reply"),
        text_reply("post-compaction reply 1"),
        text_reply("post-compaction reply 2"),
    ]));

    let mut config = RuntimeConfig {
        model: Some("cache-e2e-model".to_string()),
        permission_mode: Some("bypass".to_string()),
        prompt_cache: Some(true),
        compaction: Some(CompactionSettings {
            reserve_ratio: Some(0.2),
            keep_turns: Some(1),
            keep_recent_tokens: Some(0),
        }),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "eval-provider".to_string(),
        ProviderSettings {
            kind: "anthropic".to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("EVAL_API_KEY".to_string()),
            prompt_cache: Some(true),
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![ProviderModelConfig {
                id: "cache-e2e-model".to_string(),
                context_window: Some(64_000),
                max_output_tokens: Some(4_096),
                ..ProviderModelConfig::default()
            }],
            ..Default::default()
        },
    );

    let catalog = build_catalog(&config);
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("EVAL_MODEL", "EVAL_PROVIDER", "EVAL_BASE_URL"),
        "cache-e2e-model",
        &no_env,
    )
    .unwrap();
    let paths = SessionPaths::new(&workspace, ".eval-state").with_config_dir(&config_dir);
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_summarizer(Arc::new(DeterministicSummarizer));

    let hooks = RuntimeHooks::new()
        .with_prompt_parts(
            PromptParts::new().with_guidelines(loom_core::PromptSection::new(
                "rules",
                "Rules",
                "Stable S0 rules for deterministic prompt cache verification.\n".repeat(20),
            )),
        )
        .with_tool(Arc::new(FixedTool {
            name: "read_chunk",
            description: "Read a chunk of deterministic test data.",
            output: "CHUNK_BODY_".repeat(400),
            exposure: loom_core::ToolExposure::Direct,
        }))
        .with_tool(Arc::new(FixedTool {
            name: "trace_inspector",
            description: "Deferred trace_inspector tool activated on demand.",
            output: "trace ok".to_string(),
            exposure: loom_core::ToolExposure::Deferred,
        }))
        .with_hook(Arc::new(DynamicS3CounterHook {
            step: std::sync::atomic::AtomicUsize::new(0),
        }))
        .with_session_compaction(true)
        .with_microcompact_config(MicroCompactionConfig {
            keep_batches: 0,
            max_tool_result_chars: 180,
            min_savings_tokens: 100,
            ..MicroCompactionConfig::default()
        })
        .with_idle_cache_ttl(Some(Duration::from_secs(60)))
        .with_projector_clock(Arc::new(move || *clock_reader.lock().unwrap()));

    let mut session = RuntimeSession::new(
        paths,
        config,
        resolved,
        Some(provider.clone()),
        options.with_context_report_observer(collector.clone()),
        hooks,
    )
    .unwrap();
    let expected_key = deterministic_session_cache_key(session.session_id());

    // Turn 1: initial read_chunk tool call + reply.
    session
        .run_turn("read chunk 1", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    // Turn 2: activate deferred `trace_inspector` via tool_search (sticky tail append).
    session
        .run_turn(
            "activate trace_inspector",
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    // Advance clock past idle TTL so Turn 3 opens a Microcompact epoch.
    *clock_now.lock().unwrap() += Duration::from_secs(120);
    session
        .run_turn(
            "trigger microcompact epoch",
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    // Run durable compaction so Turn 4 opens a DurableCompaction epoch.
    session.compact(true).await.unwrap();
    session
        .run_turn(
            "post-compaction turn 1",
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    session
        .run_turn(
            "post-compaction turn 2",
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();

    let requests = provider.requests();
    let reports = collector.reports();
    assert_eq!(requests.len(), 7);
    assert_eq!(reports.len(), 7);

    // Real runtime reports confirm all 3 lifecycle events occurred.
    assert!(
        reports.iter().any(|r| r.tool_activation_extended),
        "expected sticky deferred tool activation in reports: {reports:?}"
    );
    assert!(
        reports
            .iter()
            .any(|r| r.epoch_switch_reason == Some(EpochSwitchReason::Microcompact)),
        "expected Microcompact epoch switch in reports: {reports:?}"
    );
    assert!(
        reports
            .iter()
            .any(|r| r.epoch_switch_reason == Some(EpochSwitchReason::DurableCompaction)),
        "expected DurableCompaction epoch switch in reports: {reports:?}"
    );

    // Every single request carries the exact runtime-derived session cache key.
    for (idx, req) in requests.iter().enumerate() {
        assert_eq!(
            req.prompt_cache_key.as_deref(),
            Some(expected_key.as_str()),
            "request {idx} drifted from session-scoped prompt_cache_key"
        );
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

    let anth_sim = simulate_wire_cache(
        WireProviderFormat::Anthropic,
        &anthropic,
        &["[runtime-s3-tail]"],
    );
    assert_eq!(
        anth_sim.total_s3_breakpoint_violations, 0,
        "Anthropic must never place cache_control on S3 across any epoch"
    );
    for stats in &anth_sim.turns {
        assert_eq!(
            stats.breakpoint_positions.len(),
            3,
            "turn {} expected 3 Anthropic breakpoints (tools, system, S2)",
            stats.turn
        );
    }

    for (name, format, wire) in [
        ("OpenAI Chat", WireProviderFormat::OpenAiChat, &openai_chat),
        (
            "OpenAI Responses",
            WireProviderFormat::OpenAiResponses,
            &openai_responses,
        ),
    ] {
        let sim = simulate_wire_cache(format, wire, &["[runtime-s3-tail]"]);
        assert_eq!(
            sim.cache_key_changes, 0,
            "{name} prompt_cache_key must stay constant across microcompact and durable compaction"
        );
        for stats in &sim.turns {
            assert_eq!(stats.cache_key.as_deref(), Some(expected_key.as_str()));
        }
        // Final steady post-compaction turn reuses S0 + S1 + prior S2 prefix cleanly.
        assert!(
            sim.turns[6].hit_ratio >= 0.85,
            "{name} final steady post-compaction hit ratio {:.4} unexpectedly low",
            sim.turns[6].hit_ratio
        );
    }
}
