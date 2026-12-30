use std::path::Path;
use std::sync::Arc;

use loom_core::ModelEvent;
use loom_embed::{
    EmbeddingBuilder, ModelCapabilities, ModelCatalog, ModelInfo, RuntimeConfig, SessionEventSink,
};
use loom_ext::abi::UiBrokerBackend;
use loom_providers::Modality;
use loom_testing::{
    MemoryBlobStore, MemorySessionStore, MockUiBroker, MockUiCall, ScriptedProvider,
};
use loom_ui_contract::UiNode;
use tempfile::tempdir;

const UI_SCRIPT: &str = r#"
loom.register_command{
  name = "ask",
  execute = function(args, ctx)
    local handle = ctx.show_ui{ title = "Embed", body = { { type = "text", text = "hello" } } }
    ctx.update_ui(handle, { title = "Embed updated", body = {} })
    local response = ctx.wait_ui(handle)
    return handle.request_id .. ":" .. response.action
  end,
}
"#;

const STATE_DIR_NAME: &str = ".embed-state";

fn write_script(workspace: &Path) {
    let dir = workspace.join(STATE_DIR_NAME).join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("ui.lua"), UI_SCRIPT).unwrap();
}

fn capabilities() -> ModelCapabilities {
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
        ..Default::default()
    }
}

#[tokio::test]
async fn builder_installs_extension_ui_broker_on_sessions() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();
    write_script(&workspace);

    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new("embed-model", "openai", capabilities()));
    let config = RuntimeConfig {
        model: Some("embed-model".to_string()),
        provider: Some("openai".to_string()),
        trust_project: true,
        ..RuntimeConfig::default()
    };
    let provider = Arc::new(ScriptedProvider::new(Vec::<Vec<ModelEvent>>::new()));
    let mock = Arc::new(MockUiBroker::new());
    let sink: Arc<dyn SessionEventSink> = Arc::new(NoopSink);

    let mut session = EmbeddingBuilder::new(&workspace)
        .with_config(config)
        .with_state_dir_name(STATE_DIR_NAME)
        .with_config_dir(&config_dir)
        .with_provider(provider)
        .with_model_catalog(catalog)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_event_sink(sink)
        .with_ui_broker(mock.clone() as Arc<dyn UiBrokerBackend>)
        .build_session()
        .expect("session");

    let output = session
        .session_mut()
        .run_command("ask", "")
        .await
        .expect("command");
    assert_eq!(output, "ui-1:submitted");
    assert!(session.session_mut().take_extension_errors().is_empty());

    let calls = mock.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    match &calls[0] {
        MockUiCall::Show(request) => {
            assert_eq!(request.extension, "ui");
            // `run_command` triggers reload when no load policy fingerprint is set,
            // so the active generation may exceed 1; assert it matches the live host.
            assert_eq!(request.generation, session.session().extension_infos().0);
            assert_eq!(request.document.title.as_deref(), Some("Embed"));
            assert!(matches!(
                request.document.body.as_slice(),
                [UiNode::Text { text, .. }] if text == "hello"
            ));
        }
        other => panic!("unexpected first call: {other:?}"),
    }
    match &calls[1] {
        MockUiCall::Update(handle, document) => {
            assert_eq!(handle.request_id, "ui-1");
            assert_eq!(document.title.as_deref(), Some("Embed updated"));
        }
        other => panic!("unexpected second call: {other:?}"),
    }
    match &calls[2] {
        MockUiCall::Wait(handle) => assert_eq!(handle.request_id, "ui-1"),
        other => panic!("unexpected third call: {other:?}"),
    }
}

struct NoopSink;

impl SessionEventSink for NoopSink {
    fn on_event(&self, _event: &loom_embed::AgentEvent) {}
}
