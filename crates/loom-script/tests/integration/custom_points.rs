//! Tests for Lua `loom.on_custom(point, callback, opts?)` registration,
//! metadata preservation, invocation, reserved-name collision rejection, and
//! capability checks via [`LuaRuntimeAdapter`].

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::CancellationToken;
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, ExtensionLoadSpec, ExtensionOrigin,
    HOOK_REGISTER, HostServiceRouter, RuntimeAdapter, ServiceCall, ServiceError,
};
use loom_script::LuaRuntimeAdapter;
use serde_json::{Value, json};
use tempfile::TempDir;

struct NoopRouter;

#[async_trait]
impl HostServiceRouter for NoopRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Err(ServiceError::ServiceUnavailable {
            service: call.service,
        })
    }

    fn supports_service(&self, _service: &str) -> bool {
        false
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

fn lua_spec(dir: &TempDir, id: &str, caps: &[&str], script: &str) -> ExtensionLoadSpec {
    let ext_dir = dir.path().join(id);
    std::fs::create_dir_all(&ext_dir).expect("create ext dir");
    std::fs::write(ext_dir.join("main.lua"), script).expect("write main.lua");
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
        root_dir: Some(ext_dir),
        config: json!({}),
        consented_capabilities: None,
    }
}

#[tokio::test]
async fn lua_on_custom_preserves_metadata_chains_transforms_and_returns_gate_verdicts() {
    let dir = TempDir::new().expect("tempdir");
    let gate_spec = lua_spec(
        &dir,
        "lua-gate",
        &[HOOK_REGISTER],
        r#"
loom.on_custom("voice.input.admit", function(payload)
    if string.find(payload.utterance, "DENY") then
        return { action = "deny", reason = "denied by lua" }
    end
    return { action = "continue" }
end, { stage = 10, name = "lua-gate-check", timeout_ms = 250 })

loom.on_custom("voice.input.admit", function(payload)
    return { action = "continue" }
end, { stage = 1, once = true, name = "lua-gate-once" })
"#,
    );
    let transform_spec = lua_spec(
        &dir,
        "lua-norm",
        &[HOOK_REGISTER],
        r#"
loom.on_custom("voice.transcript.normalize", function(payload)
    return { text = payload.text .. " [lua-late]" }
end, { stage = 50 })

loom.on_custom("voice.transcript.normalize", function(payload)
    return { text = string.lower(payload.text) .. " [lua-early]" }
end, { stage = -10 })
"#,
    );

    let adapter = LuaRuntimeAdapter::new();
    assert!(adapter.support_matrix().supports_custom_points);

    let host_caps: BTreeSet<String> = [HOOK_REGISTER.to_string()].into_iter().collect();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![gate_spec, transform_spec],
            host_caps.clone(),
            Arc::new(NoopRouter),
        ))
        .await
        .expect("load generation");
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let scope = AbiExecutionScope::root("lua-voice");
    let contributions = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(scope.clone()),
    );

    let mut gate_subs: Vec<_> = contributions
        .custom_points()
        .filter(|(_, sub)| sub.point == "voice.input.admit")
        .map(|(_, sub)| sub.clone())
        .collect();
    gate_subs.sort_by_key(|sub| sub.registration.stage);
    assert_eq!(gate_subs.len(), 2);
    assert_eq!(gate_subs[0].registration.name, "lua-gate-once");
    assert!(gate_subs[0].registration.once);
    assert_eq!(gate_subs[1].registration.name, "lua-gate-check");
    assert_eq!(
        gate_subs[1].registration.timeout,
        Some(Duration::from_millis(250))
    );

    let allow = gate_subs[1]
        .handler
        .invoke(
            json!({ "utterance": "hi there" }),
            &scope,
            CancellationToken::new(),
        )
        .await
        .expect("allow verdict");
    assert_eq!(allow, json!({ "action": "continue" }));

    let deny = gate_subs[1]
        .handler
        .invoke(
            json!({ "utterance": "DENY me" }),
            &scope,
            CancellationToken::new(),
        )
        .await
        .expect("deny verdict");
    assert_eq!(deny, json!({ "action": "deny", "reason": "denied by lua" }));

    let mut norm_subs: Vec<_> = contributions
        .custom_points()
        .filter(|(_, sub)| sub.point == "voice.transcript.normalize")
        .map(|(_, sub)| sub.clone())
        .collect();
    norm_subs.sort_by_key(|sub| sub.registration.stage);
    assert_eq!(norm_subs.len(), 2);

    let mut payload = json!({ "text": "HELLO" });
    for sub in &norm_subs {
        payload = sub
            .handler
            .invoke(payload, &scope, CancellationToken::new())
            .await
            .expect("transform step");
    }
    assert_eq!(payload, json!({ "text": "hello [lua-early] [lua-late]" }));

    generation
        .shutdown(Duration::from_secs(1))
        .await
        .expect("shutdown generation");
}

#[tokio::test]
async fn lua_on_custom_rejects_reserved_hook_names_and_missing_capability() {
    let dir = TempDir::new().expect("tempdir");
    let reserved = lua_spec(
        &dir,
        "bad-reserved",
        &[HOOK_REGISTER],
        r#"
loom.on_custom("before_tool_call", function(payload)
    return { action = "continue" }
end)
"#,
    );
    let mut missing_cap = lua_spec(
        &dir,
        "bad-cap",
        &[],
        r#"
loom.on_custom("voice.custom", function(payload)
    return payload
end)
"#,
    );
    missing_cap.consented_capabilities = Some(BTreeSet::new());

    let adapter = LuaRuntimeAdapter::new();
    let host_caps: BTreeSet<String> = [HOOK_REGISTER.to_string()].into_iter().collect();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![reserved, missing_cap],
            host_caps.clone(),
            Arc::new(NoopRouter),
        ))
        .await
        .expect("load returns per-extension errors");
    assert_eq!(
        generation.load_errors().len(),
        2,
        "{:?}",
        generation.load_errors()
    );
    assert!(
        generation
            .load_errors()
            .iter()
            .any(|e| e.extension_id == "bad-reserved" && e.message.contains("reserved"))
    );
    assert!(
        generation
            .load_errors()
            .iter()
            .any(|e| e.extension_id == "bad-cap" && e.message.contains(HOOK_REGISTER))
    );
}
