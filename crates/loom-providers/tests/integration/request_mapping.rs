use loom_core::{
    CancellationToken, ContentBlock, Message, ModelParams, ModelRequest, Role, ThinkingConfig,
    ToolDefinition,
};
use loom_providers::{build_anthropic_messages_request, build_openai_chat_request};
use serde_json::json;

fn request(
    messages: Vec<Message>,
    tools: Vec<ToolDefinition>,
    params: ModelParams,
) -> ModelRequest {
    request_with_system(None, messages, tools, params)
}

fn request_with_system(
    system: Option<&str>,
    messages: Vec<Message>,
    tools: Vec<ToolDefinition>,
    params: ModelParams,
) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: system.map(str::to_string),
        messages,
        tools,
        params,
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

#[test]
fn anthropic_request_mapping_full() {
    let messages = vec![
        Message::system("system one"),
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::System,
            content: vec![ContentBlock::text("system two")],
            stop_reason: None,
            usage: None,
        },
        Message::user("hello"),
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "unsigned".into(),
                    signature: None,
                },
                ContentBlock::Thinking {
                    thinking: "signed thought".into(),
                    signature: Some("sig_123".into()),
                },
                ContentBlock::text("answer"),
                ContentBlock::tool_call("call_1", "read", json!({"path": "a.txt"})),
            ],
            stop_reason: None,
            usage: None,
        },
        Message::tool_results(vec![
            ContentBlock::ToolResult {
                tool_call_id: "call_1".into(),
                tool_name: Some("read".into()),
                content: vec![ContentBlock::text("file contents")],
                is_error: false,
                synthetic: false,
                failure: None,
            },
            ContentBlock::ToolResult {
                tool_call_id: "call_2".into(),
                tool_name: Some("write".into()),
                content: vec![
                    ContentBlock::text("denied "),
                    ContentBlock::Text {
                        text: "by policy".into(),
                    },
                ],
                is_error: true,
                synthetic: false,
                failure: None,
            },
        ]),
        Message::user("steered follow-up"),
    ];
    let tools = vec![ToolDefinition {
        name: "read".into(),
        description: "Read a file".into(),
        parameters: json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
    }];
    let params = ModelParams {
        max_tokens: None,
        temperature: Some(0.5),
        thinking: Some(ThinkingConfig {
            enabled: true,
            budget_tokens: None,
        }),
        response_schema: None,
        ..Default::default()
    };
    let req = request_with_system(Some("system one\n\nsystem two"), messages, tools, params);
    let body = build_anthropic_messages_request(&req).unwrap();

    assert_eq!(body["model"], "test-model");
    assert_eq!(body["max_tokens"], 4096);
    assert_eq!(body["stream"], true);
    // Extended thinking is incompatible with temperature; it must be omitted.
    assert!(body.get("temperature").is_none());
    assert_eq!(
        body["thinking"],
        json!({"type": "enabled", "budget_tokens": 1024})
    );
    assert_eq!(body["system"], "system one\n\nsystem two");

    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(
        messages[0]["content"],
        json!([{"type": "text", "text": "hello"}])
    );

    assert_eq!(messages[1]["role"], "assistant");
    let assistant_content = messages[1]["content"].as_array().unwrap();
    assert_eq!(assistant_content.len(), 3);
    assert_eq!(
        assistant_content[0],
        json!({"type": "thinking", "thinking": "signed thought", "signature": "sig_123"})
    );
    assert_eq!(
        assistant_content[1],
        json!({"type": "text", "text": "answer"})
    );
    assert_eq!(
        assistant_content[2],
        json!({
            "type": "tool_use",
            "id": "call_1",
            "name": "read",
            "input": {"path": "a.txt"}
        })
    );

    // Tool results and the following user text merged into one user message.
    assert_eq!(messages[2]["role"], "user");
    let merged = messages[2]["content"].as_array().unwrap();
    assert_eq!(merged.len(), 3);
    assert_eq!(
        merged[0],
        json!({
            "type": "tool_result",
            "tool_use_id": "call_1",
            "content": [{"type": "text", "text": "file contents"}]
        })
    );
    assert!(merged[0].get("is_error").is_none());
    assert_eq!(
        merged[1],
        json!({
            "type": "tool_result",
            "tool_use_id": "call_2",
            "content": [
                {"type": "text", "text": "denied "},
                {"type": "text", "text": "by policy"}
            ],
            "is_error": true
        })
    );
    assert_eq!(
        merged[2],
        json!({"type": "text", "text": "steered follow-up"})
    );

    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "read");
    assert_eq!(tools[0]["description"], "Read a file");
    assert_eq!(tools[0]["input_schema"]["type"], "object");
    assert_eq!(tools[0]["input_schema"]["required"], json!(["path"]));
}

