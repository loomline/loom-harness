//! Parity tests for Lua command `keybinding_hint`, `task_*` lifecycle events,
//! legacy `model_select` reject action, and empty `before_settle` table reply.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{ModelSelectionAction, ModelSelectionContext};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, COMMAND_REGISTER, EVENT_SUBSCRIBE,
    ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER, HostServiceRouter, LifecycleEvent,
    RuntimeAdapter, ServiceCall, ServiceError,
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

#[tokio::test]
async fn lua_command_keybinding_hint_task_lifecycle_legacy_reject_and_empty_before_settle() {
    let tmp = tempfile::tempdir().unwrap();
    let ext_dir = tmp.path().join("parity-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("main.lua"),
        r#"
local seen_tasks = {}

loom.register_command({
    name = "quick",
    keybinding_hint = "ctrl+k",
    execute = function() return "ok" end,
})

loom.register_command({
    name = "detailed",
    keybinding_hint = { chord = "alt+d", description = "Open detailed panel" },
    execute = function() return table.concat(seen_tasks, ",") end,
})

loom.on("task_spawned", function(ev)
    table.insert(seen_tasks, "spawn:" .. tostring(ev.task_id))
end)
loom.on("task_progress", function(ev)
    table.insert(seen_tasks, "prog:" .. tostring(ev.task_id))
end)
loom.on("task_ended", function(ev)
    table.insert(seen_tasks, "end:" .. tostring(ev.task_id) .. ":" .. tostring(ev.status))
end)

loom.on("model_select", function()
    return { reject = "policy blocked" }
end)

loom.on("before_settle", function()
    return {}
end)
"#,
    )
    .unwrap();

    let caps = BTreeSet::from([
        COMMAND_REGISTER.to_string(),
        EVENT_SUBSCRIBE.to_string(),
        HOOK_REGISTER.to_string(),
    ]);
    let spec = ExtensionLoadSpec {
        id: "parity-ext".to_string(),
        origin: ExtensionOrigin::extension("parity-ext"),
        manifest: AbiManifest {
            id: "parity-ext".to_string(),
            name: "parity-ext".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            entry: Some("main.lua".to_string()),
            requires: caps.iter().cloned().collect(),
            ..AbiManifest::default()
        },
        root_dir: Some(ext_dir),
        config: json!({}),
        consented_capabilities: Some(caps.clone()),
    };

    let adapter = LuaRuntimeAdapter::new();
    let loaded_gen = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps.clone(),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(
        loaded_gen.load_errors().is_empty(),
        "{:?}",
        loaded_gen.load_errors()
    );

    let cmds: Vec<_> = loaded_gen.contributions().commands().collect();
    let quick = cmds.iter().find(|c| c.spec().name == "quick").unwrap();
    assert_eq!(
        quick.spec().keybinding_hint,
        Some(loom_ext::KeybindingHint {
            chord: "ctrl+k".to_string(),
            description: None,
        })
    );
    let detailed = cmds.iter().find(|c| c.spec().name == "detailed").unwrap();
    assert_eq!(
        detailed.spec().keybinding_hint,
        Some(loom_ext::KeybindingHint {
            chord: "alt+d".to_string(),
            description: Some("Open detailed panel".to_string()),
        })
    );

    let scope = AbiExecutionScope::root("s-lua");
    loaded_gen
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::TaskSpawned {
                task_id: "t1".to_string(),
            },
            scope.clone(),
        ))
        .await
        .unwrap();
    loaded_gen
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::TaskProgress {
                task_id: "t1".to_string(),
                detail: json!({ "pct": 50 }),
            },
            scope.clone(),
        ))
        .await
        .unwrap();
    loaded_gen
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::TaskEnded {
                task_id: "t1".to_string(),
                status: "completed".to_string(),
            },
            scope.clone(),
        ))
        .await
        .unwrap();

    let out = detailed
        .execute(
            "",
            loom_ext::abi::CommandContext {
                scope,
                cancel: loom_core::CancellationToken::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        out.output.as_deref(),
        Some("spawn:t1,prog:t1,end:t1:completed")
    );

    let ms_hook = loaded_gen
        .contributions()
        .hooks()
        .find(|h| h.has_point(loom_core::HookPoint::ModelSelect))
        .expect("model_select hook");
    let mut sel = ModelSelectionContext {
        provider: "p".to_string(),
        model: "m".to_string(),
        params: loom_core::ModelParams::default(),
        trigger: Some("run_start".to_string()),
    };
    let ctx = loom_core::ReadonlyContext::default();
    assert_eq!(
        ms_hook.hook.model_select(&ctx, &mut sel).await.unwrap(),
        ModelSelectionAction::Reject("policy blocked".to_string())
    );

    let bs_hook = loaded_gen
        .contributions()
        .hooks()
        .find(|h| h.has_point(loom_core::HookPoint::RunBeforeSettle))
        .expect("before_settle hook");
    assert!(
        bs_hook
            .hook
            .before_settle(&ctx, false)
            .await
            .unwrap()
            .is_none(),
        "empty {{}} from before_settle must return None"
    );

    loaded_gen
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
