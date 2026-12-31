//! Phase 4A secondary-host proofs with zero `loom-coding-agent` dependency.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use loom_artifacts::BlobStore;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaKind,
    MediaSource, Message, Middleware, MiddlewareContext, MiddlewarePoint, ModelAttemptContext,
    ModelEvent, ModelParams, ModelProvider, ModelRequest, ModelStream, Next, Role,
};
use loom_embed::{
    EmbeddingBuilder, MemoryApiKeyStore, ModelCapabilities, ModelCatalog, ModelInfo, RuntimeConfig,
};
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin,
    HostCapabilities, HostServiceRouter, PROVIDER_REGISTER, ProviderContribution,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
};
use loom_providers::{
    AuthProvider, Modality, OpenAiChatProvider, RequestParts, StructuredOutputSupport, WireApi,
};
use loom_runtime::MediaMiddleware;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn text_caps() -> ModelCapabilities {
    ModelCapabilities {
        context_window: 64_000,
        max_output_tokens: 4_096,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        structured_output: StructuredOutputSupport::Tool,
        pricing: None,
        ..Default::default()
    }
}

struct ExtProviderWithCatalog {
    id: String,
    provider_name: String,
    model_id: String,
    provider: Arc<dyn ModelProvider>,
}

impl NativeExtension for ExtProviderWithCatalog {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        let mut manifest = AbiManifest::minimal(&self.id, "0.1.0");
        manifest.requires = vec![PROVIDER_REGISTER.to_string()];
        manifest.runtime = Some("native".to_string());
        manifest
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let model_desc = json!({
            "id": self.model_id,
            "provider": self.provider_name,
            "api": "openai-chat",
            "context_window": 96_000,
            "max_output_tokens": 8_192,
            "input_modalities": ["text", "image"],
            "tool_call": true,
            "structured_output": "native"
        });
        let mut contribution = ExtensionContribution::new(&self.id, self.origin());
        contribution.providers.push(
            ProviderContribution::new(self.provider_name.clone(), Arc::clone(&self.provider))
                .with_catalog_models(vec![model_desc]),
        );
        Ok(contribution)
    }
}

#[tokio::test]
async fn extension_catalog_models_merge_into_runtime_session_catalog() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let mut base_catalog = ModelCatalog::new();
    base_catalog.insert(ModelInfo::new("base-model", "base", text_caps()));

    let ext_provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("from ext"),
    )]]));
    let ext = Arc::new(ExtProviderWithCatalog {
        id: "secondary-provider".into(),
        provider_name: "ext-gw".into(),
        model_id: "ext-vision".into(),
        provider: ext_provider.clone(),
    });
    let manifest = ext.manifest();
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let host_caps = HostCapabilities::standard();
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .with_capabilities(host_caps.tokens().iter().map(str::to_string))
            .build(),
    );
    let spec = ExtensionLoadSpec {
        id: "secondary-provider".into(),
        origin: ExtensionOrigin::extension("secondary-provider"),
        manifest,
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    };
    let source = InMemoryExtensionSource::new(vec![spec]);
    let report = host
        .load(&source, AbiExecutionScope::root("init"))
        .await
        .unwrap();
    assert!(
        report.load_errors.is_empty(),
        "load errors: {:?}",
        report.load_errors
    );
    assert_eq!(
        host.contributions().providers().count(),
        1,
        "expected registered provider contribution"
    );

    let config = RuntimeConfig {
        model: Some("base-model".into()),
        provider: Some("base".into()),
        permission_mode: Some("bypass".into()),
        ..RuntimeConfig::default()
    };

    let keys = Arc::new(MemoryApiKeyStore::new());
    let store = Arc::new(MemorySessionStore::new());
    let mut session = EmbeddingBuilder::new(&workspace)
        .with_config(config)
        .with_state_dir_name(".host-state")
        .with_model_catalog(base_catalog)
        .with_api_key_store(keys)
        .with_session_store(store)
        .with_composite_host(host)
        .with_provider(Arc::new(ScriptedProvider::new(vec![vec![
            ModelEvent::Message(Message::assistant_text("base ok")),
        ]])))
        .build_session()
        .unwrap();

    let info = session
        .model_catalog()
        .get_by_key(&WireApi::OpenAiChat, Some("ext-gw"), "ext-vision")
        .expect("extension catalog_models must merge into effective catalog");
    assert_eq!(info.declared.context_window, 96_000);
    assert_eq!(info.declared.max_output_tokens, 8_192);
    assert!(info.declared.supports_input(Modality::Image));
    assert_eq!(
        info.declared.structured_output,
        StructuredOutputSupport::Native
    );

    let reason = session.run_prompt("ping").await.unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
}

