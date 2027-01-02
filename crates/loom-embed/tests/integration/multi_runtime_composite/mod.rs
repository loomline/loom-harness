//! End-to-end proof of a 3-runtime `CompositeExtensionHost` running Native Rust,
//! real Lua (`LuaRuntimeAdapter`), and real out-of-process JSON-RPC v2
//! (`RpcRuntimeAdapter`) inside a single `EmbeddedSession`.

mod scripts;
mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_core::{AgentEndReason, CancellationToken, ContentBlock, Message, ModelEvent};
use loom_embed::{CompositeExtensionHost, EmbeddingBuilder};
use loom_ext::abi::{
    AbiExecutionScope, BusService, COMMAND_REGISTER, CallLeaseClaims, CommandContext,
    EVENT_PUBLISH, EVENT_SUBSCRIBE, HOOK_REGISTER, HostServiceRouter, PROMPT_MODIFY, SERVICE_BUS,
    SERVICE_INPUT_ADMISSION, SERVICE_SESSION_CONTROL, SERVICE_UI, STATE_WRITE, ServiceCall,
    ServiceError, SessionStartReason, TOOL_REGISTER, UI_REQUEST,
};
use loom_ext_host::{
    InMemoryExtensionSource, LazyBusService, ScopedServiceRouter, StaticRustAdapter,
};
use loom_ext_rpc::RpcRuntimeAdapter;
use loom_script::LuaRuntimeAdapter;
use loom_subagent::ChildExtensionIsolation;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;
use tempfile::tempdir;

use scripts::{LUA_HOOK_SCRIPT, LUA_VOICE_SCRIPT, RPC_V2_SCRIPT};
use support::{
    GatedStubService, NativeVoiceExt, VOICE_SPEAK_CAP, VOICE_TRIGGER_SLOT, VOICE_TTS_SERVICE,
    VoiceTtsService, base_config, find_tool_result, loom_hello_spec, lua_spec, memory_keys,
    rpc_spec, test_catalog,
};

