use loom_testing::ScriptedProvider;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ContextItem, ContextTrust,
    ErrorKind, ExecutionMode, LoomError, MediaKind, Message, MessageDelta, MessageProvenance,
    ModelEvent, ModelParams, ModelProvider, ModelRequest, Role, StopReason, Tool, ToolChoice,
    ToolContext, ToolDefinition, ToolResult, Usage, parse_tool_args, schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

fn assert_roundtrip<T>(value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let json = serde_json::to_value(value).unwrap();
    let back: T = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(&back, value, "roundtrip failed for {json}");
}

#[test]
fn message_serde_roundtrip_and_tags() {
    let msg = Message {
        role: Role::Assistant,
        provider: None,
        model: None,
        provenance: None,
        content: vec![
            ContentBlock::text("hello"),
            ContentBlock::thinking("hmm"),
            ContentBlock::tool_call("call_1", "read", json!({"path": "a.txt"})),
            ContentBlock::tool_result(
                "call_1",
                Some("read".into()),
                vec![ContentBlock::text("contents")],
                false,
            ),
            ContentBlock::image("image/png", "abc"),
        ],
        stop_reason: Some(StopReason::ToolUse),
        usage: Some(Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_input_tokens: Some(3),
            cache_creation_input_tokens: None,
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            budget_units: Some(12.5),
            reasoning_tokens: Some(4),
        }),
    };
    assert_roundtrip(&msg);

    let value = serde_json::to_value(&msg).unwrap();
    assert_eq!(value["role"], "assistant");
    assert_eq!(value["content"][0]["type"], "text");
    assert_eq!(value["content"][1]["type"], "thinking");
    assert_eq!(value["content"][2]["type"], "tool_call");
    assert_eq!(value["content"][3]["type"], "tool_result");
    assert_eq!(value["content"][4]["type"], "media");
    assert_eq!(value["content"][4]["kind"], "image");
    assert_eq!(value["content"][4]["media_type"], "image/png");
    assert_eq!(value["content"][4]["source"]["type"], "base64");
    assert_eq!(value["content"][4]["source"]["data"], "abc");
    assert_eq!(value["stop_reason"], "tool_use");
    assert_eq!(value["usage"]["input_tokens"], 10);
    assert_eq!(value["usage"]["budget_units"], 12.5);

    // Additive budget_units/reasoning_tokens: absent stays None and serializes omitted.
    let usage_without_units = Usage {
        input_tokens: 1,
        output_tokens: 2,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    let value = serde_json::to_value(usage_without_units).unwrap();
    assert!(value.get("budget_units").is_none(), "{value}");
    assert!(value.get("reasoning_tokens").is_none(), "{value}");
    let back: Usage = serde_json::from_str(r#"{"input_tokens":1,"output_tokens":2}"#).unwrap();
    assert_eq!(back, usage_without_units);
    let with_units: Usage =
        serde_json::from_str(r#"{"input_tokens":1,"output_tokens":2,"budget_units":3.25}"#)
            .unwrap();
    assert_eq!(with_units.budget_units, Some(3.25));
    assert_roundtrip(&with_units);

    // Optional signature is skipped when absent and roundtrips when present.
    let block = ContentBlock::Thinking {
        thinking: "t".into(),
        signature: Some("sig".into()),
    };
    assert_roundtrip(&block);
    let v = serde_json::to_value(ContentBlock::thinking("t")).unwrap();
    assert!(v.get("signature").is_none());

    // Helpers.
    assert_eq!(Message::system("s").role, Role::System);
    assert_eq!(Message::user("u").role, Role::User);
    assert_eq!(Message::assistant_text("a").role, Role::Assistant);
    assert_eq!(Message::tool_results(vec![]).role, Role::Tool);
    let tr = ToolResult::text("ok");
    assert!(!tr.is_error);
    let tr = ToolResult::error("bad");
    assert!(tr.is_error);
    assert_roundtrip(&tr);
}

#[test]
fn model_event_serde_roundtrip_and_tags() {
    let message = Message::assistant_text("hi");
    let events = vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "hi".into(),
        },
        ModelEvent::ThinkingDelta {
            index: 1,
            delta: "hmm".into(),
        },
        ModelEvent::SignatureDelta {
            index: 1,
            delta: "sig".into(),
        },
        ModelEvent::ToolCallStart {
            index: 0,
            id: "c1".into(),
            name: "read".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 0,
            delta: "{\"a\":1}".into(),
        },
        ModelEvent::BlockEnd { index: 0 },
        ModelEvent::Message(message.clone()),
        ModelEvent::Error(LoomError::provider("boom")),
    ];
    for event in &events {
        assert_roundtrip(event);
    }

    let v = serde_json::to_value(&events[0]).unwrap();
    assert_eq!(v["type"], "text_delta");
    assert_eq!(v["delta"], "hi");
    assert_eq!(v["index"], 0);
    let v = serde_json::to_value(&events[2]).unwrap();
    assert_eq!(v["type"], "signature_delta");
    assert_eq!(v["index"], 1);
    let v = serde_json::to_value(&events[6]).unwrap();
    assert_eq!(v["type"], "message");
    assert_eq!(v["role"], "assistant");
    let v = serde_json::to_value(&events[7]).unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["kind"], "upstream");
    assert_eq!(v["error"]["message"], "boom");
    assert_eq!(v["error"]["retryable"], true);

    assert_eq!(
        events[0].to_delta(),
        Some(MessageDelta::TextDelta {
            index: 0,
            delta: "hi".into()
        })
    );
    assert_eq!(events[6].to_delta(), None);
    assert_eq!(events[7].to_delta(), None);
}

