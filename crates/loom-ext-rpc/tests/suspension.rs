//! Structured suspension return and resume context forwarding tests for
//! out-of-process JSON-RPC extensions.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ExecutionRef, ExecutionTrigger, InteractionResolution, InvocationContext,
    InvocationIdentity, MemoryStateAccessor, SuspensionRequest, SuspensionResolutionEntry,
    ToolContext, ToolResumeContext, canonical_arguments_digest,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiManifest, COMMAND_REGISTER, CONTEXT_READ, EVENT_SUBSCRIBE,
    ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER, HostServiceRouter, MIDDLEWARE_REGISTER,
    MODEL_REQUEST, RuntimeAdapter, ServiceCall, ServiceError, TOOL_INTERCEPT, TOOL_REGISTER,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use serde_json::{Value, json};

struct NoopRouter;

#[async_trait]
impl HostServiceRouter for NoopRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Err(ServiceError::NotFound(format!(
            "{}:{}",
            call.service, call.method
        )))
    }

    fn supports_service(&self, _service: &str) -> bool {
        false
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

#[tokio::test]
async fn rpc_tool_returns_structured_suspend_and_forwards_resume_context() {
    let spec = ExtensionLoadSpec {
        id: "rpc-suspend-ext".to_string(),
        origin: ExtensionOrigin::extension("rpc-suspend-ext"),
        manifest: AbiManifest {
            id: "rpc-suspend-ext".to_string(),
            name: "rpc-suspend-ext".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(RPC_RUNTIME_KIND.to_string()),
            runtime_config: json!({
                "command": [env!("CARGO_BIN_EXE_loom-rpc-fixture")],
                "args": ["--v2"],
                "limits": {
                    "max_message_bytes": 1024 * 1024,
                    "request_timeout_ms": 5000,
                    "startup_timeout_ms": 5000,
                    "shutdown_grace_ms": 300,
                    "max_stderr_line_bytes": 4096
                }
            }),
            entry: None,
            description: None,
            requires: vec![
                TOOL_REGISTER.to_string(),
                COMMAND_REGISTER.to_string(),
                EVENT_SUBSCRIBE.to_string(),
                HOOK_REGISTER.to_string(),
                MIDDLEWARE_REGISTER.to_string(),
                CONTEXT_READ.to_string(),
                TOOL_INTERCEPT.to_string(),
                MODEL_REQUEST.to_string(),
            ],
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: None,
        config: json!({}),
        consented_capabilities: Some(BTreeSet::from([
            TOOL_REGISTER.to_string(),
            COMMAND_REGISTER.to_string(),
            EVENT_SUBSCRIBE.to_string(),
            HOOK_REGISTER.to_string(),
            MIDDLEWARE_REGISTER.to_string(),
            CONTEXT_READ.to_string(),
            TOOL_INTERCEPT.to_string(),
            MODEL_REQUEST.to_string(),
        ])),
    };

    let adapter = RpcRuntimeAdapter::new();
    let host_caps = BTreeSet::from([
        TOOL_REGISTER.to_string(),
        COMMAND_REGISTER.to_string(),
        EVENT_SUBSCRIBE.to_string(),
        HOOK_REGISTER.to_string(),
        MIDDLEWARE_REGISTER.to_string(),
        CONTEXT_READ.to_string(),
        TOOL_INTERCEPT.to_string(),
        MODEL_REQUEST.to_string(),
    ]);
    let router: Arc<dyn HostServiceRouter> = Arc::new(NoopRouter);
    let loaded_gen = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            9,
            vec![spec],
            host_caps.clone(),
            router,
        ))
        .await
        .unwrap();
    assert!(
        loaded_gen.load_errors().is_empty(),
        "{:?}",
        loaded_gen.load_errors()
    );

    let tool = loaded_gen
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "suspend_step")
        .expect("suspend_step tool")
        .tool
        .clone();

    let args = json!({"target": "alpha"});
    let expected_digest = canonical_arguments_digest(&args);
    let inv = InvocationContext::new(
        InvocationIdentity::root("s-rpc", "agent", "inv-1", ExecutionTrigger::UserInput),
        loom_core::ExecutionControl::new(CancellationToken::new()),
        Arc::new(loom_core::NoopExecutionServices),
        Arc::new(MemoryStateAccessor::new()),
        loom_core::AgentInput::default(),
    );
    let op_exec = ExecutionRef::new("s-rpc", "agent", "inv-1").for_operation("op-rpc");
    let ctx1 = ToolContext {
        call_id: "call-rpc".to_string(),
        tool_name: "suspend_step".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        execution: op_exec.clone(),
        attempt: 1,
        resume: None,
        context: Some(inv.operation_context(
            op_exec.clone(),
            loom_core::ExecutionFrame::Operation {
                kind: loom_core::OperationKind::Tool,
                attempt: 1,
            },
            CancellationToken::new(),
            None,
        )),
    };

    let res1 = tool.execute(args.clone(), ctx1.clone()).await;
    assert!(!res1.is_error, "{res1:?}");
    let req = ctx1
        .take_effects()
        .unwrap()
        .suspension
        .expect("expected suspension");
    match req {
        SuspensionRequest::CredentialRequired {
            interaction_id,
            tool_call_id,
            operation_id,
            attempt,
            audience,
            scopes,
            argument_digest,
            extension_id,
            extension_generation,
            checkpoint,
            ..
        } => {
            assert_eq!(interaction_id, "suspend:rpc-suspend-ext:op-rpc:1:call-rpc");
            assert_eq!(tool_call_id, "call-rpc");
            assert_eq!(operation_id, "op-rpc");
            assert_eq!(attempt, 1);
            assert_eq!(audience, "https://vault.example");
            assert_eq!(scopes, vec!["read".to_string()]);
            assert_eq!(argument_digest.as_deref(), Some(expected_digest.as_str()));
            assert_eq!(extension_id.as_deref(), Some("rpc-suspend-ext"));
            assert_eq!(extension_generation, Some(9));
            assert_eq!(
                checkpoint,
                Some(json!({"phase": "auth", "target": "alpha"}))
            );
        }
        other => panic!("unexpected suspension variant: {other:?}"),
    }

    let resume = ToolResumeContext {
        suspension_id: "suspend:rpc-suspend-ext:op-rpc:1:call-rpc".to_string(),
        attempt: 2,
        resolutions: vec![SuspensionResolutionEntry {
            interaction_id: "suspend:rpc-suspend-ext:op-rpc:1:call-rpc".to_string(),
            resolution: InteractionResolution::answered("vault-tok"),
        }],
        checkpoint: Some(json!({"phase": "auth", "target": "alpha"})),
    };
    let ctx2 = ToolContext {
        call_id: "call-rpc".to_string(),
        tool_name: "suspend_step".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        execution: op_exec.clone(),
        attempt: 2,
        resume: Some(resume.clone()),
        context: Some(inv.operation_context(
            op_exec,
            loom_core::ExecutionFrame::Operation {
                kind: loom_core::OperationKind::Tool,
                attempt: 2,
            },
            CancellationToken::new(),
            None,
        )),
    };
    let res2 = tool.execute(args, ctx2).await;
    assert!(!res2.is_error, "{res2:?}");
    let out = res2.structured_output.expect("structured_output");
    let echoed: ToolResumeContext = serde_json::from_value(out["resume"].clone()).unwrap();
    assert_eq!(echoed, resume);

    loaded_gen
        .shutdown(Duration::from_millis(300))
        .await
        .unwrap();
}
