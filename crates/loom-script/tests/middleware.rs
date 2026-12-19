use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use loom_core::{
    CancellationToken, CompactionNext, ContentBlock, Message, Middleware, MiddlewareRegistry,
    ModelCallNext, ModelEvent, ModelParams, ModelRequest, PromptSection, SystemPrompt,
    SystemPromptNext, ToolCallContext, ToolCallNext, ToolResult,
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

fn middleware_of(set: &ExtensionSet) -> Arc<dyn Middleware> {
    let middlewares = set.middlewares();
    assert_eq!(middlewares.len(), 1);
    middlewares[0].clone()
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.to_string(),
        system: Some("base-system".to_string()),
        messages: vec![Message::user("there")],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    }
}

fn tool_call(tool_name: &str, arguments: Value) -> ToolCallContext {
    ToolCallContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        arguments,
        cancel: CancellationToken::new(),
    }
}

fn model_next(captured: Arc<Mutex<Option<ModelRequest>>>) -> ModelCallNext {
    Arc::new(move |request| {
        let captured = Arc::clone(&captured);
        Box::pin(async move {
            *captured.lock().unwrap() = Some(request);
            let events: Vec<ModelEvent> =
                vec![ModelEvent::Message(Message::assistant_text("terminal"))];
            futures::stream::iter(events).boxed()
        })
    })
}

fn tool_next(captured: Arc<Mutex<Option<ToolCallContext>>>) -> ToolCallNext {
    Box::new(move |call| {
        Box::pin(async move {
            *captured.lock().unwrap() = Some(call);
            ToolResult::text("ok")
        })
    })
}

fn compaction_next(captured: Arc<Mutex<Option<Vec<Message>>>>) -> CompactionNext {
    Box::new(move |messages| {
        Box::pin(async move {
            *captured.lock().unwrap() = Some(messages);
            Ok("terminal".to_string())
        })
    })
}

fn prompt_next(captured: Arc<Mutex<Option<SystemPrompt>>>) -> SystemPromptNext {
    Box::new(move |prompt| {
        Box::pin(async move {
            *captured.lock().unwrap() = Some(prompt.clone());
            Ok(prompt)
        })
    })
}

const MIDDLEWARE_SCRIPT: &str = r##"
loom.register_middleware{
  name = "mw",
  model_call = function(ev)
    if ev.model == "boom" then error("model boom") end
    if ev.model == "malformed" then return "bad" end
    if ev.model == "rewrite" then
      return {
        model = "rewritten-model",
        system = "mw-system:" .. ev.system,
        params = { temperature = 0.25, max_tokens = 111 },
      }
    end
    return nil
  end,
  tool_call = function(ev)
    if ev.tool_name == "boom" then error("tool boom") end
    if ev.tool_name == "malformed" then return 42 end
    if ev.tool_name == "rewrite" then
      return { tool_name = "renamed", arguments = { text = "changed:" .. ev.arguments.text } }
    end
    return nil
  end,
  compaction = function(ev)
    local n = #ev.messages
    if n == 1 then
      return { result = "summary:" .. ev.messages[1].content[1].text }
    end
    if n == 2 then
      return { messages = { ev.messages[1] } }
    end
    if n == 3 then error("compact boom") end
    if n == 4 then return { bad = "shape" } end
    return nil
  end,
  system_prompt = function(ev)
    if ev.prompt == "# boom\nbody" then error("prompt boom") end
    if ev.prompt == "# rewrite\nbody" then
      return { sections = { { id = "new", title = "New", body = "Section" } } }
    end
    if ev.prompt == "# malformed\nbody" then
      return { bad = true }
    end
    return nil
  end,
}
"##;