#[test]
fn anthropic_images_params_and_empty_message_dropping() {
    let messages = vec![
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::User,
            content: vec![
                ContentBlock::text("see image"),
                ContentBlock::image("image/png", "YWJj"),
            ],
            stop_reason: None,
            usage: None,
        },
        // Maps to empty because unsigned thinking is skipped and no other blocks survive.
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![ContentBlock::Thinking {
                thinking: "orphan".into(),
                signature: None,
            }],
            stop_reason: None,
            usage: None,
        },
        Message::user("second"),
    ];
    let params = ModelParams {
        max_tokens: Some(1234),
        temperature: None,
        thinking: Some(ThinkingConfig {
            enabled: false,
            budget_tokens: Some(2048),
        }),
        response_schema: None,
        ..Default::default()
    };
    let body = build_anthropic_messages_request(&request(messages, vec![], params)).unwrap();

    assert_eq!(body["max_tokens"], 1234);
    assert!(body.get("temperature").is_none());
    assert!(body.get("thinking").is_none());
    assert!(body.get("system").is_none());
    assert!(body.get("tools").is_none());

    // The empty assistant message was dropped, so the two user messages merge.
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(
        messages[0]["content"],
        json!([
            {"type": "text", "text": "see image"},
            {
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": "YWJj"}
            },
            {"type": "text", "text": "second"}
        ])
    );
}

#[test]
fn anthropic_thinking_budget_override_and_no_system_when_empty() {
    let params = ModelParams {
        max_tokens: None,
        temperature: None,
        thinking: Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(2048),
        }),
        response_schema: None,
        ..Default::default()
    };
    let body =
        build_anthropic_messages_request(&request(vec![Message::user("hi")], vec![], params))
            .unwrap();
    assert_eq!(
        body["thinking"],
        json!({"type": "enabled", "budget_tokens": 2048})
    );

    let body = build_anthropic_messages_request(&request_with_system(
        Some(""),
        vec![Message::system("legacy system"), Message::user("hi")],
        vec![],
        ModelParams::default(),
    ))
    .unwrap();
    assert!(body.get("system").is_none());
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
}

