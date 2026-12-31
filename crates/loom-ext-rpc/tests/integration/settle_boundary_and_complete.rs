//! RPC parity tests for `before_settle` reason/entries validation and
//! `command/complete` support.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, TurnControl};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, COMMAND_REGISTER, CommandContext,
    ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER, HostServiceRouter,
    MAX_COMMAND_COMPLETION_ITEMS, MAX_COMMAND_COMPLETION_TEXT_BYTES, RuntimeAdapter, ServiceCall,
    ServiceError,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use serde_json::{Value, json};

struct NoServices;

#[async_trait]
impl HostServiceRouter for NoServices {
    async fn invoke(&self, _call: ServiceCall) -> Result<Value, ServiceError> {
        Err(ServiceError::ServiceUnavailable {
            service: "none".to_string(),
        })
    }
    fn supports_service(&self, _service: &str) -> bool {
        false
    }
    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

fn spec(id: &str, init_mode: &str) -> ExtensionLoadSpec {
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(RPC_RUNTIME_KIND.to_string()),
            runtime_config: json!({
                "command": [env!("CARGO_BIN_EXE_loom-rpc-fixture")],
                "args": ["--v2", "--v2-init-mode", init_mode],
            }),
            requires: vec![COMMAND_REGISTER.to_string(), HOOK_REGISTER.to_string()],
            ..AbiManifest::default()
        },
        root_dir: None,
        config: Value::Null,
        consented_capabilities: None,
    }
}

#[tokio::test]
async fn rpc_before_settle_and_command_complete_enforce_contracts() {
    let adapter = RpcRuntimeAdapter::new();
    let scope = AbiExecutionScope::root("sess-rpc");
    let caps = BTreeSet::from([COMMAND_REGISTER.to_string(), HOOK_REGISTER.to_string()]);
    let loaded = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec("rpc-settle-complete", "settle-complete")],
            caps.clone(),
            Arc::new(NoServices),
        ))
        .await
        .expect("load rpc extension");
    let contributions = loaded.contributions();

    let cmd = contributions.commands().next().expect("command");
    assert!(cmd.supports_completion());
    assert!(cmd.spec().has_completions);

    let items = cmd
        .complete(
            "",
            CommandContext {
                scope: scope.clone(),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .expect("command/complete");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].disambiguator.as_deref(), Some("west"));
    assert_eq!(items[1].insert_text, "prod");

    let bounded = cmd
        .complete(
            "many",
            CommandContext {
                scope: scope.clone(),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .expect("bounded command/complete");
    assert_eq!(bounded.len(), MAX_COMMAND_COMPLETION_ITEMS);
    assert!(bounded[0].label.len() <= MAX_COMMAND_COMPLETION_TEXT_BYTES);

    let hook = &contributions.hooks().next().expect("hook").hook;
    let action = hook
        .before_settle(&loom_core::ReadonlyContext::default(), false)
        .await
        .expect("valid before_settle")
        .expect("Some action");
    assert_eq!(action.control, TurnControl::ForceContinue);
    assert_eq!(action.reason.as_deref(), Some("pending verification"));
    assert!(
        hook.before_settle(&loom_core::ReadonlyContext::default(), true)
            .await
            .unwrap()
            .is_none()
    );

    let _ = loaded.shutdown(Duration::from_millis(500)).await;

    let blank_gen = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            2,
            vec![spec("rpc-settle-blank", "settle-blank-reason")],
            caps.clone(),
            Arc::new(NoServices),
        ))
        .await
        .expect("load blank-reason rpc extension");
    let blank_hook = &blank_gen.contributions().hooks().next().expect("hook").hook;
    let err = blank_hook
        .before_settle(&loom_core::ReadonlyContext::default(), false)
        .await
        .expect_err("blank reason over RPC must be rejected");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    let _ = blank_gen.shutdown(Duration::from_millis(500)).await;
}