#[tokio::test]
async fn model_call_middleware_transforms_and_fails_closed() {
    let (_dir, host) = host_with_script(MIDDLEWARE_SCRIPT);
    let set = host.current();
    let middleware = middleware_of(&set);

    let captured = Arc::new(Mutex::new(None));
    let events: Vec<ModelEvent> = middleware
        .model_call(request("pass"), model_next(captured.clone()))
        .await
        .collect()
        .await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        captured.lock().unwrap().clone().unwrap().model,
        "pass".to_string()
    );

    *captured.lock().unwrap() = None;
    let _: Vec<ModelEvent> = middleware
        .model_call(request("rewrite"), model_next(captured.clone()))
        .await
        .collect()
        .await;
    let rewritten = captured.lock().unwrap().clone().unwrap();
    assert_eq!(rewritten.model, "rewritten-model");
    assert_eq!(rewritten.system, Some("mw-system:base-system".to_string()));
    assert_eq!(rewritten.params.temperature, Some(0.25));
    assert_eq!(rewritten.params.max_tokens, Some(111));

    for (model, expected, detail) in [
        ("boom", "extension middleware `mw` failed:", "model boom"),
        (
            "malformed",
            "extension middleware `mw` failed:",
            "invalid return: expected table or nil, got string",
        ),
    ] {
        *captured.lock().unwrap() = None;
        let events: Vec<ModelEvent> = middleware
            .model_call(request(model), model_next(captured.clone()))
            .await
            .collect()
            .await;
        assert!(captured.lock().unwrap().is_none(), "{model} called next");
        match &events[0] {
            ModelEvent::Error(error) => {
                assert!(
                    error.message.contains(expected) && error.message.contains(detail),
                    "{model}: got {}",
                    error.message
                );
                assert_eq!(error.phase, Some(loom_core::ErrorPhase::Middleware));
            }
            other => panic!("expected error event for {model}, got {other:?}"),
        }
    }
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert_eq!(errors[0].source, "middleware:mw:model_call");
    assert!(errors[0].message.contains("model boom"));
    assert_eq!(errors[1].source, "middleware:mw:model_call");
    assert!(errors[1].message.contains("invalid return"));
}

#[tokio::test]
async fn tool_call_middleware_transforms_and_fails_closed() {
    let (_dir, host) = host_with_script(MIDDLEWARE_SCRIPT);
    let set = host.current();
    let middleware = middleware_of(&set);

    let captured = Arc::new(Mutex::new(None));
    let result = middleware
        .tool_call(
            tool_call("rewrite", json!({"text": "orig"})),
            tool_next(captured.clone()),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "ok");
    let observed = captured.lock().unwrap().clone().unwrap();
    assert_eq!(observed.tool_name, "renamed");
    assert_eq!(observed.arguments, json!({"text": "changed:orig"}));

    *captured.lock().unwrap() = None;
    let result = middleware
        .tool_call(tool_call("pass", json!({})), tool_next(captured.clone()))
        .await;
    assert!(!result.is_error);
    assert_eq!(captured.lock().unwrap().clone().unwrap().tool_name, "pass");

    for (tool_name, expected, detail) in [
        ("boom", "extension middleware `mw` failed:", "tool boom"),
        (
            "malformed",
            "extension middleware `mw` failed:",
            "invalid return: expected table or nil, got number",
        ),
    ] {
        *captured.lock().unwrap() = None;
        let result = middleware
            .tool_call(tool_call(tool_name, json!({})), tool_next(captured.clone()))
            .await;
        assert!(result.is_error, "{tool_name}");
        let text = text_of(&result);
        assert!(text.contains(expected) && text.contains(detail), "{}", text);
        assert!(
            captured.lock().unwrap().is_none(),
            "{tool_name} called next"
        );
    }
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors.iter().all(|e| e.source == "middleware:mw:tool_call"));
    assert!(errors[0].message.contains("tool boom"));
    assert!(errors[1].message.contains("invalid return"));
}

