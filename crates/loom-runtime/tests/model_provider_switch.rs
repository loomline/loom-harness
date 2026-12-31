#![cfg(feature = "app-server")]

mod session_support;

use std::sync::Arc;

use loom_app_server::{BackendRequest, ServerConfig, serve};
use loom_core::{Message, ModelEvent};
use loom_protocol::{SessionEventParams, methods, read_frame, write_frame};
use loom_runtime::{
    AppServerFactoryBuilder, ProviderModelConfig, ProviderSettings, RuntimeConfig, RuntimeHooks,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::TestEnv;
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