#[test]
fn openai_request_mapping_full() {
    let messages = vec![
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::System,
            content: vec![ContentBlock::text("sys a"), ContentBlock::text("sys b")],
            stop_reason: None,
            usage: None,
        },
        Message::user("plain user text"),
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::User,
            content: vec![
                ContentBlock::text("look"),
                ContentBlock::image("image/jpeg", "ZGF0YQ=="),
            ],
            stop_reason: None,
            usage: None,
        },
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![
                ContentBlock::thinking("internal"),
                ContentBlock::text("calling"),
                ContentBlock::tool_call("call_1", "read", json!({"path": "a.txt"})),
                ContentBlock::tool_call("call_2", "glob", json!({"pattern": "*.rs"})),
            ],
            stop_reason: None,
            usage: None,
        },
        Message::assistant(vec![ContentBlock::tool_call(
            "call_3",
            "write",
            json!({"path": "b.txt", "content": "x"}),
        )]),
        Message::tool_results(vec![
            ContentBlock::ToolResult {
                tool_call_id: "call_1".into(),
                tool_name: Some("read".into()),
                content: vec![ContentBlock::text("contents")],
                is_error: false,
                synthetic: false,
                failure: None,
            },
            ContentBlock::ToolResult {
                tool_call_id: "call_2".into(),
                tool_name: Some("glob".into()),
                content: vec![ContentBlock::text("a.rs"), ContentBlock::text("b.rs")],
                is_error: false,
                synthetic: false,
                failure: None,
            },
        ]),
        // Tool message with no ToolResult blocks is skipped.
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Tool,
            content: vec![ContentBlock::text("ignored")],
            stop_reason: None,
            usage: None,
        },
    ];
    let tools = vec![ToolDefinition {
        name: "read".into(),
        description: "Read a file".into(),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    }];
    let params = ModelParams {
        max_tokens: Some(512),
        temperature: Some(0.2),
        thinking: Some(ThinkingConfig {
            enabled: true,
            budget_tokens: None,
        }),
        response_schema: None,
        ..Default::default()
    };
    let req = request_with_system(Some("canonical system"), messages, tools, params);
    let body = build_openai_chat_request(&req).unwrap();

    assert_eq!(body["model"], "test-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert_eq!(body["max_completion_tokens"], 512);
    assert!(body.get("max_tokens").is_none());
    assert_eq!(body["temperature"], 0.2);

    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 7);

    assert_eq!(
        messages[0],
        json!({"role": "developer", "content": "canonical system"})
    );
    assert_eq!(
        messages[1],
        json!({"role": "user", "content": "plain user text"})
    );
    assert_eq!(
        messages[2],
        json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "look"},
                {
                    "type": "image_url",
                    "image_url": {"url": "data:image/jpeg;base64,ZGF0YQ=="}
                }
            ]
        })
    );

    assert_eq!(messages[3]["role"], "assistant");
    assert_eq!(messages[3]["content"], "calling");
    assert_eq!(
        messages[3]["tool_calls"],
        json!([
            {
                "id": "call_1",
                "type": "function",
                "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}
            },
            {
                "id": "call_2",
                "type": "function",
                "function": {"name": "glob", "arguments": "{\"pattern\":\"*.rs\"}"}
            }
        ])
    );

    assert_eq!(messages[4]["role"], "assistant");
    assert_eq!(messages[4]["content"], json!(null));
    assert_eq!(messages[4]["tool_calls"].as_array().unwrap().len(), 1);

    assert_eq!(
        messages[5],
        json!({"role": "tool", "tool_call_id": "call_1", "content": "contents"})
    );
    assert_eq!(
        messages[6],
        json!({"role": "tool", "tool_call_id": "call_2", "content": "a.rs\nb.rs"})
    );

    let tools = body["tools"].as_array().unwrap();
    assert_eq!(
        tools[0],
        json!({
            "type": "function",
            "function": {
                "name": "read",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}}
                }
            }
        })
    );
}

#[test]
fn openai_request_optional_params_and_plain_user_and_no_tools() {
    let body = build_openai_chat_request(&request(
        vec![Message::user("only text")],
        vec![],
        ModelParams::default(),
    ))
    .unwrap();
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": "only text"}])
    );
    assert!(body.get("max_tokens").is_none());
    assert!(body.get("temperature").is_none());
    assert!(body.get("tools").is_none());
    assert!(body.get("tool_calls").is_none());
}

#[test]
fn anthropic_system_only_from_request_system_and_legacy_system_messages_ignored() {
    let body = build_anthropic_messages_request(&request_with_system(
        Some("canonical system"),
        vec![
            Message::system("legacy one"),
            Message::system("legacy two"),
            Message::user("hello"),
        ],
        vec![],
        ModelParams::default(),
    ))
    .unwrap();
    assert_eq!(body["system"], "canonical system");
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0],
        json!({"role": "user", "content": [{"type": "text", "text": "hello"}]})
    );

    // With no request.system, legacy Role::System entries are dropped entirely.
    let body = build_anthropic_messages_request(&request_with_system(
        None,
        vec![Message::system("legacy only"), Message::user("hello")],
        vec![],
        ModelParams::default(),
    ))
    .unwrap();
    assert!(body.get("system").is_none());
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
}

