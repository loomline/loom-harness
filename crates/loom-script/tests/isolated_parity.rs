use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    AgentEndReason, AgentInput, CancellationToken, ContentBlock, ContextTransform, Message,
    ModelEvent, ModelParams, ModelRequest, ModelSelectionContext, PromptSection,
    ProviderHeaderContext, RequestContext, Role, SystemPrompt, ToolContext, ToolDefinition,
    ToolLoadout, ToolResult,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AgentKind, COMMAND_REGISTER, CONTEXT_READ,
    CommandContext, EVENT_PUBLISH, EVENT_SUBSCRIBE, ExtensionLoadSpec, ExtensionOrigin,
    HOOK_REGISTER, HostServiceRouter, LifecycleEvent, MIDDLEWARE_REGISTER, MODEL_CALL,
    PROMPT_MODIFY, PROVIDER_REGISTER, RuntimeAdapter, SESSION_CONTROL, SESSION_READ, SESSION_WRITE,
    SKILL_REGISTER, STATE_WRITE, SUBAGENT_REGISTER, ServiceCall, ServiceError, SessionMutation,
    SessionMutationDecision, SessionStartReason, TEMPLATE_REGISTER, TOOL_REGISTER, TURN_REQUEST,
    UI_REQUEST, parse_abi_manifest_toml,
};
use loom_script::{LuaRuntimeAdapter, discover_lua_specs_in_dirs};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
struct RecordedCall {
    scope: AbiExecutionScope,
}

#[derive(Default)]
struct ParityRouter {
    calls: Mutex<Vec<RecordedCall>>,
    entries: Mutex<Vec<Value>>,
    messages: Mutex<Vec<Value>>,
    ui_response: Mutex<Option<Value>>,
}

impl ParityRouter {
    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl HostServiceRouter for ParityRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push(RecordedCall {
            scope: call.scope.clone(),
        });
        match (call.service.as_str(), call.method.as_str()) {
            ("jobs", "submit_model_job") => {
                Ok(json!({ "job_id": "job-42", "namespace": "ext:jobs" }))
            }
            ("jobs", "cancel_job") => Ok(json!({ "ok": true })),
            ("jobs", "get_job") => Ok(json!({
                "job": { "job_id": "job-42", "status": "completed", "purpose": "goal.verifier" }
            })),
            ("jobs", "list_jobs") => Ok(json!({
                "jobs": [{ "job_id": "job-42", "status": "completed" }]
            })),
            ("session_log", "append_entry") => {
                let ns = call
                    .params
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("ext");
                let data = call.params.get("data").cloned().unwrap_or(Value::Null);
                let id = format!("entry-{}", self.entries.lock().unwrap().len() + 1);
                self.entries.lock().unwrap().push(json!({
                    "id": id,
                    "type": "custom",
                    "namespace": ns,
                    "data": data,
                }));
                Ok(json!(id))
            }
            ("session_log", "set_state") => {
                let key = call.params.get("key").and_then(Value::as_str).unwrap_or("");
                let value = call.params.get("value").cloned().unwrap_or(Value::Null);
                let mut entries = self.entries.lock().unwrap();
                let rev = entries.len() + 1;
                let id = format!("state-{rev}");
                entries.push(json!({
                    "id": id,
                    "type": "state",
                    "key": key,
                    "revision": rev,
                    "value": value,
                }));
                Ok(json!(id))
            }
            ("session_log", "read_entries") => {
                let entries = self.entries.lock().unwrap().clone();
                Ok(json!({ "entries": entries }))
            }
            ("session_log", "read_messages") => {
                let messages = self.messages.lock().unwrap().clone();
                Ok(json!({ "messages": messages }))
            }
            ("session_log", "bookmarks") => Ok(json!({ "bookmarks": [] })),
            ("ui", "show") => Ok(json!({ "id": "ui-1", "extension": call.extension_id })),
            ("ui", "wait") => Ok(self.ui_response.lock().unwrap().clone().unwrap_or_else(
                || json!({ "action": "submitted", "values": { "objective": "ship it" } }),
            )),
            ("ui", "update") | ("ui", "close") => Ok(json!({ "ok": true })),
            ("session_control", "compact") => Ok(json!({ "summary": "compacted" })),
            ("session_control", "fork") => Ok(json!({ "session_id": "fork-1" })),
            ("session_control", "navigate_tree") => Ok(json!({ "leaf_id": "leaf-9" })),
            ("session_control", "rename") => Ok(json!({ "ok": true })),
            ("session_control", "is_idle") => Ok(json!({ "is_idle": true })),
            ("input_admission", "request_input") => Ok(json!("req-1")),
            _ => Ok(json!({ "ok": true })),
        }
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        vec![
            "jobs".into(),
            "session_log".into(),
            "session_control".into(),
            "ui".into(),
            "input_admission".into(),
            "cache".into(),
            "bus".into(),
        ]
    }
}