#[test]
fn agent_event_serde_roundtrip_and_tags() {
    let message = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::text("done")],
        stop_reason: Some(StopReason::EndTurn),
        usage: None,
        provider: None,
        model: None,
        provenance: None,
    };
    let events = vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 1 },
        AgentEvent::MessageStart {
            message: message.clone(),
        },
        AgentEvent::MessageUpdate {
            delta: MessageDelta::TextDelta {
                index: 0,
                delta: "do".into(),
            },
        },
        AgentEvent::MessageEnd {
            message: message.clone(),
        },
        AgentEvent::ToolExecutionStart {
            tool_call_id: "c1".into(),
            tool_name: "read".into(),
            arguments: json!({"path": "a"}),
        },
        AgentEvent::ToolExecutionUpdate {
            tool_call_id: "c1".into(),
            tool_name: "read".into(),
            update: json!({"line": 2}),
        },
        AgentEvent::ToolExecutionEnd {
            tool_call_id: "c1".into(),
            tool_name: "read".into(),
            result: ToolResult::text("ok"),
            is_error: false,
        },
        AgentEvent::TurnEnd { turn: 1 },
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
        AgentEvent::Error {
            error: LoomError::provider("bad"),
        },
        AgentEvent::Custom(json!({"x": 1})),
    ];
    for event in &events {
        assert_roundtrip(event);
    }

    let v = serde_json::to_value(AgentEvent::MessageEnd {
        message: message.clone(),
    })
    .unwrap();
    assert_eq!(v["type"], "message_end");
    assert_eq!(v["message"]["role"], "assistant");
    let v = serde_json::to_value(AgentEvent::AgentEnd {
        reason: AgentEndReason::Cancelled,
    })
    .unwrap();
    assert_eq!(v["type"], "agent_end");
    assert_eq!(v["reason"], "cancelled");
    let v = serde_json::to_value(AgentEvent::Error {
        error: LoomError::tool("oops"),
    })
    .unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["kind"], "tool_error");
    assert_eq!(v["error"]["message"], "oops");
    let v = serde_json::to_value(AgentEvent::Custom(json!({"x": 1}))).unwrap();
    assert_eq!(v, json!({"type": "custom", "value": {"x": 1}}));
    let v = serde_json::to_value(AgentEvent::Custom(Value::Null)).unwrap();
    assert_eq!(v, json!({"type": "custom", "value": null}));

    // LoomError constructors.
    let err = LoomError::session("s");
    assert_eq!(err.kind, ErrorKind::Session);
    assert_eq!(err.message, "s");
    assert!(!err.retryable);
    let err = LoomError::config("c");
    assert_eq!(err.kind, ErrorKind::Config);
    assert_eq!(err.message, "c");
    let err = LoomError::cancel();
    assert_eq!(err.kind, ErrorKind::Cancelled);
    assert_eq!(err.to_string(), "cancelled");
    assert!(!err.retryable);
}

#[test]
fn cancellation_basics() {
    let token = CancellationToken::new();
    assert!(!token.is_cancelled());
    token.cancel();
    assert!(token.is_cancelled());
    assert_eq!(block_on(token.cancelled()), ());
}

