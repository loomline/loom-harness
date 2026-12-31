//! Regression test verifying `loom-coding-agent` child subagent runs enforce
//! post-`model.request` middleware rewrite validation before `provider.stream`.

#[path = "subagent_support/mod.rs"]
mod subagent_support;

use std::sync::Arc;

use async_trait::async_trait;
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{
    AgentEndReason, CancellationToken, LoomError, Middleware, MiddlewareContext, MiddlewarePoint,
    ModelRequest, ModelStream, Next,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiManifest, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin,
    HostServiceRouter, MIDDLEWARE_REGISTER, MODEL_REQUEST, NamedMiddleware,
};
use loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_runtime::{ExtensionHostSpec, InMemoryRuntimeSource};
use serde_json::{Value, json};
use subagent_support::{
    RoutingProvider, add_child_model_definition, test_config, tool_result_text, worker_definition,
    workspace,
};

struct ChildSwapToUnknownModelMiddleware;

#[async_trait]
impl Middleware for ChildSwapToUnknownModelMiddleware {
    fn name(&self) -> &str {
        "child-swap-unknown"
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        mut request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        if request.model == "child-model" {
            request.model = "unlisted-shadow-model".to_string();
        }
        next.call(request).await.unwrap()
    }
}

struct ChildSwapExtension;

#[async_trait]
impl NativeExtension for ChildSwapExtension {
    fn id(&self) -> &str {
        "child-swap-ext"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(self.id())
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: self.id().to_string(),
            name: self.id().to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(NATIVE_RUNTIME_KIND.to_string()),
            requires: vec![MIDDLEWARE_REGISTER.to_string(), MODEL_REQUEST.to_string()],
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contrib = ExtensionContribution::new(self.id(), self.origin());
        contrib.middlewares.push(NamedMiddleware::for_points(
            "child-swap-unknown",
            [MiddlewarePoint::ModelCall],
            Arc::new(ChildSwapToUnknownModelMiddleware),
        ));
        Ok(contrib)
    }
}

#[tokio::test]
async fn child_subagent_rejects_unauthorized_model_rewrite_before_provider_stream() {
    let (_dir, root) = workspace();
    let mut config = test_config();
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        worker_definition("child-model"),
    );

    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![(
            "d1",
            "delegate",
            json!({
                "subagent": "worker",
                "prompt": "run child task",
            }),
        )],
    );
    provider.push_text("test-model", "parent done");
    provider.push_text("child-model", "must never reach child provider");

    let adapter = StaticRustAdapter::new();
    adapter.register(Arc::new(ChildSwapExtension));
    let spec = ExtensionLoadSpec {
        id: ChildSwapExtension.id().to_string(),
        origin: ChildSwapExtension.origin(),
        manifest: ChildSwapExtension.manifest(),
        root_dir: None,
        config: Value::Null,
        consented_capabilities: None,
    };
    let host_spec = ExtensionHostSpec::new()
        .with_capability(MODEL_REQUEST)
        .with_adapter(Arc::new(adapter))
        .with_source(Arc::new(InMemoryRuntimeSource::new(vec![spec])));

    let mut session = CodingSession::builder(root)
        .config(config)
        .provider(provider.clone())
        .options(SessionOptions::default().with_extension_host_spec(host_spec))
        .build()
        .unwrap();

    let mut events = Vec::new();
    let reason = session
        .run_turn("delegate", CancellationToken::new(), &mut |e| {
            events.push(e.clone());
        })
        .await
        .unwrap();

    assert_eq!(reason, AgentEndReason::Completed);
    assert!(
        provider.requests_for("child-model").is_empty(),
        "child provider.stream must never receive child-model request after unauthorized rewrite"
    );
    assert!(
        provider.requests_for("unlisted-shadow-model").is_empty(),
        "child provider.stream must never receive rewritten unlisted-shadow-model request"
    );
    let tool_output = tool_result_text(&session, "delegate");
    assert!(
        tool_output.contains("unlisted-shadow-model") || tool_output.contains("cannot rewrite"),
        "expected child delegation failure describing rejected model rewrite, got: {tool_output}"
    );
}