fn all_caps() -> BTreeSet<String> {
    [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        PROVIDER_REGISTER,
        HOOK_REGISTER,
        MIDDLEWARE_REGISTER,
        SKILL_REGISTER,
        TEMPLATE_REGISTER,
        SUBAGENT_REGISTER,
        EVENT_SUBSCRIBE,
        EVENT_PUBLISH,
        SESSION_WRITE,
        SESSION_READ,
        SESSION_CONTROL,
        STATE_WRITE,
        TURN_REQUEST,
        MODEL_CALL,
        UI_REQUEST,
        CONTEXT_READ,
        PROMPT_MODIFY,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn make_spec(id: &str, dir: &Path, script: &str, caps: Vec<&str>) -> ExtensionLoadSpec {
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
            entry: Some("main.lua".to_string()),
            requires: caps.into_iter().map(str::to_string).collect(),
            ..AbiManifest::default()
        },
        root_dir: Some(ext_dir),
        config: json!({}),
        consented_capabilities: None,
    }
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "c1".into(),
        tool_name: name.into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text content block, got {other:?}"),
    }
}

#[tokio::test]
async fn provider_streaming_and_array_return_work() {
    let dir = tempfile::tempdir().unwrap();
    let spec = make_spec(
        "prov",
        dir.path(),
        r#"
loom.register_provider{
  name = "stream_prov",
  models = { { id = "m1", provider = "stream_prov" } },
  stream = function(req, emit)
    emit{ type = "text_delta", index = 0, delta = "hello " }
    emit{
      type = "message",
      role = "assistant",
      content = { { type = "text", text = "hello " .. req.model } },
    }
    return { { type = "text_delta", index = 0, delta = "ignored" } }
  end,
}
loom.register_provider{
  name = "array_prov",
  stream = function(req)
    return {
      { type = "error", error = "boom:" .. req.model },
    }
  end,
}
"#,
        vec![PROVIDER_REGISTER],
    );
    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(ParityRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            all_caps().clone(),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let providers: Vec<_> = generation.contributions().providers().cloned().collect();
    assert_eq!(providers.len(), 2);
    assert_eq!(providers[0].catalog_models.len(), 1);

    let req = ModelRequest {
        model: "test-m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: Vec::new(),
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let events: Vec<ModelEvent> = providers[0].provider.stream(req.clone()).collect().await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(matches!(&events[0], ModelEvent::TextDelta { delta, .. } if delta == "hello "));
    assert!(matches!(&events[1], ModelEvent::Message(msg) if msg.role == Role::Assistant));

    let err_events: Vec<ModelEvent> = providers[1].provider.stream(req).collect().await;
    assert_eq!(err_events.len(), 1);
    assert!(matches!(&err_events[0], ModelEvent::Error(e) if e.message == "boom:test-m"));

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn all_core_hooks_and_policy_hooks_work() {
    let dir = tempfile::tempdir().unwrap();
    let spec = make_spec(
        "hooks",
        dir.path(),
        r#"
loom.on("transform_input", function(ev)
  return ev.input .. "!"
end)
loom.on("transform_context", function(ev)
  return { messages = ev.messages }
end)
loom.on("request_context", function()
  return { { kind = "note", content = "ctx-item" } }
end)
loom.on("convert_to_llm", function(ev)
  local msgs = ev.messages
  table.insert(msgs, { role = "user", content = { { type = "text", text = "converted" } } })
  return msgs
end)
loom.on("before_provider_request", function(ev)
  return { decision = "modify", model = ev.model .. "-mod" }
end)
loom.on("after_provider_response", function(ev)
  local msg = ev.message
  msg.content = { { type = "text", text = "rewritten" } }
  return msg
end)
loom.on("model_select", function(ev)
  return { provider = "p2", model = ev.model .. "-sel", thinking = "low" }
end)
loom.on("tool_loadout", function()
  return { disable = { "bash" } }
end)
loom.on("provider_headers", function(ev)
  return { ["x-ext"] = ev.provider }
end)
loom.on("session_before_fork", function(ev)
  return { action = "veto", reason = "blocked:" .. ev.from_entry_id }
end)
loom.on("resource_discovery", function()
  return {
    skills = { { name = "s1", description = "d", body = "b" } },
    prompts = {},
    themes = {},
  }
end)
"#,
        vec![HOOK_REGISTER],
    );
    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(ParityRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            all_caps().clone(),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let hook_for = |point: loom_core::HookPoint| {
        generation
            .contributions()
            .hooks()
            .find(|h| h.has_point(point))
            .unwrap_or_else(|| panic!("missing hook for {point:?}"))
            .hook
            .clone()
    };

    let ctx = loom_core::ReadonlyContext::default();
    let mut input = AgentInput::text("hi");
    hook_for(loom_core::HookPoint::InputTransform)
        .transform_input(&ctx, &mut input)
        .await
        .unwrap();
    assert!(matches!(input.content.first(), Some(ContentBlock::Text { text }) if text == "hi!"));

    let prompt = SystemPrompt {
        sections: vec![PromptSection::new("base", "Base", "sys")],
    };
    let mut messages = vec![Message::user("u1")];
    let tools: Vec<ToolDefinition> = Vec::new();
    let params = ModelParams::default();
    let mut ctx_t = ContextTransform {
        messages: &mut messages,
        system_prompt: &prompt,
        tools: &tools,
        params: &params,
    };
    hook_for(loom_core::HookPoint::ContextTransform)
        .transform_context(&ctx, &mut ctx_t)
        .await
        .unwrap();
    assert_eq!(messages.len(), 1);

    let req_ctx = RequestContext {
        messages: &messages,
        system_prompt: &prompt,
        tools: &tools,
        params: &params,
    };
    let items = hook_for(loom_core::HookPoint::ContextInject)
        .request_context(&ctx, &req_ctx)
        .await
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].provenance.kind, "note");
    assert_eq!(items[0].provenance.source, "extension:hooks");

    hook_for(loom_core::HookPoint::ModelConvert)
        .convert_to_llm(&ctx, &mut messages)
        .await
        .unwrap();
    assert_eq!(messages.len(), 2);

    let mut req = ModelRequest {
        model: "m".into(),
        system: None,
        messages: messages.clone(),
        tools: Vec::new(),
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    hook_for(loom_core::HookPoint::ModelRequest)
        .before_provider_request(&ctx, &mut req)
        .await
        .unwrap();
    assert_eq!(req.model, "m-mod");

    let mut resp = Message::assistant_text("orig");
    hook_for(loom_core::HookPoint::ModelResponse)
        .after_provider_response(&ctx, &mut resp)
        .await
        .unwrap();
    assert!(
        matches!(resp.content.first(), Some(ContentBlock::Text { text }) if text == "rewritten")
    );

    let mut sel = ModelSelectionContext {
        provider: "p1".into(),
        model: "m1".into(),
        params: ModelParams::default(),
        trigger: Some("turn".into()),
    };
    hook_for(loom_core::HookPoint::ModelSelect)
        .model_select(&ctx, &mut sel)
        .await
        .unwrap();
    assert_eq!(sel.provider, "p2");
    assert_eq!(sel.model, "m1-sel");
    assert!(sel.params.thinking.is_some());

    let headers = hook_for(loom_core::HookPoint::ModelHeaders)
        .provider_headers(
            &ctx,
            &ProviderHeaderContext {
                provider: "anthropic".into(),
                model: "claude".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        headers,
        vec![("x-ext".to_string(), "anthropic".to_string())]
    );

    let mut loadout = ToolLoadout::new(Vec::new(), Vec::new());
    hook_for(loom_core::HookPoint::ToolLoadout)
        .tool_loadout(&ctx, &mut loadout)
        .await
        .unwrap();

    let (_id, mut_handler) = generation
        .contributions()
        .session_mutations()
        .next()
        .unwrap();
    let scope = AbiExecutionScope::root("s1");
    let decision = mut_handler
        .before_mutation(
            &SessionMutation::Fork {
                from_entry_id: "e9".into(),
            },
            &scope,
        )
        .await
        .unwrap();
    assert_eq!(decision, SessionMutationDecision::Veto("blocked:e9".into()));

    let disc = generation
        .contributions()
        .resource_discovery_hooks()
        .next()
        .unwrap();
    let discovered = disc.discover(json!({}), &scope).await.unwrap();
    assert_eq!(discovered["skills"][0]["name"], "s1");
    assert_eq!(discovered["prompts"], json!([]));
    assert_eq!(discovered["themes"], json!([]));

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn jobs_ephemeral_session_log_ui_and_control_bridge_work() {
    let dir = tempfile::tempdir().unwrap();
    let spec = make_spec(
        "bridge",
        dir.path(),
        r#"
loom.register_tool{
  name = "exercise",
  execute = function(_, ctx)
    loom.ephemeral.set("k", { v = 7 })
    local eph = loom.ephemeral.get("k")
    local deleted = loom.ephemeral.delete("k")
    local job_id = loom.model.complete({
      purpose = "test",
      messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
    })
    local job = loom.jobs.get(job_id)
    local jobs = loom.jobs.list()
    local cancelled = loom.jobs.cancel(job_id)
    loom.append_entry({ namespace = "ns", data = { x = 1 } })
    local entries = ctx.read_entries({ namespace = "ns" })
    local msgs = ctx.session.messages()
    local handle = ctx.show_ui({ title = "Hi", body = {} })
    local resp = ctx.request_ui({ title = "Form", body = { { type = "form", fields = {} } } })
    local compacted = ctx.compact_session({ instructions = "trim" })
    local forked = ctx.fork_session()
    local nav = ctx.navigate_tree("leaf-9")
    return loom.json.encode({
      eph = eph.v,
      deleted = deleted,
      job_id = job_id,
      job_status = job.status,
      jobs_count = #jobs,
      cancelled = cancelled,
      entries_count = #entries,
      msgs_count = #msgs,
      handle_id = handle.id,
      ui_action = resp.action,
      compacted = compacted.summary,
      forked = forked.session_id,
      nav = nav.leaf_id,
    })
  end,
}
"#,
        vec![
            TOOL_REGISTER,
            MODEL_CALL,
            SESSION_WRITE,
            SESSION_READ,
            SESSION_CONTROL,
            UI_REQUEST,
        ],
    );
    let router = Arc::new(ParityRouter::default());
    router.messages.lock().unwrap().push(json!({
        "role": "user",
        "content": [{ "type": "text", "text": "hello" }]
    }));
    let adapter = LuaRuntimeAdapter::new();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            all_caps().clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let tool = generation
        .contributions()
        .tools()
        .next()
        .unwrap()
        .tool
        .clone();
    let res = tool.execute(json!({}), tool_ctx("exercise")).await;
    assert!(!res.is_error, "{}", text_of(&res));
    let out: Value = serde_json::from_str(&text_of(&res)).unwrap();
    assert_eq!(out["eph"], 7);
    assert_eq!(out["deleted"], true);
    assert_eq!(out["job_id"], "job-42");
    assert_eq!(out["job_status"], "completed");
    assert_eq!(out["jobs_count"], 1);
    assert_eq!(out["cancelled"], true);
    assert_eq!(out["entries_count"], 1);
    assert_eq!(out["msgs_count"], 1);
    assert_eq!(out["handle_id"], "ui-1");
    assert_eq!(out["ui_action"], "submitted");
    assert_eq!(out["compacted"], "compacted");
    assert_eq!(out["forked"], "fork-1");
    assert_eq!(out["nav"], "leaf-9");

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn scoped_contributions_propagate_subagent_scope() {
    let dir = tempfile::tempdir().unwrap();
    let spec = make_spec(
        "scoped",
        dir.path(),
        r#"
loom.register_tool{
  name = "who",
  execute = function(_, ctx)
    ctx.invoke("probe", "ping", {})
    return loom.json.encode({
      session_id = ctx.scope.session_id,
      agent_kind = ctx.scope.agent_kind,
      config_dir = ctx.config_dir,
      plan = ctx.host.plan_mode == true,
    })
  end,
}
"#,
        vec![TOOL_REGISTER],
    );
    let router = Arc::new(ParityRouter::default());
    let adapter = LuaRuntimeAdapter::new();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            all_caps().clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(generation.load_errors().is_empty());

    let root = AbiExecutionScope::root("root-sess")
        .with_host_metadata("config_dir", "/cfg")
        .with_host_metadata("plan_mode", true);
    let root_set = generation
        .scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(root.clone()));

    let root_tool = root_set.tools().next().unwrap().tool.clone();
    let root_res = root_tool.execute(json!({}), tool_ctx("who")).await;
    let root_json: Value = serde_json::from_str(&text_of(&root_res)).unwrap();
    assert_eq!(root_json["session_id"], "root-sess");
    assert_eq!(root_json["agent_kind"], "root");
    assert_eq!(root_json["config_dir"], "/cfg");
    assert_eq!(root_json["plan"], true);

    let child = AbiExecutionScope::child(&root, "child-sess");
    let scoped_set = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(child.clone()),
    );
    let child_tool = scoped_set.tools().next().unwrap().tool.clone();
    let child_res = child_tool.execute(json!({}), tool_ctx("who")).await;
    let child_json: Value = serde_json::from_str(&text_of(&child_res)).unwrap();
    assert_eq!(child_json["session_id"], "child-sess");
    assert_eq!(child_json["agent_kind"], "subagent");
    assert_eq!(child_json["plan"], false);

    let calls = router.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].scope.session_id, "root-sess");
    assert_eq!(calls[1].scope.session_id, "child-sess");
    assert_eq!(calls[1].scope.agent_kind, AgentKind::Subagent);

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn missing_capability_and_invalid_subagent_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let denied = make_spec(
        "denied",
        dir.path(),
        r#"loom.register_tool{ name = "nope", execute = function() return "x" end }"#,
        vec![],
    );
    let bad_sub = make_spec(
        "bad_sub",
        dir.path(),
        r#"loom.register_subagent{ name = "", description = "bad" }"#,
        vec![SUBAGENT_REGISTER],
    );
    let adapter = LuaRuntimeAdapter::new();
    let preview = adapter
        .preview(&[denied, bad_sub], &all_caps())
        .await
        .unwrap();
    assert_eq!(preview.load_errors.len(), 2);
    assert!(preview.load_errors[0].message.contains(TOOL_REGISTER));
    assert_eq!(preview.load_errors[1].extension_id, "bad_sub");
}

#[tokio::test]
async fn preview_denies_service_calls_with_canonical_capability_denied() {
    let dir = tempfile::tempdir().unwrap();
    let probe = make_spec(
        "preview_probe",
        dir.path(),
        r#"
local ok, err = pcall(function()
    loom.bus.publish("demo/ping", { hello = "world" })
end)
assert(not ok, "service call during preview must fail")
error(tostring(err))
"#,
        vec![EVENT_PUBLISH],
    );
    let adapter = LuaRuntimeAdapter::new();
    let preview = adapter.preview(&[probe], &all_caps()).await.unwrap();
    assert_eq!(preview.load_errors.len(), 1);
    assert!(
        preview.load_errors[0]
            .message
            .contains("missing capability: preview:bus:publish"),
        "unexpected preview error: {}",
        preview.load_errors[0].message
    );
}

#[tokio::test]
async fn discovery_loads_scripts_and_packages_respecting_config_and_order() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join("extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("loose.lua"),
        r#"loom.register_tool{ name = "loose_t", execute = function() return "ok" end }"#,
    )
    .unwrap();
    std::fs::write(ext_dir.join("disabled.lua"), "error('should not load')").unwrap();
    let pkg_dir = ext_dir.join("pkg");
    std::fs::create_dir_all(&pkg_dir).unwrap();
    std::fs::write(
        pkg_dir.join("manifest.toml"),
        "name = \"pkg\"\nversion = \"0.1.0\"\napi_version = 1\nentry = \"main.lua\"\nconfig_schema = \"config.schema.json\"\nrequires = [\"tool:register\"]\n",
    )
    .unwrap();
    std::fs::write(
        pkg_dir.join("config.schema.json"),
        r#"{ "type": "object", "properties": { "greeting": { "type": "string" } }, "additionalProperties": false }"#,
    )
    .unwrap();
    std::fs::write(pkg_dir.join("main.lua"), "").unwrap();

    let mut configs = BTreeMap::new();
    configs.insert("disabled".to_string(), json!({ "enabled": false }));
    configs.insert(
        "pkg".to_string(),
        json!({ "enabled": true, "greeting": "yo" }),
    );

    let result =
        discover_lua_specs_in_dirs(&[ext_dir], &[], &[TOOL_REGISTER.to_string()], &configs);
    assert!(result.load_errors.is_empty(), "{:?}", result.load_errors);
    let ids: Vec<_> = result.specs.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["loose", "pkg"]);
    assert_eq!(result.specs[1].config, json!({ "greeting": "yo" }));
}