#[test]
fn cancellation_wakes_pending_future() {
    let token = CancellationToken::new();
    let cancel_from_other = token.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        cancel_from_other.cancel();
    });
    block_on(token.cancelled());
    handle.join().unwrap();
    assert!(token.is_cancelled());
}

#[test]
fn cancellation_child_tokens() {
    let parent = CancellationToken::new();
    let child = parent.child_token();
    assert!(!child.is_cancelled());

    // Cancelling child does not affect parent.
    child.cancel();
    assert!(child.is_cancelled());
    assert!(!parent.is_cancelled());

    // Cancelling parent cancels remaining children.
    let child2 = parent.child_token();
    parent.cancel();
    assert!(parent.is_cancelled());
    assert!(child2.is_cancelled());

    // Child created after parent cancellation is already cancelled.
    let child3 = parent.child_token();
    assert!(child3.is_cancelled());
}

#[derive(Debug, JsonSchema, Deserialize)]
struct Args {
    /// Path to read.
    path: String,
    #[serde(default)]
    limit: Option<u32>,
}

#[test]
fn schema_for_and_parse_tool_args() {
    let schema = schema_for::<Args>();
    assert_eq!(schema["type"], "object");
    let props = schema["properties"].as_object().unwrap();
    assert!(props.contains_key("path"));
    assert!(props.contains_key("limit"));

    let parsed: Args = parse_tool_args(json!({"path": "a.txt"})).unwrap();
    assert_eq!(parsed.path, "a.txt");
    assert!(parsed.limit.is_none());

    let err = parse_tool_args::<Args>(json!({"limit": 3})).unwrap_err();
    assert!(err.is_error);
    assert_eq!(err.error_kind_of(), Some(ErrorKind::InvalidRequest));
    let text = match &err.content[0] {
        ContentBlock::Text { text } => text,
        other => panic!("expected text block, got {other:?}"),
    };
    assert!(text.starts_with("invalid arguments:"), "got: {text}");
}

struct DummyTool;

#[async_trait]
impl Tool for DummyTool {
    fn name(&self) -> &str {
        "dummy"
    }

    fn description(&self) -> &str {
        "A dummy tool"
    }

    fn parameters(&self) -> Value {
        schema_for::<Args>()
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

#[test]
fn tool_spec_defaults() {
    let tool = DummyTool;
    let spec = tool.spec();
    assert_eq!(spec.name, "dummy");
    assert_eq!(spec.description, "A dummy tool");
    assert_eq!(spec.parameters["type"], "object");
    assert_eq!(spec.timeout, None);
    assert_eq!(spec.execution_mode, ExecutionMode::Parallel);
    assert_eq!(ExecutionMode::default(), ExecutionMode::Parallel);
    let def = ToolDefinition::from(&spec);
    assert_eq!(def.name, "dummy");
    assert_eq!(def.parameters, spec.parameters);
}

#[test]
fn scripted_provider_contract() {
    let provider = ScriptedProvider::new(vec![vec![ModelEvent::Message(Message::assistant_text(
        "hi",
    ))]]);
    assert_eq!(provider.name(), "scripted");
    assert_eq!(provider.remaining_responses(), 1);

    let request = ModelRequest {
        model: "test-model".into(),
        system: None,
        messages: vec![Message::user("hello")],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(provider);
    let events: Vec<ModelEvent> = block_on(async {
        use futures::StreamExt;
        provider.stream(request).collect().await
    });
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], ModelEvent::Message(_)));

    let request = ModelRequest {
        model: "test-model".into(),
        system: None,
        messages: vec![],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let events: Vec<ModelEvent> = block_on(async {
        use futures::StreamExt;
        provider.stream(request).collect().await
    });
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        ModelEvent::Error(err)
            if err.kind == ErrorKind::Upstream && err.message == "no scripted response"
    ));
    let _ = MediaKind::Image;
}

