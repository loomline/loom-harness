//! Lua runtime parity tests for `before_settle` reason/entries validation and
//! async command completion callbacks.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, ErrorPhase, PendingBoundaryEntry, TurnControl};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, COMMAND_REGISTER, CommandContext,
    ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER, HostServiceRouter,
    MAX_COMMAND_COMPLETION_ITEMS, MAX_COMMAND_COMPLETION_TEXT_BYTES, RuntimeAdapter, ServiceCall,
    ServiceError,
};
use loom_script::LuaRuntimeAdapter;
use serde_json::{Value, json};

struct EmptyRouter;

#[async_trait]
impl HostServiceRouter for EmptyRouter {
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

fn spec(id: &str, script: &str, caps: &[&str]) -> ExtensionLoadSpec {
    let dir = tempfile::tempdir().unwrap();
    let entry = dir.path().join("main.lua");
    std::fs::write(&entry, script).unwrap();
    let root_dir = dir.keep();
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            entry: Some("main.lua".to_string()),
            requires: caps.iter().map(|c| (*c).to_string()).collect(),
            ..AbiManifest::default()
        },
        root_dir: Some(root_dir),
        config: Value::Null,
        consented_capabilities: None,
    }
}

#[tokio::test]
async fn lua_before_settle_enforces_reason_and_forwards_entries() {
    let adapter = LuaRuntimeAdapter::new();
    let caps = BTreeSet::from([HOOK_REGISTER.to_string()]);
    let script = r#"
loom.on("before_settle", function(event)
    if event.continuation_active then
        return {
            control = "force_continue",
            reason = "   ",
        }
    end
    return {
        control = "force_continue",
        reason = "checks pending",
        entries = {
            { kind = "custom", custom_type = "state_snap", data = { n = 1 } },
            { kind = "custom_message", custom_type = "note", content = "hello", display = true },
        },
    }
end)
"#;
    let loaded = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec("settle-lua", script, &[HOOK_REGISTER])],
            caps.clone(),
            Arc::new(EmptyRouter),
        ))
        .await
        .expect("load lua extension");
    let hook = loaded.contributions().hooks().next().unwrap().hook.clone();

    let ctx = loom_core::ReadonlyContext::default();
    let ok_action = hook
        .before_settle(&ctx, false)
        .await
        .expect("valid settle action")
        .expect("Some action");
    assert_eq!(ok_action.control, TurnControl::ForceContinue);
    assert_eq!(ok_action.reason.as_deref(), Some("checks pending"));
    assert_eq!(
        ok_action.entries,
        vec![
            PendingBoundaryEntry::Custom {
                custom_type: "state_snap".to_string(),
                data: json!({"n": 1}),
            },
            PendingBoundaryEntry::CustomMessage {
                custom_type: "note".to_string(),
                content: json!("hello"),
                display: true,
                details: None,
            },
        ]
    );

    let err = hook
        .before_settle(&ctx, true)
        .await
        .expect_err("blank reason must fail");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert_eq!(err.phase, Some(ErrorPhase::Hook));
    let _ = loaded.shutdown(Duration::from_millis(500)).await;
}

#[tokio::test]
async fn lua_command_complete_returns_bounded_candidates() {
    let adapter = LuaRuntimeAdapter::new();
    let scope = AbiExecutionScope::root("sess-lua");
    let caps = BTreeSet::from([COMMAND_REGISTER.to_string()]);
    let script = r#"
loom.register_command({
    name = "deploy",
    description = "Deploy service",
    execute = function(args, ctx)
        return "deployed " .. args
    end,
    complete = function(event, ctx)
        if event.prefix == "many" then
            local out = {}
            for i = 1, 80 do
                table.insert(out, {
                    label = string.rep("a", 320),
                    insert_text = "item-" .. i,
                    description = "desc-" .. i,
                })
            end
            return out
        end
        return {
            "staging",
            {
                label = "production",
                insert_text = "prod",
                description = "Live cluster",
                disambiguator = "us-east-1",
            },
        }
    end,
})
"#;
    let loaded = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec("cmd-lua", script, &[COMMAND_REGISTER])],
            caps.clone(),
            Arc::new(EmptyRouter),
        ))
        .await
        .expect("load lua extension");
    let cmd = loaded
        .contributions()
        .commands()
        .next()
        .expect("command")
        .clone();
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
        .expect("complete");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].label, "staging");
    assert_eq!(items[0].insert_text, "staging");
    assert_eq!(items[1].label, "production");
    assert_eq!(items[1].insert_text, "prod");
    assert_eq!(items[1].disambiguator.as_deref(), Some("us-east-1"));

    let bounded = cmd
        .complete(
            "many",
            CommandContext {
                scope,
                cancel: CancellationToken::new(),
            },
        )
        .await
        .expect("bounded complete");
    assert_eq!(bounded.len(), MAX_COMMAND_COMPLETION_ITEMS);
    assert!(bounded[0].label.len() <= MAX_COMMAND_COMPLETION_TEXT_BYTES);
    let _ = loaded.shutdown(Duration::from_millis(500)).await;
}