#[tokio::test]
async fn real_loom_goal_extension_loads_and_runs_lifecycle() {
    let goal_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../extensions/loom-goal")
        .canonicalize()
        .unwrap();
    let raw_manifest = std::fs::read_to_string(goal_dir.join("manifest.toml")).unwrap();
    let mut manifest = parse_abi_manifest_toml(&raw_manifest).unwrap();
    manifest.runtime = Some("lua".to_string());
    let spec = ExtensionLoadSpec {
        id: manifest.id.clone(),
        origin: ExtensionOrigin::extension(&manifest.id),
        manifest,
        root_dir: Some(goal_dir),
        config: json!({}),
        consented_capabilities: None,
    };

    let router = Arc::new(ParityRouter::default());
    let adapter = LuaRuntimeAdapter::new();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            all_caps().clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "loom-goal load errors: {:?}",
        generation.load_errors()
    );

    let tool_names: Vec<_> = generation
        .contributions()
        .tools()
        .map(|t| t.tool.name().to_string())
        .collect();
    assert!(tool_names.contains(&"get_goal".to_string()));
    assert!(tool_names.contains(&"create_goal".to_string()));
    assert!(tool_names.contains(&"update_goal".to_string()));

    let cmd_names: Vec<_> = generation
        .contributions()
        .commands()
        .map(|c| c.spec().name)
        .collect();
    assert_eq!(cmd_names, vec!["goal".to_string()]);
    assert_eq!(generation.contributions().hooks().count(), 1);

    let scope = AbiExecutionScope::root("goal-sess");
    let scoped = generation.scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
        scope.clone(),
    ));

    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                reason: SessionStartReason::Initial,
                session_id: Some(scope.session_id.clone()),
            },
            scope.clone(),
        ))
        .await
        .unwrap();
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::AgentStart,
            scope.clone(),
        ))
        .await
        .unwrap();
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::TurnStart { turn: 1 },
            scope.clone(),
        ))
        .await
        .unwrap();
    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::ModelCallEnd {
                message: Message::assistant_text("working"),
            },
            scope.clone(),
        ))
        .await
        .unwrap();

    let goal_cmd = generation
        .contributions()
        .commands()
        .next()
        .unwrap()
        .clone();
    let set_out = goal_cmd
        .execute(
            "set ship microkernel",
            CommandContext {
                scope: scope.clone(),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .unwrap();
    assert!(
        set_out
            .output
            .as_deref()
            .unwrap_or("")
            .contains("ship microkernel"),
        "{set_out:?}"
    );

    let get_tool = scoped
        .tools()
        .find(|t| t.tool.name() == "get_goal")
        .unwrap()
        .tool
        .clone();
    let get_res = get_tool.execute(json!({}), tool_ctx("get_goal")).await;
    assert!(!get_res.is_error, "{}", text_of(&get_res));
    let summary: Value = serde_json::from_str(&text_of(&get_res)).unwrap();
    assert_eq!(summary["objective"], "ship microkernel");
    assert_eq!(summary["status"], "active");

    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::AgentSettled {
                branch: None,
                reason: Some(AgentEndReason::Completed),
                error: None,
            },
            scope.clone(),
        ))
        .await
        .unwrap();

    let errors = generation.take_runtime_errors();
    assert!(
        errors.is_empty(),
        "unexpected loom-goal runtime errors: {errors:?}"
    );

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