#[test]
fn message_source_metadata_roundtrip_and_legacy_omission() {
    let sourced = Message::assistant_text("hello").with_source("anthropic", "claude-sonnet-4-5");
    assert_eq!(sourced.source(), Some(("anthropic", "claude-sonnet-4-5")));
    assert_roundtrip(&sourced);
    let value = serde_json::to_value(&sourced).unwrap();
    assert_eq!(value["provider"], "anthropic");
    assert_eq!(value["model"], "claude-sonnet-4-5");

    let legacy = Message::assistant_text("hello");
    assert_eq!(legacy.source(), None);
    let value = serde_json::to_value(&legacy).unwrap();
    assert!(value.get("provider").is_none());
    assert!(value.get("model").is_none());
    let back: Message = serde_json::from_str(r#"{"role":"assistant","content":[]}"#).unwrap();
    assert_eq!(back.provider, None);
    assert_eq!(back.model, None);
}

#[test]
fn message_provenance_serde_contract() {
    let legacy = Message::user("legacy");
    assert_eq!(legacy.provenance, None);
    assert_eq!(legacy.provenance_source(), None);
    let value = serde_json::to_value(&legacy).unwrap();
    assert!(value.get("provenance").is_none(), "{value}");

    // Legacy messages without provenance deserialize unchanged.
    let decoded: Message =
        serde_json::from_str(r#"{"role":"user","content":[{"type":"text","text":"legacy"}]}"#)
            .unwrap();
    assert_eq!(decoded, legacy);
    assert_eq!(decoded.provenance, None);

    let provenance = MessageProvenance {
        source: "extension:loom-goal".into(),
        trust: ContextTrust::Untrusted,
        kind: "objective".into(),
    };
    let sourced = Message::user("goal objective").with_provenance(provenance.clone());
    assert_eq!(sourced.provenance_source(), Some("extension:loom-goal"));
    assert_roundtrip(&sourced);
    let value = serde_json::to_value(&sourced).unwrap();
    assert_eq!(
        value["provenance"],
        json!({
            "source": "extension:loom-goal",
            "trust": "untrusted",
            "kind": "objective",
        })
    );

    assert_eq!(
        serde_json::to_value(ContextTrust::Trusted).unwrap(),
        json!("trusted")
    );
    assert_eq!(
        serde_json::to_value(ContextTrust::Untrusted).unwrap(),
        json!("untrusted")
    );
    assert_roundtrip(&provenance);
    let default_item = ContextItem::new(
        vec![ContentBlock::text("goal objective")],
        provenance.clone(),
    );
    assert_eq!(default_item.priority, ContextItem::PRIORITY_DEFAULT);
    assert_eq!(default_item.dedupe_key, None);
    assert_eq!(default_item.estimated_tokens, None);
    assert_roundtrip(&default_item);

    let full_item = ContextItem::new(vec![ContentBlock::text("goal objective")], provenance)
        .with_priority(ContextItem::PRIORITY_GOAL)
        .with_dedupe_key("goal:active")
        .with_estimated_tokens(42);
    assert_roundtrip(&full_item);

    // Legacy JSON without S3 budget metadata deserializes with defaults.
    let legacy_json = json!({
        "content": [{"type": "text", "text": "legacy"}],
        "provenance": {
            "source": "extension:goal",
            "trust": "untrusted",
            "kind": "goal_objective"
        }
    });
    let decoded: ContextItem = serde_json::from_value(legacy_json).unwrap();
    assert_eq!(decoded.priority, ContextItem::PRIORITY_DEFAULT);
    assert_eq!(decoded.dedupe_key, None);
    assert_eq!(decoded.estimated_tokens, None);
}

#[test]
fn model_params_extended_fields_roundtrip() {
    let mut extra = serde_json::Map::new();
    extra.insert("custom".into(), json!({"flag": true}));
    let params = ModelParams {
        top_p: Some(0.9),
        stop: Some(vec!["STOP".into()]),
        tool_choice: Some(ToolChoice::Tool {
            name: "read".into(),
        }),
        extra: Some(extra),
        ..Default::default()
    };
    assert_roundtrip(&params);
    let value = serde_json::to_value(&params).unwrap();
    assert_eq!(
        value["tool_choice"],
        json!({"type": "tool", "name": "read"})
    );

    let defaults = serde_json::to_value(ModelParams::default()).unwrap();
    for key in ["top_p", "stop", "tool_choice", "extra"] {
        assert!(
            defaults.get(key).is_none(),
            "unexpected {key} in {defaults}"
        );
    }
    for choice in [
        ToolChoice::Auto,
        ToolChoice::None,
        ToolChoice::Required,
        ToolChoice::Tool { name: "x".into() },
    ] {
        assert_roundtrip(&choice);
    }
}