#[tokio::test]
async fn compaction_middleware_short_circuits_replaces_and_fails_closed() {
    let (_dir, host) = host_with_script(MIDDLEWARE_SCRIPT);
    let set = host.current();
    let middleware = middleware_of(&set);
    let registry = MiddlewareRegistry::new().with(middleware.clone());

    let captured = Arc::new(Mutex::new(None));
    let result = middleware
        .compaction(
            vec![Message::user("one")],
            compaction_next(captured.clone()),
        )
        .await
        .unwrap();
    assert_eq!(result, "summary:one");
    assert!(captured.lock().unwrap().is_none());

    *captured.lock().unwrap() = None;
    let result = middleware
        .compaction(
            vec![Message::user("one"), Message::user("two")],
            compaction_next(captured.clone()),
        )
        .await
        .unwrap();
    assert_eq!(result, "terminal");
    let observed = captured.lock().unwrap().clone().unwrap();
    assert_eq!(observed.len(), 1);
    assert_eq!(message_text(&observed[0]), "one");

    *captured.lock().unwrap() = None;
    let result = middleware
        .compaction(
            vec![
                Message::user("one"),
                Message::user("two"),
                Message::user("three"),
            ],
            compaction_next(captured.clone()),
        )
        .await
        .unwrap_err();
    assert!(
        result.message.contains("extension middleware `mw` failed:")
            && result.message.contains("compact boom"),
        "{result:?}"
    );

    let result = middleware
        .compaction(
            vec![
                Message::user("one"),
                Message::user("two"),
                Message::user("three"),
                Message::user("four"),
            ],
            compaction_next(captured.clone()),
        )
        .await
        .unwrap_err();
    assert!(
        result
            .message
            .contains("compaction middleware return must contain `messages` or `result`"),
        "{result:?}"
    );

    *captured.lock().unwrap() = None;
    let five: Vec<Message> = (1..=5)
        .map(|index| Message::user(format!("m{index}")))
        .collect();
    let result = middleware
        .compaction(five.clone(), compaction_next(captured.clone()))
        .await
        .unwrap();
    assert_eq!(result, "terminal");
    assert_eq!(captured.lock().unwrap().clone().unwrap().len(), five.len());

    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors
            .iter()
            .all(|e| e.source == "middleware:mw:compaction")
    );

    // Registry dispatch reaches the same adapter.
    let terminal = Arc::new(Mutex::new(None));
    let terminal_capture = Arc::clone(&terminal);
    let result = registry
        .run_compaction(vec![Message::user("registry")], move |messages| {
            let terminal_capture = Arc::clone(&terminal_capture);
            Box::pin(async move {
                *terminal_capture.lock().unwrap() = Some(messages);
                Ok("registry-terminal".to_string())
            })
        })
        .await
        .unwrap();
    assert_eq!(result, "summary:registry");
    assert!(terminal.lock().unwrap().is_none());
}

#[tokio::test]
async fn system_prompt_middleware_rewrites_and_records_failures() {
    let (_dir, host) = host_with_script(MIDDLEWARE_SCRIPT);
    let set = host.current();
    let middleware = middleware_of(&set);
    let registry = MiddlewareRegistry::new().with(middleware.clone());

    let captured = Arc::new(Mutex::new(None));
    let rewritten = middleware
        .system_prompt(
            SystemPrompt {
                sections: vec![PromptSection::new("rewrite", "rewrite", "body")],
            },
            prompt_next(captured.clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        rewritten.sections,
        vec![PromptSection::new("new", "New", "Section")]
    );
    assert_eq!(
        captured.lock().unwrap().clone().unwrap().sections,
        vec![PromptSection::new("new", "New", "Section")]
    );

    let boom_prompt = SystemPrompt {
        sections: vec![PromptSection::new("boom", "boom", "body")],
    };
    *captured.lock().unwrap() = None;
    let result = middleware
        .system_prompt(boom_prompt.clone(), prompt_next(captured.clone()))
        .await;
    assert!(result.is_err());
    assert!(captured.lock().unwrap().is_none());

    *captured.lock().unwrap() = None;
    let malformed_prompt = SystemPrompt {
        sections: vec![PromptSection::new("malformed", "malformed", "body")],
    };
    let result = middleware
        .system_prompt(malformed_prompt.clone(), prompt_next(captured.clone()))
        .await;
    assert!(result.is_err());
    assert!(captured.lock().unwrap().is_none());

    *captured.lock().unwrap() = None;
    let passed_prompt = SystemPrompt {
        sections: vec![PromptSection::new("normal", "normal", "body")],
    };
    let result = registry
        .run_system_prompt(passed_prompt.clone(), move |prompt| {
            let captured = Arc::clone(&captured);
            Box::pin(async move {
                *captured.lock().unwrap() = Some(prompt.clone());
                prompt
            })
        })
        .await
        .unwrap();
    assert_eq!(result, passed_prompt);

    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors
            .iter()
            .all(|error| error.source == "middleware:mw:system_prompt")
    );
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("prompt boom"))
    );
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("missing `sections`"))
    );
}

#[tokio::test]
async fn unnamed_middleware_reports_point_and_uses_runtime_error_phase() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_middleware{
  tool_call = function(ev)
    error("anon boom")
  end,
}
"#,
    );
    let set = host.current();
    let middleware = middleware_of(&set);
    let captured = Arc::new(Mutex::new(None));
    let result = middleware
        .tool_call(tool_call("any", json!({})), tool_next(captured))
        .await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(
        text.contains("extension middleware `tool_call` failed:") && text.contains("anon boom"),
        "{text}"
    );
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].source, "middleware:tool_call");
}
