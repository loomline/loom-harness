//! Settled dispatch and extension control draining for directly built sessions.

#![cfg(feature = "extensions")]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{AgentEndReason, CancellationToken, LoomError, Message, ModelEvent};
use loom_embed::{
    EmbeddingBuilder, ExtensionHostSpec, MemoryApiKeyStore, ModelCapabilities, ModelCatalog,
    ModelInfo, RuntimeConfig,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, EVENT_SUBSCRIBE, ExtensionContribution,
    ExtensionOrigin, HostServiceRouter, LifecycleEvent, SERVICE_SESSION_CONTROL, SESSION_CONTROL,
    ServiceCall, UI_REQUEST,
};
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_runtime::InMemoryRuntimeSource;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;
use tempfile::tempdir;

const STATE_DIR_NAME: &str = ".embed-state";

#[derive(Debug, Clone, PartialEq)]
struct SettledRecord {
    trigger: Option<String>,
    reason: Option<AgentEndReason>,
    error: Option<LoomError>,
}

struct ControlSettledExt {
    records: Arc<Mutex<Vec<SettledRecord>>>,
    control_errors: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl NativeExtension for ControlSettledExt {
    fn id(&self) -> &str {
        "control-ext"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("control-ext")
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "control-ext".to_string(),
            name: "control-ext".to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            requires: vec![
                EVENT_SUBSCRIBE.to_string(),
                SESSION_CONTROL.to_string(),
                UI_REQUEST.to_string(),
            ],
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new("control-ext", self.origin()))
    }

    async fn on_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        if let LifecycleEvent::AgentSettled { reason, error, .. } = event {
            self.records
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(SettledRecord {
                    trigger: scope.trigger.clone(),
                    reason,
                    error,
                });
            let result = router
                .invoke(ServiceCall {
                    extension_id: "control-ext".to_string(),
                    generation,
                    scope,
                    cancel: CancellationToken::new(),
                    service: SERVICE_SESSION_CONTROL.to_string(),
                    method: "shutdown".to_string(),
                    params: json!({}),
                    lease: None,
                })
                .await;
            if let Err(err) = result {
                self.control_errors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(err.to_string());
            }
        }
        Ok(())
    }
}

fn test_catalog() -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "embed-model",
        "openai",
        ModelCapabilities {
            context_window: 32_000,
            max_output_tokens: 2_048,
            input_modalities: vec![loom_providers::Modality::Text],
            output_modalities: vec![loom_providers::Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            structured_output: Default::default(),
            pricing: None,
            ..Default::default()
        },
    ));
    catalog
}

fn response(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

fn session_builder(
    workspace: &std::path::Path,
    provider: Arc<ScriptedProvider>,
    records: Arc<Mutex<Vec<SettledRecord>>>,
    control_errors: Arc<Mutex<Vec<String>>>,
) -> EmbeddingBuilder {
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "memory-key");
    let ext = Arc::new(ControlSettledExt {
        records,
        control_errors,
    });
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let source = Arc::new(InMemoryRuntimeSource::new(adapter.extension_specs()));
    let spec = ExtensionHostSpec::new()
        .with_default_runtime("native")
        .with_adapter(adapter)
        .with_source(source);
    EmbeddingBuilder::new(workspace)
        .with_config(RuntimeConfig {
            model: Some("embed-model".to_string()),
            provider: Some("openai".to_string()),
            ..RuntimeConfig::default()
        })
        .with_state_dir_name(STATE_DIR_NAME)
        .with_provider(provider)
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(keys)
        .with_extension_host_spec(spec)
}

#[tokio::test]
async fn embedded_turn_dispatches_settled_and_applies_shutdown_control() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let records = Arc::new(Mutex::new(Vec::new()));
    let control_errors = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![response("reply")]));
    let builder = session_builder(
        &workspace,
        provider,
        Arc::clone(&records),
        Arc::clone(&control_errors),
    );
    let mut session = builder.build_session().expect("session");
    let controller = session
        .session()
        .extension_controller()
        .expect("extension controller")
        .clone();
    controller
        .admitter
        .set_last_trigger(session.session_id(), "before-shutdown");

    let reason = session.run_prompt("hello").await.expect("turn");
    assert_eq!(reason, AgentEndReason::Completed);

    assert!(control_errors.lock().unwrap().is_empty());
    let records = records.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].trigger.as_deref(), Some("user"));
    assert_eq!(records[0].reason, Some(AgentEndReason::Completed));
    assert_eq!(records[0].error, None);
    assert!(
        controller
            .session_control
            .take_control_requests()
            .is_empty(),
        "control requests issued by settled handlers must be drained after dispatch"
    );
    assert!(
        session.session().take_extension_state_updates().is_empty()
            && controller.admitter.queued_wake_count(session.session_id()) == 0,
        "shutdown control clears per-session extension state"
    );
}

#[tokio::test]
async fn embedded_run_turn_reports_error_reason_to_settled_handlers() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let records = Arc::new(Mutex::new(Vec::new()));
    let control_errors = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        LoomError::provider("provider failed"),
    )]]));
    let builder = session_builder(
        &workspace,
        provider,
        Arc::clone(&records),
        Arc::clone(&control_errors),
    );
    let mut session = builder.build_session().expect("session");
    let controller = session
        .session()
        .extension_controller()
        .expect("extension controller")
        .clone();

    let mut events = Vec::new();
    let reason = session
        .run_turn(
            loom_embed::TurnRequest::new("hello")
                .with_on_event(&mut |event| events.push(event.clone())),
        )
        .await
        .expect("agent error ends the turn with an error reason");
    assert_eq!(reason, AgentEndReason::Error);

    assert!(control_errors.lock().unwrap().is_empty());
    let records = records.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].trigger.as_deref(), Some("user"));
    assert_eq!(records[0].reason, Some(AgentEndReason::Error));
    assert_eq!(records[0].error, None);
    assert!(
        controller
            .session_control
            .take_control_requests()
            .is_empty(),
        "control requests issued by settled handlers must be drained after dispatch"
    );
}
