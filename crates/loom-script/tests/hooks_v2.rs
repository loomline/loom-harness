use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::Arc;

use loom_core::{
    AgentEndReason, AgentInput, CancellationToken, ContentBlock, ContextTransform, Hook,
    HookDecision, HookEvent, Message, ModelParams, ModelRequest, PromptSection, SystemPrompt,
    ToolCallContext, ToolDefinition, ToolResult,
};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use serde_json::{Value, json};
use tempfile::TempDir;

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn host_with_script(source: &str) -> (TempDir, ExtensionHost) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    (dir, host)
}

fn hook_of(set: &ExtensionSet) -> Arc<dyn Hook> {
    let hooks = set.hooks();
    assert_eq!(hooks.len(), 1);
    hooks[0].clone()
}

fn call_ctx(tool_name: &str, arguments: Value) -> ToolCallContext {
    ToolCallContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        arguments,
        cancel: CancellationToken::new(),
    }
}

fn request(model: &str, system: Option<&str>) -> ModelRequest {
    ModelRequest {
        model: model.to_string(),
        system: system.map(str::to_string),
        messages: vec![Message::user("there")],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    }
}

fn section(id: &str) -> PromptSection {
    PromptSection::new(id, format!("title-{id}"), format!("body-{id}"))
}

#[tokio::test]
async fn notification_events_dispatch_to_registered_callbacks() {
    let (_dir, host) = host_with_script(
        r#"
seen = {}
local function record(kind, extra)
  local entry = { kind = kind }
  if extra then
    for k, v in pairs(extra) do entry[k] = v end
  end
  table.insert(seen, entry)
end

loom.on("agent_start", function(ev) record("agent_start", { type = ev.type }) end)
loom.on("agent_start", function(ev) record("agent_start_second", { type = ev.type }) end)
loom.on("turn_start", function(ev) record("turn_start", { turn = ev.turn }) end)
loom.on("turn_end", function(ev) record("turn_end", { turn = ev.turn }) end)
loom.on("agent_end", function(ev) record("agent_end", { reason = ev.reason }) end)
loom.on("model_call_start", function(ev) record("model_call_start", { model = ev.model }) end)
loom.on("model_call_end", function(ev)
  record("model_call_end", { text = ev.message.content[1].text })
end)
loom.on("tool_call_start", function(ev)
  record("tool_call_start", { id = ev.tool_call_id, name = ev.tool_name, x = ev.arguments.x })
end)
loom.on("tool_call_end", function(ev)
  record("tool_call_end", { id = ev.tool_call_id, name = ev.tool_name, is_error = ev.is_error })
end)
loom.on("system_prompt_assembled", function(ev)
  record("system_prompt_assembled", { prompt = ev.prompt })
end)
loom.on("custom", function(ev)
  record("custom", { name = ev.name, payload = ev.payload.value, type = ev.type })
  return "ignored"
end)

loom.register_tool{
  name = "seen",
  execute = function() return seen end,
}
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    hook.on_event(&HookEvent::AgentStart).await.unwrap();
    hook.on_event(&HookEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    hook.on_event(&HookEvent::TurnEnd { turn: 1 })
        .await
        .unwrap();
    hook.on_event(&HookEvent::AgentEnd {
        reason: AgentEndReason::Completed,
    })
    .await
    .unwrap();
    hook.on_event(&HookEvent::ModelCallStart {
        model: "m1".to_string(),
    })
    .await
    .unwrap();
    hook.on_event(&HookEvent::ModelCallEnd {
        message: Message::assistant_text("hi"),
    })
    .await
    .unwrap();
    hook.on_event(&HookEvent::ToolCallStart {
        tool_call_id: "c1".to_string(),
        tool_name: "t1".to_string(),
        arguments: json!({"x": 7}),
    })
    .await
    .unwrap();
    hook.on_event(&HookEvent::ToolCallEnd {
        tool_call_id: "c1".to_string(),
        tool_name: "t1".to_string(),
        is_error: true,
    })
    .await
    .unwrap();
    hook.on_event(&HookEvent::SystemPromptAssembled {
        prompt: "prompt text".to_string(),
    })
    .await
    .unwrap();
    hook.on_event(&HookEvent::Custom {
        name: "notify".to_string(),
        payload: json!({"value": 9}),
    })
    .await
    .unwrap();

    assert!(set.take_runtime_errors().is_empty());

    let tool = set.tools()[0].clone();
    let result = tool
        .execute(
            json!({}),
            loom_core::ToolContext {
                call_id: "c".to_string(),
                tool_name: "seen".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
            },
        )
        .await;
    assert!(!result.is_error);
    let ContentBlock::Text { text } = &result.content[0] else {
        panic!("expected text result");
    };
    let seen: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        seen,
        json!([
            {"kind": "agent_start", "type": "agent_start"},
            {"kind": "agent_start_second", "type": "agent_start"},
            {"kind": "turn_start", "turn": 1},
            {"kind": "turn_end", "turn": 1},
            {"kind": "agent_end", "reason": "completed"},
            {"kind": "model_call_start", "model": "m1"},
            {"kind": "model_call_end", "text": "hi"},
            {"kind": "tool_call_start", "id": "c1", "name": "t1", "x": 7},
            {"kind": "tool_call_end", "id": "c1", "name": "t1", "is_error": true},
            {"kind": "system_prompt_assembled", "prompt": "prompt text"},
            {"kind": "custom", "name": "notify", "payload": 9, "type": "custom"},
        ])
    );
}

#[tokio::test]
async fn notification_event_errors_are_contained() {
    let (_dir, host) = host_with_script(
        r#"
ran = false
loom.on("tool_call_start", function(ev) error("event boom") end)
loom.on("tool_call_start", function(ev)
  ran = true
end)
loom.register_tool{
  name = "ran",
  execute = function() return tostring(ran) end,
}
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);
    let event = HookEvent::ToolCallStart {
        tool_call_id: "c".to_string(),
        tool_name: "t".to_string(),
        arguments: json!({}),
    };
    hook.on_event(&event).await.unwrap();
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:tool_call_start");
    assert!(errors[0].message.contains("event boom"));
    let result = set.tools()[0]
        .execute(
            json!({}),
            loom_core::ToolContext {
                call_id: "c".to_string(),
                tool_name: "ran".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
            },
        )
        .await;
    let ContentBlock::Text { text } = &result.content[0] else {
        panic!("expected text");
    };
    assert_eq!(text, "true");
}

#[tokio::test]
async fn on_system_prompt_modifies_sections_in_registration_order() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("on_system_prompt", function(ev)
  if ev.type ~= "on_system_prompt" then return nil end
  local first = ev.sections[1]
  if not first then return nil end
  if first.id == "base" then
    return {
      { id = "first", title = "T", body = "B" },
      { id = "keep", title = "K", body = "K" },
    }
  end
  if first.id == "array_style" then
    return { { id = "from_array", title = "T", body = "B" } }
  end
end)

loom.on("on_system_prompt", function(ev)
  local first = ev.sections[1]
  if not first then return nil end
  if first.id == "first" then
    local out = {}
    for _, s in ipairs(ev.sections) do table.insert(out, s) end
    table.insert(out, { id = "added", title = "A", body = "A" })
    return { sections = out }
  end
  if first.id == "sections_style" then
    return { sections = { { id = "from_wrapper", title = "T", body = "B" } } }
  end
  if first.id == "skip" then return false end
end)

loom.on("on_system_prompt", function(ev)
  local first = ev.sections[1]
  if not first then return nil end
  if first.id == "modify_style" then
    return { decision = "modify", sections = { { id = "from_modify", title = "M", body = "B" } } }
  end
  if first.id == "continue_style" then
    return {
      decision = "continue",
      sections = { { id = "should_not", title = "X", body = "X" } },
    }
  end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let mut sections = vec![section("base")];
    hook.on_system_prompt(&mut sections).await.unwrap();
    assert_eq!(
        sections,
        vec![
            PromptSection::new("first", "T", "B"),
            PromptSection::new("keep", "K", "K"),
            PromptSection::new("added", "A", "A"),
        ]
    );

    let mut sections = vec![section("array_style")];
    hook.on_system_prompt(&mut sections).await.unwrap();
    assert_eq!(sections, vec![PromptSection::new("from_array", "T", "B")]);

    let mut sections = vec![section("sections_style")];
    hook.on_system_prompt(&mut sections).await.unwrap();
    assert_eq!(sections, vec![PromptSection::new("from_wrapper", "T", "B")]);

    let mut sections = vec![section("modify_style")];
    hook.on_system_prompt(&mut sections).await.unwrap();
    assert_eq!(sections, vec![PromptSection::new("from_modify", "M", "B")]);

    let mut sections = vec![section("continue_style")];
    hook.on_system_prompt(&mut sections).await.unwrap();
    assert_eq!(sections, vec![section("continue_style")]);

    let mut sections = vec![section("skip")];
    hook.on_system_prompt(&mut sections).await.unwrap();
    assert_eq!(sections, vec![section("skip")]);

    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn on_system_prompt_invalid_and_denied_returns_fail_closed() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("on_system_prompt", function(ev)
  local first = ev.sections[1]
  if not first then return nil end
  if first.id == "deny" then return { decision = "deny", reason = "nope" } end
  if first.id == "ask" then return { decision = "ask" } end
  if first.id == "unknown" then return { decision = "frobnicate" } end
  if first.id == "bad_decision_type" then return { decision = true } end
  if first.id == "missing_sections" then return { decision = "modify" } end
  if first.id == "bad_sections" then
    return { decision = "modify", sections = { { id = 1, title = "T", body = "B" } } }
  end
  if first.id == "bad_return" then return "not a table" end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    for case in [
        "deny",
        "ask",
        "unknown",
        "bad_decision_type",
        "missing_sections",
        "bad_sections",
        "bad_return",
    ] {
        let mut sections = vec![section(case)];
        hook.on_system_prompt(&mut sections).await.unwrap_err();
        assert_eq!(
            sections,
            vec![section(case)],
            "case {case} changed sections"
        );
        let errors = set.take_runtime_errors();
        assert_eq!(errors.len(), 1, "case {case}: {errors:?}");
        assert_eq!(errors[0].source, "hook:on_system_prompt");
        if case == "deny" {
            assert!(errors[0].message.contains("cannot be denied"));
        }
    }
}

#[tokio::test]
async fn before_tool_call_decision_tables() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("before_tool_call", function(ev)
  local name = ev.tool_name
  if name == "deny" then
    return { decision = "deny", reason = "blocked:" .. ev.arguments.why }
  end
  if name == "deny_default" then return { decision = "deny" } end
  if name == "ask" then return { decision = "ask", reason = "approve me" } end
  if name == "ask_default" then return { decision = "ask" } end
  if name == "modify" then
    return {
      decision = "modify",
      arguments = { x = ev.arguments.x + 1 },
      tool_name = "renamed",
    }
  end
  if name == "modify_partial" then
    return { decision = "modify", tool_name = "only_name" }
  end
  if name == "continue" then
    return { decision = "continue", arguments = { x = 999 } }
  end
  if name == "unknown" then
    return { decision = "maybe", arguments = { x = 999 } }
  end
  if name == "bad_decision" then return { decision = 42 } end
  if name == "legacy" then return { deny = "legacy deny" } end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let mut call = call_ctx("deny", json!({"why": "policy"}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Deny("blocked:policy".to_string())
    );
    let mut call = call_ctx("deny_default", json!({}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Deny("denied by extension".to_string())
    );
    let mut call = call_ctx("ask", json!({}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Ask("approve me".to_string())
    );
    let mut call = call_ctx("ask_default", json!({}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Ask("approval required by extension".to_string())
    );
    let mut call = call_ctx("modify", json!({"x": 1}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(call.tool_name, "renamed");
    assert_eq!(call.arguments, json!({"x": 2}));
    let mut call = call_ctx("modify_partial", json!({"keep": true}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(call.tool_name, "only_name");
    assert_eq!(call.arguments, json!({"keep": true}));
    let mut call = call_ctx("continue", json!({"x": 1}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(call.arguments, json!({"x": 1}));
    let mut call = call_ctx("unknown", json!({"x": 1}));
    let error = hook.before_tool_call(&mut call).await.unwrap_err();
    assert!(error.message.contains("unknown decision"), "{error:?}");
    assert_eq!(call.arguments, json!({"x": 1}));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:before_tool_call");
    assert!(errors[0].message.contains("unknown decision"));
    let mut call = call_ctx("bad_decision", json!({}));
    let error = hook.before_tool_call(&mut call).await.unwrap_err();
    assert!(error.message.contains("decision"), "{error:?}");
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert!(errors[0].message.contains("decision"));
    let mut call = call_ctx("legacy", json!({}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Deny("legacy deny".to_string())
    );
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn before_model_call_decision_tables() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("before_model_call", function(ev)
  local model = ev.model
  if model == "deny" then
    return { decision = "deny", reason = "no model" }
  end
  if model == "deny_default" then return { decision = "deny" } end
  if model == "ask" then return { decision = "ask", reason = "confirm" } end
  if model == "ask_default" then return { decision = "ask" } end
  if model == "modify" then
    return {
      decision = "modify",
      model = "new-model",
      params = { max_tokens = 55 },
      messages = {
        { role = "user", content = { { type = "text", text = "changed" } } },
      },
      system = "new system",
    }
  end
  if model == "modify_no_system" then
    return { decision = "modify", model = "kept-system" }
  end
  if model == "continue" then
    return { decision = "continue", model = "should-not-apply" }
  end
  if model == "unknown" then return { decision = "wat" } end
  if model == "legacy" then return { model = "legacy-model" } end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let mut req = request("deny", None);
    assert_eq!(
        hook.before_provider_request(&mut req).await.unwrap(),
        HookDecision::Deny("no model".to_string())
    );
    let mut req = request("deny_default", None);
    assert_eq!(
        hook.before_provider_request(&mut req).await.unwrap(),
        HookDecision::Deny("denied by extension".to_string())
    );
    let mut req = request("ask", None);
    assert_eq!(
        hook.before_provider_request(&mut req).await.unwrap(),
        HookDecision::Ask("confirm".to_string())
    );
    let mut req = request("ask_default", None);
    assert_eq!(
        hook.before_provider_request(&mut req).await.unwrap(),
        HookDecision::Ask("approval required by extension".to_string())
    );

    let mut req = request("modify", Some("orig system"));
    assert_eq!(
        hook.before_provider_request(&mut req).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(req.model, "new-model");
    assert_eq!(req.params.max_tokens, Some(55));
    assert_eq!(req.system, Some("new system".to_string()));
    assert_eq!(req.messages, vec![Message::user("changed")]);

    let mut req = request("modify_no_system", Some("orig system"));
    assert_eq!(
        hook.before_provider_request(&mut req).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(req.model, "kept-system");
    assert_eq!(req.system, Some("orig system".to_string()));

    let mut req = request("continue", Some("orig system"));
    assert_eq!(
        hook.before_provider_request(&mut req).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(req.model, "continue");

    let mut req = request("unknown", None);
    let error = hook.before_provider_request(&mut req).await.unwrap_err();
    assert!(error.message.contains("unknown decision"), "{error:?}");
    assert_eq!(req.model, "unknown");
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:before_model_call");

    let mut req = request("legacy", Some("orig system"));
    assert_eq!(
        hook.before_provider_request(&mut req).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(req.model, "legacy-model");
    assert_eq!(req.system, Some("orig system".to_string()));
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn decision_tables_on_transform_and_after_hooks() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("transform_input", function(ev)
  if ev.input == "mod" then return { decision = "modify", input = "changed" } end
  if ev.input == "mod_missing" then return { decision = "modify" } end
  if ev.input == "cont" then return { decision = "continue", input = "ignored" } end
  if ev.input == "deny" then return { decision = "deny", reason = "no" } end
  if ev.input == "ask" then return { decision = "ask" } end
  if ev.input == "unknown" then return { decision = "wat" } end
  if ev.input == "legacy" then return "legacy-changed" end
end)

loom.on("transform_context", function(ev)
  local first = ev.messages[1].content[1].text
  if first == "mod" then
    return {
      decision = "modify",
      messages = { { role = "user", content = { { type = "text", text = "changed" } } } },
    }
  end
  if first == "cont" then
    return {
      decision = "continue",
      messages = { { role = "user", content = { { type = "text", text = "ignored" } } } },
    }
  end
  if first == "deny" then return { decision = "deny" } end
  if first == "ask" then return { decision = "ask" } end
  if first == "legacy" then
    return { { role = "user", content = { { type = "text", text = "legacy" } } } }
  end
end)

loom.on("after_model_call", function(ev)
  local first = ev.message.content[1].text
  if first == "mod" then
    return {
      decision = "modify",
      message = { role = "assistant", content = { { type = "text", text = "changed" } } },
    }
  end
  if first == "cont" then
    return {
      decision = "continue",
      message = { role = "assistant", content = { { type = "text", text = "ignored" } } },
    }
  end
  if first == "deny" then return { decision = "deny" } end
  if first == "legacy" then
    return { role = "assistant", content = { { type = "text", text = "legacy" } } }
  end
end)

loom.on("after_tool_call", function(ev)
  local name = ev.tool_name
  if name == "mod" then
    return {
      decision = "modify",
      result = { content = { { type = "text", text = "changed" } }, is_error = false },
    }
  end
  if name == "cont" then
    return {
      decision = "continue",
      result = { content = { { type = "text", text = "ignored" } }, is_error = false },
    }
  end
  if name == "deny" then return { decision = "deny" } end
  if name == "ask" then return { decision = "ask" } end
  if name == "bad_result" then return { decision = "modify", result = { content = "nope" } } end
  if name == "legacy" then return { content = "legacy" } end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let mut input = AgentInput::text("mod");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input, AgentInput::text("changed"));
    let mut input = AgentInput::text("mod_missing");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input, AgentInput::text("mod_missing"));
    let mut input = AgentInput::text("cont");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input, AgentInput::text("cont"));
    let mut input = AgentInput::text("legacy");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input, AgentInput::text("legacy-changed"));
    assert!(set.take_runtime_errors().is_empty());
    for case in ["deny", "ask", "unknown"] {
        let mut input = AgentInput::text(case);
        hook.transform_input(&mut input).await.unwrap_err();
        assert_eq!(input, AgentInput::text(case));
        let errors = set.take_runtime_errors();
        assert_eq!(errors.len(), 1, "case {case}");
        assert_eq!(errors[0].source, "hook:transform_input");
    }

    let prompt = SystemPrompt::new();
    let tools: &[ToolDefinition] = &[];
    let params = ModelParams::default();
    let mut messages = vec![Message::user("mod")];
    let mut context = ContextTransform {
        messages: &mut messages,
        system_prompt: &prompt,
        tools,
        params: &params,
    };
    hook.transform_context(&mut context).await.unwrap();
    assert_eq!(messages, vec![Message::user("changed")]);
    let mut messages = vec![Message::user("cont")];
    let mut context = ContextTransform {
        messages: &mut messages,
        system_prompt: &prompt,
        tools,
        params: &params,
    };
    hook.transform_context(&mut context).await.unwrap();
    assert_eq!(messages, vec![Message::user("cont")]);
    let mut messages = vec![Message::user("legacy")];
    let mut context = ContextTransform {
        messages: &mut messages,
        system_prompt: &prompt,
        tools,
        params: &params,
    };
    hook.transform_context(&mut context).await.unwrap();
    assert_eq!(messages, vec![Message::user("legacy")]);
    assert!(set.take_runtime_errors().is_empty());
    for case in ["deny", "ask"] {
        let mut messages = vec![Message::user(case)];
        let mut context = ContextTransform {
            messages: &mut messages,
            system_prompt: &prompt,
            tools,
            params: &params,
        };
        hook.transform_context(&mut context).await.unwrap_err();
        assert_eq!(messages, vec![Message::user(case)]);
        let errors = set.take_runtime_errors();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].source, "hook:transform_context");
    }

    let mut message = Message::assistant_text("mod");
    hook.after_provider_response(&mut message).await.unwrap();
    assert_eq!(message, Message::assistant_text("changed"));
    let mut message = Message::assistant_text("cont");
    hook.after_provider_response(&mut message).await.unwrap();
    assert_eq!(message, Message::assistant_text("cont"));
    let mut message = Message::assistant_text("legacy");
    hook.after_provider_response(&mut message).await.unwrap();
    assert_eq!(message, Message::assistant_text("legacy"));
    assert!(set.take_runtime_errors().is_empty());
    let mut message = Message::assistant_text("deny");
    hook.after_provider_response(&mut message)
        .await
        .unwrap_err();
    assert_eq!(message, Message::assistant_text("deny"));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:after_model_call");

    let call = call_ctx("mod", json!({}));
    let mut result = ToolResult::text("orig");
    hook.after_tool_call(&call, &mut result).await.unwrap();
    assert_eq!(result, ToolResult::text("changed"));
    let call = call_ctx("cont", json!({}));
    let mut result = ToolResult::text("orig");
    hook.after_tool_call(&call, &mut result).await.unwrap();
    assert_eq!(result, ToolResult::text("orig"));
    let call = call_ctx("legacy", json!({}));
    let mut result = ToolResult::text("orig");
    hook.after_tool_call(&call, &mut result).await.unwrap();
    assert_eq!(result, ToolResult::text("legacy"));
    assert!(set.take_runtime_errors().is_empty());
    for case in ["deny", "ask", "bad_result"] {
        let call = call_ctx(case, json!({}));
        let mut result = ToolResult::text("orig");
        hook.after_tool_call(&call, &mut result).await.unwrap_err();
        assert_eq!(result, ToolResult::text("orig"));
        let errors = set.take_runtime_errors();
        assert_eq!(errors.len(), 1, "case {case}");
        assert_eq!(errors[0].source, "hook:after_tool_call");
    }
}

#[tokio::test]
async fn malformed_decision_reason_fails_closed() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("before_tool_call", function(ev)
  return { decision = "deny", reason = 42 }
end)
loom.on("before_model_call", function(ev)
  return { decision = "ask", reason = { code = "policy" } }
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let mut call = call_ctx("bash", json!({}));
    let error = hook.before_tool_call(&mut call).await.unwrap_err();
    assert!(
        error.message.contains("invalid `reason` value"),
        "{error:?}"
    );

    let mut req = request("m1", None);
    let error = hook.before_provider_request(&mut req).await.unwrap_err();
    assert!(
        error.message.contains("invalid `reason` value"),
        "{error:?}"
    );

    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 2, "errors: {errors:?}");
    assert!(
        errors
            .iter()
            .all(|e| e.message.contains("invalid `reason` value"))
    );
}

#[tokio::test]
async fn legacy_wrapper_tables_replace_messages_for_context_and_convert() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("transform_context", function(ev)
  local first = ev.messages[1].content[1].text
  if first == "legacy_wrap" then
    return { messages = { { role = "user", content = { { type = "text", text = "context-wrapped" } } } } }
  end
end)

loom.on("convert_to_llm", function(ev)
  local first = ev.messages[1].content[1].text
  if first == "legacy_wrap" then
    return { messages = { { role = "user", content = { { type = "text", text = "convert-wrapped" } } } } }
  end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let prompt = SystemPrompt::new();
    let tools: &[ToolDefinition] = &[];
    let params = ModelParams::default();
    let mut messages = vec![Message::user("legacy_wrap")];
    let mut context = ContextTransform {
        messages: &mut messages,
        system_prompt: &prompt,
        tools,
        params: &params,
    };
    hook.transform_context(&mut context).await.unwrap();
    assert_eq!(messages, vec![Message::user("context-wrapped")]);

    let mut messages = vec![Message::user("legacy_wrap")];
    hook.convert_to_llm(&mut messages).await.unwrap();
    assert_eq!(messages, vec![Message::user("convert-wrapped")]);
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn legacy_before_model_call_preserves_system_when_key_absent() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("before_model_call", function(ev)
  return { model = "changed" }
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);
    let mut req = request("orig", Some("keep system"));
    assert_eq!(
        hook.before_provider_request(&mut req).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(req.model, "changed");
    assert_eq!(req.system, Some("keep system".to_string()));
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn after_tool_call_hash_table_content_is_not_treated_as_empty() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("after_tool_call", function(ev)
  return { content = { foo = "bar" }, is_error = false }
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);
    let call = call_ctx("bash", json!({}));
    let mut result = ToolResult::text("keep");
    let error = hook.after_tool_call(&call, &mut result).await.unwrap_err();
    assert!(error.message.contains("invalid ToolResult"), "{error:?}");
    assert_eq!(result, ToolResult::text("keep"));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1, "errors: {errors:?}");
    assert!(errors[0].message.contains("invalid ToolResult"));
}
