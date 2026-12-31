//! Structured suspension return and resume context delivery tests for the
//! isolated Lua extension adapter.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ExecutionMode, ExecutionRef, ExecutionTrigger, InteractionResolution,
    InvocationContext, InvocationIdentity, MemoryStateAccessor, SuspensionRequest,
    SuspensionResolutionEntry, ToolContext, ToolResumeContext, canonical_arguments_digest,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, ExtensionLoadSpec, ExtensionOrigin,
    HostServiceRouter, RuntimeAdapter, ServiceCall, ServiceError, TOOL_REGISTER,
};
use loom_script::LuaRuntimeAdapter;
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

fn lua_spec(id: &str, dir: &std::path::Path, script: &str) -> ExtensionLoadSpec {
    let ext_dir = dir.join(id);
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(ext_dir.join("main.lua"), script).unwrap();
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            runtime_config: json!({}),
            entry: Some("main.lua".to_string()),
            description: None,
            requires: vec![TOOL_REGISTER.to_string()],
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: Some(ext_dir),
        config: json!({}),
        consented_capabilities: Some(BTreeSet::from([TOOL_REGISTER.to_string()])),
    }
}

#[tokio::test]
async fn lua_tool_returns_structured_suspend_and_receives_resume_context() {
    let tmp = tempfile::tempdir().unwrap();
    let script = r#"
loom.register_tool({
    name = "lua_wizard",
    description = "multi-step suspend tool",
    schema = {
        type = "object",
        properties = { env = { type = "string" } }
    },
    execute = function(args, ctx)
        if not ctx.resume then
            return {
                suspend = {
                    kind = "user_input",
                    interaction_id = "lua-ix-1",
                    prompt = "Confirm environment?",
                    options = { "staging", "prod" },
                    checkpoint = { step = 1, env = args.env },
                }
            }
        end
        return {
            content = "done:" .. tostring(ctx.resume.checkpoint.env),
            structured_output = ctx.resume,
        }
    end,
})
"#;

    let adapter = LuaRuntimeAdapter::new();
    let host_caps = BTreeSet::from([TOOL_REGISTER.to_string()]);
    let router: Arc<dyn HostServiceRouter> = Arc::new(NoopRouter);
    let loaded_gen = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            42,
            vec![lua_spec("wizard-ext", tmp.path(), script)],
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
        .find(|t| t.tool.name() == "lua_wizard")
        .expect("lua_wizard registered")
        .tool
        .clone();
    assert_eq!(tool.execution_mode(), ExecutionMode::Parallel);

    let args = json!({"env": "staging"});
    let expected_digest = canonical_arguments_digest(&args);
    let inv = InvocationContext::new(
        InvocationIdentity::root("s1", "agent", "inv-1", ExecutionTrigger::UserInput),
        loom_core::ExecutionControl::new(CancellationToken::new()),
        Arc::new(loom_core::NoopExecutionServices),
        Arc::new(MemoryStateAccessor::new()),
        loom_core::AgentInput::default(),
    );
    let op_exec = ExecutionRef::new("s1", "agent", "inv-1").for_operation("op-1");
    let op_ctx1 = inv.operation_context(
        op_exec.clone(),
        loom_core::ExecutionFrame::Operation {
            kind: loom_core::OperationKind::Tool,
            attempt: 1,
        },
        CancellationToken::new(),
        None,
    );
    let tool_ctx1 = ToolContext {
        call_id: "call-lua".to_string(),
        tool_name: "lua_wizard".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        execution: op_exec.clone(),
        attempt: 1,
        resume: None,
        context: Some(op_ctx1),
    };

    let res1 = tool.execute(args.clone(), tool_ctx1.clone()).await;
    assert!(!res1.is_error, "{res1:?}");
    let effects = tool_ctx1.take_effects().unwrap();
    let req = effects.suspension.expect("must record suspension");
    match req {
        SuspensionRequest::UserInput {
            interaction_id,
            tool_call_id,
            operation_id,
            attempt,
            prompt,
            options,
            argument_digest,
            extension_id,
            extension_generation,
            checkpoint,
            ..
        } => {
            assert_eq!(interaction_id, "suspend:wizard-ext:op-1:1:call-lua");
            assert_eq!(tool_call_id, "call-lua");
            assert_eq!(operation_id, "op-1");
            assert_eq!(attempt, 1);
            assert_eq!(prompt, "Confirm environment?");
            assert_eq!(options, vec!["staging".to_string(), "prod".to_string()]);
            assert_eq!(argument_digest.as_deref(), Some(expected_digest.as_str()));
            assert_eq!(extension_id.as_deref(), Some("wizard-ext"));
            assert_eq!(extension_generation, Some(42));
            assert_eq!(checkpoint, Some(json!({"step": 1, "env": "staging"})));
        }
        other => panic!("unexpected suspension variant: {other:?}"),
    }

    // Re-enter with resume context and verify Lua receives checkpoint + resolutions.
    let resume = ToolResumeContext {
        suspension_id: "suspend:wizard-ext:op-1:1:call-lua".to_string(),
        attempt: 2,
        resolutions: vec![SuspensionResolutionEntry {
            interaction_id: "suspend:wizard-ext:op-1:1:call-lua".to_string(),
            resolution: InteractionResolution::answered("staging"),
        }],
        checkpoint: Some(json!({"step": 1, "env": "staging"})),
    };
    let op_ctx2 = inv.operation_context(
        op_exec.clone(),
        loom_core::ExecutionFrame::Operation {
            kind: loom_core::OperationKind::Tool,
            attempt: 2,
        },
        CancellationToken::new(),
        None,
    );
    let tool_ctx2 = ToolContext {
        call_id: "call-lua".to_string(),
        tool_name: "lua_wizard".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        execution: op_exec,
        attempt: 2,
        resume: Some(resume),
        context: Some(op_ctx2),
    };
    let res2 = tool.execute(args, tool_ctx2).await;
    assert!(!res2.is_error, "{res2:?}");
    let out = res2.structured_output.expect("structured output");
    assert_eq!(out["suspension_id"], "suspend:wizard-ext:op-1:1:call-lua");
    assert_eq!(out["attempt"], 2);
    assert_eq!(out["checkpoint"], json!({"step": 1, "env": "staging"}));
    assert_eq!(out["resolutions"][0]["resolution"]["answer"], "staging");

    let _ = AbiExecutionScope::root("s1");
    loaded_gen
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
