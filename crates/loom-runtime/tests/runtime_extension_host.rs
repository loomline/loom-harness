mod extension_support;
mod session_support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ExtensionUiBroker as HostUiBroker, ExtensionUiHandle as HostUiHandle,
    ExtensionUiRequest as HostUiRequest,
};
use loom_core::{CancellationToken, LoomError};
use loom_ext::abi::{
    AbiExecutionScope, ExtensionLoadError, HostServiceRouter, SERVICE_INPUT_ADMISSION,
    SERVICE_JOBS, SERVICE_NESTED_TOOL, SERVICE_SESSION_CONTROL, SERVICE_SESSION_LOG, SERVICE_UI,
    ServiceError, UiBrokerBackend,
};
use loom_protocol::results::CommandKind;
use loom_runtime::{RuntimeConfig, RuntimeHooks, RuntimeUiBrokerBridge, SessionOptions};
use loom_testing::ScriptedProvider;
use loom_ui_contract::{ExtensionUiAction, ExtensionUiRequest, ExtensionUiResponse, UiDocument};
use session_support::TestEnv;

use extension_support::{RecordingAdapter, RecordingSource, TestCommand, TestExt, spec_with};

struct RecordingHostBroker {
    session_id: Mutex<Option<String>>,
}

#[async_trait]
impl HostUiBroker for RecordingHostBroker {
    async fn show(&self, request: HostUiRequest) -> Result<HostUiHandle, LoomError> {
        *self
            .session_id
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(request.session_id.clone());
        Ok(HostUiHandle {
            request_id: "ui-1".to_string(),
            session_id: request.session_id,
            extension: request.extension,
            generation: request.generation,
        })
    }

    async fn update(&self, _handle: &HostUiHandle, _document: UiDocument) -> Result<(), LoomError> {
        Ok(())
    }

    async fn close(
        &self,
        _handle: &HostUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn wait(&self, _handle: &HostUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        Ok(ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            values: std::collections::BTreeMap::new(),
            action_id: None,
        })
    }
}

fn config_with_extensions() -> RuntimeConfig {
    RuntimeConfig {
        model: Some("embed-model".to_string()),
        provider: Some("openai".to_string()),
        trust_project: true,
        extensions: std::collections::BTreeMap::from([(
            "fake-ext".to_string(),
            serde_json::json!({"enabled": true, "mode": "fast"}),
        )]),
        ..RuntimeConfig::default()
    }
}

#[tokio::test]
async fn session_loads_injected_extension_host_with_standard_abi_services() {
    let env = TestEnv::new();
    let ext = Arc::new(
        TestExt::new("fake-ext").with_command(Arc::new(TestCommand::new(
            "fake-cmd",
            "fake command",
            "fake",
        ))),
    );
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    adapter.set_runtime_errors(vec![ExtensionLoadError {
        extension_id: "fake-ext".to_string(),
        runtime_kind: "native".to_string(),
        message: "runtime warning".to_string(),
        detail: None,
    }]);
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    source.set_load_errors(vec![ExtensionLoadError {
        extension_id: "fake-ext".to_string(),
        runtime_kind: "native".to_string(),
        message: "load warning".to_string(),
        detail: None,
    }]);
    let spec = spec_with(adapter.clone(), source.clone());

    let config = config_with_extensions();
    let resolved = env.resolved(&config, "embed-model");
    let options = SessionOptions::new()
        .with_session_store(env.store.clone())
        .with_blob_store(env.blob.clone())
        .with_api_key_store(env.api_keys.clone())
        .with_config_dir(env.config_dir.clone())
        .with_extension_host_spec(spec);
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        options,
        RuntimeHooks::default(),
    )
    .expect("session with injected extension host");

    let contexts = source.contexts();
    assert_eq!(contexts.len(), 1);
    let ctx = &contexts[0];
    assert_eq!(ctx.layout.workspace_root(), env.workspace.as_path());
    assert_eq!(ctx.layout.state_dir(), env.workspace.join(".host-state"));
    assert_eq!(ctx.layout.config_dir(), Some(env.config_dir.as_path()));
    assert!(ctx.workspace_trusted);
    assert!(ctx.extension_configs.contains_key("fake-ext"));
    assert!(ctx.host_capabilities.supports("tool:register"));

    let scope = AbiExecutionScope::root(session.session_id());
    let controller = session
        .extension_controller()
        .expect("extension controller");
    let router = controller.host.router();
    for service in [
        SERVICE_INPUT_ADMISSION,
        SERVICE_JOBS,
        SERVICE_SESSION_CONTROL,
        SERVICE_SESSION_LOG,
        SERVICE_NESTED_TOOL,
        SERVICE_UI,
    ] {
        let err = router
            .invoke(loom_ext::abi::ServiceCall {
                extension_id: "fake-ext".to_string(),
                generation: 1,
                scope: scope.clone(),
                cancel: CancellationToken::new(),
                service: service.to_string(),
                method: "__probe__".to_string(),
                params: serde_json::json!({}),
                lease: None,
            })
            .await
            .unwrap_err();
        assert!(
            !matches!(err, ServiceError::ServiceUnavailable { .. }),
            "ABI service `{service}` must be registered, got {err:?}"
        );
    }

    let (generation, infos) = session.extension_infos();
    assert_eq!(generation, 1);
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].name, "fake-ext");
    let commands = session.protocol_command_infos();
    let command = commands
        .iter()
        .find(|command| command.name == "fake-cmd")
        .expect("extension command");
    assert_eq!(command.kind, CommandKind::Extension);

    // Drain initial load + runtime errors before `run_command`, which reloads when
    // no source-fingerprint policy is installed.
    let errors = session.take_extension_errors();
    assert!(errors.iter().any(|error| error.contains("load warning")));
    assert!(errors.iter().any(|error| error.contains("runtime warning")));

    assert_eq!(
        session.run_command("fake-cmd", "hi").await.unwrap(),
        "fake:hi"
    );
}

#[tokio::test]
async fn runtime_ui_broker_bridge_fails_closed_until_broker_is_installed() {
    let env = TestEnv::new();
    let ext = Arc::new(TestExt::new("fake-ext"));
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let config = config_with_extensions();
    let resolved = env.resolved(&config, "embed-model");
    let options = env
        .options()
        .with_config_dir(env.config_dir.clone())
        .with_extension_host_spec(spec_with(adapter, source));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        options,
        RuntimeHooks::default(),
    )
    .unwrap();

    let scope = AbiExecutionScope::root(session.session_id());
    let request = ExtensionUiRequest {
        extension: "fake-ext".to_string(),
        generation: 1,
        document: UiDocument {
            title: Some("Hello".to_string()),
            body: Vec::new(),
            actions: Vec::new(),
        },
    };
    let broker = RuntimeUiBrokerBridge::new(session.extension_ui_slot());
    let error = broker
        .show(
            &scope,
            "fake-ext",
            request.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ServiceError::ServiceUnavailable { .. }),
        "{error:?}"
    );

    let recording = Arc::new(RecordingHostBroker {
        session_id: Mutex::new(None),
    });
    session.set_extension_ui_broker(Some(recording.clone()));
    let handle = broker
        .show(&scope, "fake-ext", request, CancellationToken::new())
        .await
        .expect("broker installed");
    assert_eq!(handle.request_id, "ui-1");
    assert_eq!(
        recording
            .session_id
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_deref(),
        Some("session-1")
    );
    let response = broker
        .wait(&scope, "fake-ext", &handle, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(response.action, ExtensionUiAction::Submitted);
}