#[test]
fn anthropic_hint_renders_as_text_and_custom_is_skipped() {
    let messages = vec![
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::User,
            content: vec![
                ContentBlock::text("user text"),
                ContentBlock::hint("user hint"),
                ContentBlock::custom("app-only", json!({"secret": true})),
            ],
            stop_reason: None,
            usage: None,
        },
        Message::assistant(vec![
            ContentBlock::hint("assistant hint"),
            ContentBlock::custom("app-only", json!({"secret": true})),
            ContentBlock::text("assistant text"),
        ]),
        Message::tool_results(vec![ContentBlock::ToolResult {
            tool_call_id: "call_1".into(),
            tool_name: Some("read".into()),
            content: vec![
                ContentBlock::text("text "),
                ContentBlock::hint("hint"),
                ContentBlock::custom("app-only", json!({})),
            ],
            is_error: false,
            synthetic: false,
            failure: None,
        }]),
    ];
    let body = build_anthropic_messages_request(&request(messages, vec![], ModelParams::default()))
        .unwrap();

    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(
        messages[0]["content"],
        json!([
            {"type": "text", "text": "user text"},
            {"type": "text", "text": "user hint"}
        ])
    );
    assert_eq!(
        messages[1]["content"],
        json!([
            {"type": "text", "text": "assistant hint"},
            {"type": "text", "text": "assistant text"}
        ])
    );
    assert_eq!(
        messages[2]["content"],
        json!([{
            "type": "tool_result",
            "tool_use_id": "call_1",
            "content": [
                {"type": "text", "text": "text "},
                {"type": "text", "text": "hint"}
            ]
        }])
    );
}

#[test]
fn openai_system_prepended_legacy_system_ignored_hint_text_and_custom_skipped() {
    let messages = vec![
        Message::system("legacy system"),
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::User,
            content: vec![
                ContentBlock::text("look"),
                ContentBlock::hint("look hint"),
                ContentBlock::custom("app-only", json!({"secret": true})),
                ContentBlock::image("image/png", "YWJj"),
            ],
            stop_reason: None,
            usage: None,
        },
        Message::assistant(vec![
            ContentBlock::hint("assistant hint"),
            ContentBlock::custom("app-only", json!({})),
            ContentBlock::text("assistant text"),
        ]),
        Message::tool_results(vec![ContentBlock::ToolResult {
            tool_call_id: "call_1".into(),
            tool_name: Some("read".into()),
            content: vec![
                ContentBlock::text("text"),
                ContentBlock::hint("hint"),
                ContentBlock::custom("app-only", json!({})),
            ],
            is_error: false,
            synthetic: false,
            failure: None,
        }]),
    ];
    let body = build_openai_chat_request(&request_with_system(
        Some("canonical system"),
        messages,
        vec![],
        ModelParams::default(),
    ))
    .unwrap();

    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(
        messages[0],
        json!({"role": "system", "content": "canonical system"})
    );
    assert_eq!(
        messages[1],
        json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "look"},
                {"type": "text", "text": "look hint"},
                {
                    "type": "image_url",
                    "image_url": {"url": "data:image/png;base64,YWJj"}
                }
            ]
        })
    );
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["content"], "assistant hint\nassistant text");
    assert_eq!(
        messages[3],
        json!({"role": "tool", "tool_call_id": "call_1", "content": "text\nhint"})
    );

    // With no request.system, no system message is emitted even if legacy
    // Role::System messages are present.
    let body = build_openai_chat_request(&request_with_system(
        None,
        vec![Message::system("legacy only"), Message::user("hello")],
        vec![],
        ModelParams::default(),
    ))
    .unwrap();
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": "hello"}])
    );
}