#[tokio::test]
async fn runtime_media_middleware_dereferences_artifacts_standalone() {
    let store = Arc::new(MemoryBlobStore::new());
    let artifact = store.put(b"raw-image-data".to_vec()).await.unwrap();
    let middleware = MediaMiddleware::new(store);

    let req = ModelRequest {
        model: "m1".into(),
        system: None,
        messages: vec![Message::new(
            Role::User,
            vec![ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".into(),
                source: MediaSource::Artifact(artifact),
                name: None,
            }],
        )],
        tools: Vec::new(),
        params: ModelParams::default(),
        attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };

    let captured = Arc::new(Mutex::new(None));
    let cap_clone = Arc::clone(&captured);
    let next = Next::new(MiddlewarePoint::ModelCall, "media", 1, move |req| {
        *cap_clone.lock().unwrap() = Some(req);
        Box::pin(async move {
            let s: ModelStream = Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                Message::assistant_text("ok"),
            )]));
            s
        })
    });
    let attempt = req.attempt.clone();
    let exec = loom_core::ExecutionRef::new("t", "a", "i");
    let ctrl = loom_core::ExecutionControl::new(attempt.cancel.clone());
    let ctx = MiddlewareContext::new(&exec, &ctrl, Some(&attempt), MiddlewarePoint::ModelCall, 1);
    let events: Vec<ModelEvent> = middleware.model_call(&ctx, req, next).await.collect().await;
    assert_eq!(
        events,
        vec![ModelEvent::Message(Message::assistant_text("ok"))]
    );
    let sent = captured.lock().unwrap().clone().expect("next called");
    match &sent.messages[0].content[0] {
        ContentBlock::Media {
            source: MediaSource::Base64 { data },
            ..
        } => assert_eq!(data, "cmF3LWltYWdlLWRhdGE="),
        other => panic!("expected base64, got {other:?}"),
    }
}

struct StaticHeaderSigner;

#[async_trait]
impl AuthProvider for StaticHeaderSigner {
    async fn apply_auth(&self, parts: &mut RequestParts) -> Result<(), LoomError> {
        parts.set_header("x-host-sig", "secondary-host-signed");
        Ok(())
    }
}

#[tokio::test]
async fn custom_auth_signer_and_boundary_media_gating_work_without_coding_agent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_headers = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap = Arc::clone(&captured_headers);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let n = socket.read(&mut buf).await.unwrap();
        cap.lock()
            .unwrap()
            .push(String::from_utf8_lossy(&buf[..n]).to_string());
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(resp.as_bytes()).await.unwrap();
    });

    let provider = OpenAiChatProvider::new("unused")
        .with_base_url(format!("http://{addr}"))
        .with_auth_provider(Arc::new(StaticHeaderSigner))
        .with_model_capabilities(text_caps());

    // Valid text request carries signer header.
    let ok_req = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: Vec::new(),
        params: ModelParams::default(),
        attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let events: Vec<ModelEvent> = provider.stream(ok_req).collect().await;
    assert!(events.iter().any(|e| matches!(e, ModelEvent::Message(_))));
    server.await.unwrap();
    let raw_req = captured_headers.lock().unwrap().clone();
    assert_eq!(raw_req.len(), 1);
    assert!(
        raw_req[0]
            .to_ascii_lowercase()
            .contains("x-host-sig: secondary-host-signed"),
        "missing signer header in request: {}",
        raw_req[0]
    );

    // Image request is rejected at provider boundary before any second HTTP call.
    let bad_req = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::new(
            Role::User,
            vec![ContentBlock::image("image/png", "AAAA")],
        )],
        tools: Vec::new(),
        params: ModelParams::default(),
        attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let bad_events: Vec<ModelEvent> = provider.stream(bad_req).collect().await;
    match &bad_events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, ErrorKind::UnsupportedMedia);
            assert_eq!(error.phase, Some(ErrorPhase::Setup));
        }
        other => panic!("expected UnsupportedMedia, got {other:?}"),
    }
    assert_eq!(captured_headers.lock().unwrap().len(), 1);
}
