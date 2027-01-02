#![cfg(feature = "app-server")]

use std::sync::Arc;

use crate::session_support::TestEnv;
use loom_app_server::{BackendRequest, ServerConfig, serve};
use loom_core::{Message, ModelEvent};
use loom_protocol::{SessionEventParams, methods, read_frame, write_frame};
use loom_runtime::{
    AppServerFactoryBuilder, ProviderModelConfig, ProviderSettings, RuntimeConfig, RuntimeHooks,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt, BufReader};

fn duplicate_model_config() -> RuntimeConfig {
    let model = ProviderModelConfig {
        id: "shared-model".to_string(),
        context_window: Some(32_000),
        max_output_tokens: Some(4_000),
        supports_images: Some(false),
        prompt_caching: Some(false),
        reasoning: Some(false),
        supports_tool_call: Some(true),
        pricing: None,
        ..Default::default()
    };
    let mut config = RuntimeConfig {
        model: Some("shared-model".to_string()),
        provider: Some("provider-a".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "provider-a".to_string(),
        ProviderSettings {
            kind: "openai-compatible".to_string(),
            api: Some("openai-chat".to_string()),
            base_url: Some("http://127.0.0.1:1/a".to_string()),
            api_key_env: None,
            prompt_cache: None,
            cache_retention: None,
            request_flavor: None,
            compat: None,
            models: vec![model.clone()],
            ..Default::default()
        },
    );
    config.providers.insert(
        "provider-b".to_string(),
        ProviderSettings {
            kind: "openai-compatible".to_string(),
            api: Some("anthropic-messages".to_string()),
            base_url: Some("http://127.0.0.1:2/b".to_string()),
            api_key_env: None,
            prompt_cache: None,
            cache_retention: None,
            request_flavor: None,
            compat: None,
            models: vec![model],
            ..Default::default()
        },
    );
    config
}

async fn call(
    reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: &mut (impl AsyncWrite + Unpin),
    id: u64,
    method: &str,
    params: Value,
) -> (Value, Vec<SessionEventParams>) {
    let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    write_frame(writer, &serde_json::to_string(&req).unwrap())
        .await
        .unwrap();
    writer.flush().await.unwrap();
    let mut events = Vec::new();
    loop {
        let frame = read_frame(reader, 4 * 1024 * 1024)
            .await
            .unwrap()
            .expect("server frame");
        let msg: Value = serde_json::from_slice(&frame).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("session/event") {
            let params: SessionEventParams = serde_json::from_value(msg["params"].clone()).unwrap();
            events.push(params);
            continue;
        }
        assert_eq!(msg["id"], id, "unexpected message: {msg}");
        return (msg, events);
    }
}

#[tokio::test]
async fn set_model_with_explicit_provider_switches_among_duplicate_model_ids() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let factory = AppServerFactoryBuilder::new(env.paths(), duplicate_model_config())
        .with_options(env.options())
        .with_hooks(RuntimeHooks::default())
        .with_provider(provider)
        .build_sync();
    // Sanity check: the factory populates SessionInfo.provider for provider-a.
    let direct = factory(BackendRequest {
        session_id: None,
        model: None,
        cwd: None,
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .unwrap();
    let initial_info = serde_json::to_value(direct.session_info()).unwrap();
    assert_eq!(initial_info["model"], "shared-model");
    assert_eq!(initial_info["provider"], "provider-a");
    drop(direct);

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let server = tokio::spawn(serve(
        server_read,
        server_write,
        ServerConfig::new(env.blob.clone()),
        factory,
    ));
    let (read, mut write) = tokio::io::split(client_io);
    let mut reader = BufReader::new(read);

    let (init, _) = call(
        &mut reader,
        &mut write,
        1,
        methods::INITIALIZE,
        json!({"client_info": {"name": "test", "version": "0.1.0"}}),
    )
    .await;
    assert!(init.get("result").is_some(), "init failed: {init}");

    let (created, _) = call(
        &mut reader,
        &mut write,
        2,
        methods::SESSION_CREATE,
        json!({}),
    )
    .await;
    let session_id = created["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (switched, events) = call(
        &mut reader,
        &mut write,
        3,
        methods::SESSION_SET_MODEL,
        json!({
            "session_id": session_id,
            "model": "shared-model",
            "provider": "provider-b"
        }),
    )
    .await;
    assert_eq!(switched["result"]["model"], "shared-model");
    assert_eq!(switched["result"]["provider"], "provider-b");

    let (loaded, _) = call(
        &mut reader,
        &mut write,
        4,
        methods::SESSION_LOAD,
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(
        loaded["result"]["snapshot"]["info"]["model"],
        "shared-model"
    );
    assert_eq!(
        loaded["result"]["snapshot"]["info"]["provider"],
        "provider-b"
    );
    assert!(
        events.iter().any(|ev| {
            serde_json::to_value(&ev.event).ok().is_some_and(|v| {
                v["type"] == "state_changed" && v["info"]["provider"] == "provider-b"
            })
        }),
        "expected state_changed with provider-b, got {events:?}"
    );

    // Contradictory prefix vs explicit provider must fail closed.
    let (mismatch, _) = call(
        &mut reader,
        &mut write,
        5,
        methods::SESSION_SET_MODEL,
        json!({
            "session_id": session_id,
            "model": "provider-a/shared-model",
            "provider": "provider-b"
        }),
    )
    .await;
    assert!(
        mismatch.get("error").is_some(),
        "expected error on conflicting provider/model pair, got {mismatch}"
    );

    drop(write);
    drop(reader);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("server exits cleanly on client EOF");

    // Switch back via the lock-free handle to provider-a directly through RuntimeSessionBackend.
    let handle_backend =
        loom_runtime::AppServerFactoryBuilder::new(env.paths(), duplicate_model_config())
            .with_options(env.options())
            .with_hooks(RuntimeHooks::default())
            .with_provider(Arc::new(ScriptedProvider::new(vec![])))
            .build_sync()(BackendRequest {
            session_id: Some(session_id.clone()),
            model: None,
            cwd: None,
            profile: None,
            capabilities: loom_app_server::BackendCapabilities::default(),
        })
        .unwrap();
    let handle = handle_backend.model_switch_handle().unwrap();
    let outcome = handle
        .request_model_switch_with_provider("shared-model", Some("provider-a"))
        .unwrap();
    assert_eq!(
        outcome,
        loom_app_server::ModelSwitchOutcome::Queued {
            model: "shared-model".to_string(),
            provider: Some("provider-a".to_string()),
        }
    );
    let err = handle
        .request_model_switch_with_provider("provider-b/shared-model", Some("provider-a"))
        .unwrap_err();
    assert_eq!(err.kind, loom_core::ErrorKind::InvalidRequest);
    let _ = handle_backend.model();
}

#[tokio::test]
async fn mid_turn_model_switch_updates_request_projector_limits_on_applied() {
    use async_trait::async_trait;
    use loom_core::{ContentBlock, Hook, LoomError, ModelRequest, ReadonlyContext, Verdict};
    use loom_runtime::RuntimeSession;

    let env = TestEnv::new();
    let mut config = RuntimeConfig {
        model: Some("large-model".to_string()),
        provider: Some("custom".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "custom".to_string(),
        ProviderSettings {
            kind: "openai-compatible".to_string(),
            api: Some("openai-chat".to_string()),
            base_url: Some("http://127.0.0.1:1/v1".to_string()),
            models: vec![
                ProviderModelConfig {
                    id: "large-model".to_string(),
                    context_window: Some(128_000),
                    max_output_tokens: Some(8_000),
                    ..Default::default()
                },
                ProviderModelConfig {
                    id: "small-model".to_string(),
                    context_window: Some(8_000),
                    max_output_tokens: Some(1_000),
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::ToolCall {
                id: "tc-1".to_string(),
                name: "noop".to_string(),
                arguments: json!({}),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));

    type ObservedLimits = Arc<std::sync::Mutex<Vec<(Option<usize>, Option<usize>)>>>;
    let observed_limits: ObservedLimits = Arc::new(std::sync::Mutex::new(Vec::new()));
    let queued_handle: Arc<std::sync::Mutex<Option<Arc<dyn loom_app_server::ModelSwitchHandle>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let projector_ref: Arc<std::sync::Mutex<Option<Arc<loom_runtime::RuntimeRequestProjector>>>> =
        Arc::new(std::sync::Mutex::new(None));

    struct QueueSwitchHook {
        handle: Arc<std::sync::Mutex<Option<Arc<dyn loom_app_server::ModelSwitchHandle>>>>,
        projector: Arc<std::sync::Mutex<Option<Arc<loom_runtime::RuntimeRequestProjector>>>>,
        observed: ObservedLimits,
        switched: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Hook for QueueSwitchHook {
        async fn before_provider_request(
            &self,
            _ctx: &ReadonlyContext,
            _request: &mut ModelRequest,
        ) -> Result<Verdict, LoomError> {
            if let Some(projector) = self.projector.lock().unwrap().as_ref() {
                self.observed.lock().unwrap().push((
                    projector.input_limit_tokens(),
                    projector.soft_limit_tokens(),
                ));
            }
            if !self
                .switched
                .swap(true, std::sync::atomic::Ordering::SeqCst)
                && let Some(handle) = self.handle.lock().unwrap().as_ref()
            {
                let _ = handle.request_model_switch("small-model")?;
            }
            Ok(Verdict::Continue)
        }
    }

    let mut hooks = RuntimeHooks::new();
    hooks.hooks.add(Arc::new(QueueSwitchHook {
        handle: Arc::clone(&queued_handle),
        projector: Arc::clone(&projector_ref),
        observed: Arc::clone(&observed_limits),
        switched: std::sync::atomic::AtomicBool::new(false),
    }));
    hooks
        .tools
        .base_tools
        .push(Arc::new(crate::session_support::TestTool::new("noop")));

    let resolved = env.resolved(&config, "large-model");
    let session = RuntimeSession::new(
        env.paths(),
        config.clone(),
        resolved,
        Some(provider),
        env.options(),
        hooks,
    )
    .unwrap();
    let expected_small = config
        .compaction_config(session.model_info_for("small-model").unwrap())
        .context_budget();
    let expected_large = config
        .compaction_config(session.model_info_for("large-model").unwrap())
        .context_budget();
    *projector_ref.lock().unwrap() = Some(Arc::clone(session.request_projector()));

    let mut backend = loom_runtime::RuntimeSessionBackend::new(session);
    *queued_handle.lock().unwrap() = Some(backend.model_switch_handle().unwrap());

    use loom_app_server::SessionBackend;
    backend
        .run_turn(
            loom_core::AgentInput::text("go"),
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();

    let limits = observed_limits.lock().unwrap().clone();
    assert_eq!(limits.len(), 2, "expected two provider requests in turn");
    assert_eq!(
        limits[0],
        (
            Some(expected_large.input_limit()),
            Some(expected_large.soft_limit())
        )
    );
    assert_eq!(
        limits[1],
        (
            Some(expected_small.input_limit()),
            Some(expected_small.soft_limit())
        ),
        "second request in the same turn must enforce small-model limits immediately after on_applied"
    );
}