#[test]
fn openai_request_maps_response_schema_to_response_format() {
    let schema = json!({
        "type": "object",
        "properties": {"answer": {"type": "integer"}},
        "required": ["answer"]
    });
    let body = build_openai_chat_request(&request(
        vec![Message::user("hello")],
        vec![],
        ModelParams {
            response_schema: Some(schema.clone()),
            ..ModelParams::default()
        },
    ))
    .unwrap();
    assert_eq!(
        body["response_format"],
        json!({
            "type": "json_schema",
            "json_schema": {"name": "response", "schema": schema}
        })
    );
    assert!(
        body["response_format"]["json_schema"]
            .get("strict")
            .is_none()
    );
}

#[test]
fn openai_request_without_response_schema_has_no_response_format() {
    let body = build_openai_chat_request(&request(
        vec![Message::user("hello")],
        vec![],
        ModelParams::default(),
    ))
    .unwrap();
    assert!(body.get("response_format").is_none());
}

#[test]
fn anthropic_request_ignores_response_schema() {
    let schema = json!({"type": "object", "properties": {"answer": {"type": "integer"}}});
    let base = build_anthropic_messages_request(&request(
        vec![Message::user("hello")],
        vec![],
        ModelParams::default(),
    ))
    .unwrap();
    let with_schema = build_anthropic_messages_request(&request(
        vec![Message::user("hello")],
        vec![],
        ModelParams {
            response_schema: Some(schema),
            ..ModelParams::default()
        },
    ))
    .unwrap();
    assert_eq!(with_schema, base);
    assert!(with_schema.get("response_format").is_none());
    assert!(with_schema.get("text").is_none());
}

#[test]
fn openai_request_replays_thinking_in_its_stream_reasoning_field() {
    let messages = vec![
        Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "step one".into(),
                signature: Some("reasoning_content".into()),
            },
            ContentBlock::text("calling"),
            ContentBlock::tool_call("call_1", "read", json!({"path": "a.txt"})),
        ]),
        Message::tool_results(vec![ContentBlock::ToolResult {
            tool_call_id: "call_1".into(),
            tool_name: Some("read".into()),
            content: vec![ContentBlock::text("ok")],
            is_error: false,
            synthetic: false,
            failure: None,
        }]),
        Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "other provider signature".into(),
                signature: Some("opaque-anthropic-sig".into()),
            },
            ContentBlock::text("plain"),
        ]),
        Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "second thought".into(),
                signature: Some("reasoning_text".into()),
            },
            ContentBlock::text("done"),
        ]),
    ];
    let body =
        build_openai_chat_request(&request(messages, vec![], ModelParams::default())).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[0]["content"], "calling");
    assert_eq!(messages[0]["reasoning_content"], "step one");
    assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
    assert_eq!(messages[1]["role"], "tool");
    assert!(messages[2].get("reasoning_content").is_none());
    assert!(messages[2].get("reasoning_text").is_none());
    assert_eq!(messages[3]["reasoning_text"], "second thought");
}

#[test]
fn openai_request_uses_developer_role_and_max_completion_tokens_for_reasoning() {
    let params = ModelParams {
        max_tokens: Some(512),
        thinking: Some(ThinkingConfig {
            enabled: true,
            budget_tokens: None,
        }),
        ..Default::default()
    };
    let body = build_openai_chat_request(&request_with_system(
        Some("sys"),
        vec![Message::user("hi")],
        vec![],
        params,
    ))
    .unwrap();
    assert_eq!(body["max_completion_tokens"], 512);
    assert!(body.get("max_tokens").is_none());
    assert_eq!(
        body["messages"][0],
        json!({"role": "developer", "content": "sys"})
    );

    let params = ModelParams {
        max_tokens: Some(64),
        ..Default::default()
    };
    let body = build_openai_chat_request(&request_with_system(
        Some("sys"),
        vec![Message::user("hi")],
        vec![],
        params,
    ))
    .unwrap();
    assert_eq!(body["max_completion_tokens"], 64);
    assert!(body.get("max_tokens").is_none());
    assert_eq!(
        body["messages"][0],
        json!({"role": "system", "content": "sys"})
    );
}