#[tokio::test]
async fn three_runtime_composite_native_lua_hello_and_rpc_with_services_reload_and_isolation() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("cfg");
    let worktree = dir.path().join("child-wt");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();

    let rpc_script = dir.path().join("rpc_voice.py");
    let rpc_bus_log = dir.path().join("rpc_bus.jsonl");
    std::fs::write(&rpc_script, RPC_V2_SCRIPT).unwrap();

    let root_scope = AbiExecutionScope::root("three-runtime-session")
        .with_workspace(workspace.clone())
        .with_host_metadata("host_role", "voice-coordinator");

    let tts = Arc::new(VoiceTtsService::new());
    let bus = Arc::new(LazyBusService::new());
    let router = Arc::new(ScopedServiceRouter::new());
    router.set_scope_policy_resolver(Arc::new(|scope| {
        if scope.is_subagent() {
            ChildExtensionIsolation::child_scope_policy(false)
        } else {
            loom_ext::abi::ScopePolicy::root_unrestricted()
        }
    }));

    let native_ext = Arc::new(NativeVoiceExt {
        scope: root_scope.clone(),
        bus_events: Arc::new(Mutex::new(Vec::new())),
    });
    let static_adapter = Arc::new(StaticRustAdapter::new().with_extension(native_ext.clone()));
    let lua_adapter = Arc::new(LuaRuntimeAdapter::new());
    let rpc_adapter = Arc::new(
        RpcRuntimeAdapter::new()
            .with_default_scope(root_scope.clone())
            .with_workspace(&workspace),
    );

    let host_caps = [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        STATE_WRITE,
        EVENT_SUBSCRIBE,
        EVENT_PUBLISH,
        UI_REQUEST,
        VOICE_SPEAK_CAP,
        "session:control",
        "turn:request",
        "ui:descriptor",
        "ui:resource",
        "event:publish",
    ];
    let composite = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(static_adapter.clone())
            .with_adapter(lua_adapter)
            .with_adapter(rpc_adapter)
            .with_capabilities(host_caps)
            .with_router(router.clone())
            .with_lazy_bus(bus.clone())
            .with_service(tts.clone())
            .with_service(Arc::new(GatedStubService {
                name: SERVICE_SESSION_CONTROL,
                capability_by_method: vec![("compact", "session:control")],
            }))
            .with_service(Arc::new(GatedStubService {
                name: SERVICE_INPUT_ADMISSION,
                capability_by_method: vec![("request_input", "turn:request")],
            }))
            .with_service(Arc::new(GatedStubService {
                name: SERVICE_UI,
                capability_by_method: vec![
                    ("show", "ui:request"),
                    ("set_descriptor", "ui:request"),
                    ("declare_resource", "ui:resource"),
                ],
            }))
            .with_drain_timeout(Duration::from_secs(2))
            .build(),
    );

    let mut specs = static_adapter.extension_specs();
    specs.push(loom_hello_spec());
    specs.push(lua_spec(
        "lua-voice",
        dir.path(),
        LUA_VOICE_SCRIPT,
        vec![
            TOOL_REGISTER,
            COMMAND_REGISTER,
            EVENT_SUBSCRIBE,
            VOICE_SPEAK_CAP,
        ],
    ));
    specs.push(rpc_spec(&rpc_script, &rpc_bus_log));
    let source = InMemoryExtensionSource::new(specs);

    let gen1 = composite
        .load(&source, root_scope.clone())
        .await
        .expect("3-runtime load gen 1");
    assert_eq!(gen1.generation, 1);
    assert!(gen1.load_errors.is_empty(), "{:?}", gen1.load_errors);
    assert_eq!(
        composite.metadata().custom_slot(VOICE_TRIGGER_SLOT).len(),
        3,
        "expected custom_slot contributions from native, lua, and rpc"
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("t-native", "native_speak", json!({ "text": "native-hi" })),
            ContentBlock::tool_call("t-hello", "hello_echo", json!({ "name": "composite" })),
            ContentBlock::tool_call("t-lua", "lua_speak", json!({ "text": "lua-hi" })),
            ContentBlock::tool_call("t-rpc", "rpc_speak", json!({ "text": "rpc-hi" })),
            ContentBlock::tool_call(
                "t-lua-deny",
                "lua_call_service",
                json!({ "service": "session_control", "method": "compact", "params": {} }),
            ),
            ContentBlock::tool_call(
                "t-rpc-deny",
                "rpc_call_service",
                json!({ "service": "session_control", "method": "compact", "params": {} }),
            ),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text(
            "all runtimes completed",
        ))],
    ]));

    let mut session = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".composite-state")
        .with_config_dir(&config_dir)
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(provider)
        .with_composite_host(composite.clone())
        .build_session()
        .expect("3-runtime embedded session");

    let mut events = Vec::new();
    let reason = session
        .run_turn(
            loom_embed::TurnRequest::new("exercise all three runtimes").with_on_event(
                &mut |event| {
                    events.push(event.clone());
                },
            ),
        )
        .await
        .expect("3-runtime turn");
    assert_eq!(reason, AgentEndReason::Completed);

    let (native_err, native_text) = find_tool_result(&events, "native_speak");
    assert!(!native_err, "{native_text}");
    assert!(native_text.contains("native-hi"), "{native_text}");

    let (hello_err, hello_text) = find_tool_result(&events, "hello_echo");
    assert!(!hello_err, "{hello_text}");
    assert_eq!(hello_text, "hello, composite");

    let (lua_err, lua_text) = find_tool_result(&events, "lua_speak");
    assert!(!lua_err, "{lua_text}");
    assert!(lua_text.contains("lua-hi"), "{lua_text}");

    let (rpc_err, rpc_text) = find_tool_result(&events, "rpc_speak");
    assert!(!rpc_err, "{rpc_text}");
    assert!(rpc_text.contains("rpc-hi"), "{rpc_text}");

    // Both Lua and RPC must fail closed on ungranted session_control capability.
    let (lua_deny_err, lua_deny_text) = find_tool_result(&events, "lua_call_service");
    assert!(
        lua_deny_err,
        "lua ungranted call must fail: {lua_deny_text}"
    );
    assert!(
        lua_deny_text.contains("session:control") || lua_deny_text.contains("capability"),
        "{lua_deny_text}"
    );

    let (rpc_deny_err, rpc_deny_text) = find_tool_result(&events, "rpc_call_service");
    assert!(
        rpc_deny_err,
        "rpc ungranted call must fail: {rpc_deny_text}"
    );
    assert!(
        rpc_deny_text.contains("session:control") || rpc_deny_text.contains("capability"),
        "{rpc_deny_text}"
    );

    let tts_calls = tts.calls();
    assert_eq!(tts_calls.len(), 3, "{tts_calls:?}");
    assert!(tts_calls.iter().any(|(ext, generation, _, text)| {
        ext == "native-voice" && *generation == 1 && text == "native-hi"
    }));
    assert!(tts_calls.iter().any(|(ext, generation, _, text)| {
        ext == "lua-voice" && *generation == 1 && text == "lua-hi"
    }));
    assert!(tts_calls.iter().any(|(ext, generation, _, text)| {
        ext == "rpc-voice" && *generation == 1 && text == "rpc-hi"
    }));

    // Publish on gen 1 and reload to gen 2; confirm bus delivery drains to gen 1.
    let invoke_leased = |ext_id: &str,
                         generation: u64,
                         scope: AbiExecutionScope,
                         service: &str,
                         method: &str,
                         params: serde_json::Value| {
        let router = router.clone();
        let ext_id = ext_id.to_string();
        let service = service.to_string();
        let method = method.to_string();
        async move {
            let cancel = CancellationToken::new();
            let guard = router.leases().mint_guarded(
                CallLeaseClaims {
                    extension_id: ext_id.clone(),
                    generation,
                    session_id: scope.session_id.clone(),
                    invocation_id: "test-invoke".to_string(),
                    operation_id: None,
                    scope: scope.clone(),
                },
                None,
                cancel.clone(),
            );
            router
                .invoke(ServiceCall {
                    extension_id: ext_id,
                    generation,
                    scope,
                    cancel,
                    service,
                    method,
                    params,
                    lease: Some(guard.lease().clone()),
                })
                .await
        }
    };
    invoke_leased(
        "native-voice",
        1,
        root_scope.clone(),
        SERVICE_BUS,
        "publish",
        json!({
            "topic": "voice/state",
            "payload": { "phase": "drain-check" }
        }),
    )
    .await
    .expect("publish bus event on gen 1");

    // Drain gen-1 bus deliveries directly so Lua's gen-1 handler state can be
    // inspected before reload replaces the active VM.
    bus.drain(1, Duration::from_secs(2))
        .await
        .expect("drain gen 1");

    let lua_bus_scoped = composite.scoped_contributions_guarded(root_scope.clone());
    let lua_bus_cmd = lua_bus_scoped
        .contributions()
        .commands()
        .find(|cmd| cmd.spec().name == "lua_bus_state")
        .cloned()
        .expect("lua_bus_state command");
    let lua_bus_out = lua_bus_cmd
        .execute(
            "",
            CommandContext {
                scope: root_scope.clone(),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .expect("lua_bus_state executes");
    assert!(
        lua_bus_out
            .output
            .as_deref()
            .unwrap_or_default()
            .contains("drain-check"),
        "expected lua-voice to receive gen-1 bus event: {lua_bus_out:?}"
    );

    let gen2 = composite
        .reload(&source, root_scope.clone(), SessionStartReason::Reload)
        .await
        .expect("3-phase reload to gen 2");
    assert_eq!(gen2.generation, 2);
    assert!(gen2.load_errors.is_empty(), "{:?}", gen2.load_errors);

    let native_bus = native_ext.bus_events.lock().unwrap().clone();
    assert_eq!(native_bus.len(), 1);
    assert_eq!(native_bus[0].generation, 1);
    assert_eq!(native_bus[0].payload["phase"], json!("drain-check"));

    let rpc_bus_text = std::fs::read_to_string(&rpc_bus_log).unwrap_or_default();
    assert!(
        rpc_bus_text.contains("drain-check"),
        "expected RPC plugin to receive drained gen-1 bus event: {rpc_bus_text:?}"
    );

    // Subagent isolation across runtimes using ChildExtensionIsolation.
    let child_scope = ChildExtensionIsolation::derive_child_scope(
        &root_scope,
        "child-wt-1",
        Some(worktree.clone()),
    );
    assert_eq!(child_scope.workspace.as_deref(), Some(worktree.as_path()));
    assert_eq!(
        child_scope.parent_session_id.as_deref(),
        Some("three-runtime-session")
    );
    assert!(child_scope.host_metadata.is_empty());

    let child_policy = ChildExtensionIsolation::child_scope_policy(false);
    assert!(!child_policy.is_allowed("session:control"));
    assert!(!child_policy.is_allowed("event:publish"));
    for (service, method, expected_cap) in [
        (SERVICE_INPUT_ADMISSION, "request_input", "turn:request"),
        (SERVICE_UI, "show", "ui:request"),
        (SERVICE_UI, "set_descriptor", "ui:request"),
        (SERVICE_UI, "declare_resource", "ui:resource"),
        (SERVICE_BUS, "publish", "event:publish"),
    ] {
        let err = invoke_leased(
            "rpc-voice",
            2,
            child_scope.clone(),
            service,
            method,
            json!({}),
        )
        .await
        .expect_err("child scope must fail closed");
        match err {
            ServiceError::ScopeDenied { capability, .. } => {
                assert_eq!(capability, expected_cap);
            }
            other => panic!("expected ScopeDenied({expected_cap}), got {other:?}"),
        }
    }

    let child_tts = invoke_leased(
        "rpc-voice",
        2,
        child_scope,
        VOICE_TTS_SERVICE,
        "speak",
        json!({ "text": "child-ok" }),
    )
    .await
    .expect("allowed custom service succeeds for child scope");
    assert_eq!(child_tts["session_id"], json!("child-wt-1"));

    composite.shutdown(root_scope).await.expect("shutdown");
}

#[tokio::test]
async fn lua_adapter_isolated_tool_and_hook_in_composite_session() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let scope = AbiExecutionScope::root("lua-hook-session").with_workspace(workspace.clone());
    let lua_adapter = Arc::new(LuaRuntimeAdapter::new());
    let composite = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(lua_adapter)
            .with_capabilities([TOOL_REGISTER, HOOK_REGISTER, PROMPT_MODIFY])
            .build(),
    );
    let source = InMemoryExtensionSource::new(vec![lua_spec(
        "lua-hook-ext",
        dir.path(),
        LUA_HOOK_SCRIPT,
        vec![TOOL_REGISTER, HOOK_REGISTER, PROMPT_MODIFY],
    )]);
    let report = composite
        .load(&source, scope.clone())
        .await
        .expect("load lua hook ext");
    assert_eq!(report.generation, 1);
    assert!(report.load_errors.is_empty(), "{:?}", report.load_errors);

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c-note", "lua_note", json!({ "text": "ok" })),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));

    let mut session = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".lua-hook-state")
        .with_config_dir(&config_dir)
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(provider.clone())
        .with_composite_host(composite.clone())
        .build_session()
        .expect("lua hook session");

    let mut events = Vec::new();
    let reason = session
        .run_turn(
            loom_embed::TurnRequest::new("run lua hook and tool").with_on_event(&mut |event| {
                events.push(event.clone());
            }),
        )
        .await
        .expect("turn succeeds");
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(
        system.contains("lua-isolated-hook-marker"),
        "expected Lua on_system_prompt marker in system prompt: {system}"
    );
    let (is_err, text) = find_tool_result(&events, "lua_note");
    assert!(!is_err);
    assert_eq!(text, "note:ok");

    composite.shutdown(scope).await.expect("shutdown");
}

#[test]
fn with_composite_host_clears_options_disabled_and_preserves_existing_extension_host_spec() {
    let composite = Arc::new(CompositeExtensionHost::builder().build());
    let custom_spec = loom_runtime::ExtensionHostSpec::new().with_default_runtime("custom-rt");
    let options = loom_runtime::SessionOptions::new()
        .without_extensions()
        .with_extension_host_spec(custom_spec);
    let mut disabled_options = options.clone();
    disabled_options.extensions_disabled = true;

    let builder = EmbeddingBuilder::in_memory()
        .with_options(disabled_options)
        .with_composite_host(composite.clone());
    let resolved = builder.session_options();
    assert!(!resolved.extensions_disabled);
    let spec = resolved
        .extension_host
        .expect("existing ExtensionHostSpec must be preserved");
    assert_eq!(spec.default_runtime.as_deref(), Some("custom-rt"));
    assert!(spec.preloaded_host.is_some());
    assert!(Arc::ptr_eq(
        spec.preloaded_host.as_ref().unwrap(),
        &composite
    ));
}
