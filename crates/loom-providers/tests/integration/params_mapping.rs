use loom_core::{CancellationToken, Message, ModelParams, ModelRequest, ToolChoice};
use loom_providers::{
    build_anthropic_messages_request, build_openai_chat_request, build_openai_responses_request,
};
use serde_json::{Map, json};

fn request(params: ModelParams) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: Some("system".into()),
        messages: vec![Message::user("hi")],
        tools: vec![],
        params,
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn params_with(choice: ToolChoice) -> ModelParams {
    ModelParams {
        top_p: Some(0.9),
        stop: Some(vec!["END".into(), "STOP".into()]),
        tool_choice: Some(choice),
        ..Default::default()
    }
}

#[test]
fn anthropic_params_map_to_standard_fields_and_tool_choice() {
    let cases = [
        (ToolChoice::Auto, json!({"type": "auto"})),
        (ToolChoice::None, json!({"type": "none"})),
        (ToolChoice::Required, json!({"type": "any"})),
        (
            ToolChoice::Tool {
                name: "read".into(),
            },
            json!({"type": "tool", "name": "read"}),
        ),
    ];
    for (choice, expected) in cases {
        let body = build_anthropic_messages_request(&request(params_with(choice))).unwrap();
        assert_eq!(body["top_p"], 0.9);
        assert_eq!(body["stop_sequences"], json!(["END", "STOP"]));
        assert_eq!(body["tool_choice"], expected);
    }
}

#[test]
fn openai_chat_params_map_to_standard_fields_and_tool_choice() {
    let cases = [
        (ToolChoice::Auto, json!("auto")),
        (ToolChoice::None, json!("none")),
        (ToolChoice::Required, json!("required")),
        (
            ToolChoice::Tool {
                name: "read".into(),
            },
            json!({"type": "function", "function": {"name": "read"}}),
        ),
    ];
    for (choice, expected) in cases {
        let body = build_openai_chat_request(&request(params_with(choice))).unwrap();
        assert_eq!(body["top_p"], 0.9);
        assert_eq!(body["stop"], json!(["END", "STOP"]));
        assert_eq!(body["tool_choice"], expected);
    }
}

#[test]
fn responses_params_map_top_p_tool_choice_and_ignore_stop() {
    let cases = [
        (ToolChoice::Auto, json!("auto")),
        (ToolChoice::None, json!("none")),
        (ToolChoice::Required, json!("required")),
        (
            ToolChoice::Tool {
                name: "read".into(),
            },
            json!({"type": "function", "name": "read"}),
        ),
    ];
    for (choice, expected) in cases {
        let body = build_openai_responses_request(&request(params_with(choice))).unwrap();
        assert_eq!(body["top_p"], 0.9);
        assert!(
            body.get("stop").is_none(),
            "Responses API has no stop field: {body}"
        );
        assert_eq!(body["tool_choice"], expected);
    }
}

#[test]
fn extra_fields_are_merged_last_and_override_standard_fields() {
    let mut extra = Map::new();
    extra.insert("temperature".into(), json!(0.75));
    extra.insert("top_p".into(), json!(0.1));
    extra.insert("custom_option".into(), json!({"nested": true}));
    let params = ModelParams {
        max_tokens: Some(128),
        temperature: Some(0.2),
        top_p: Some(0.9),
        stop: Some(vec!["END".into()]),
        tool_choice: Some(ToolChoice::Auto),
        extra: Some(extra),
        ..Default::default()
    };

    let anthropic = build_anthropic_messages_request(&request(params.clone())).unwrap();
    let openai = build_openai_chat_request(&request(params.clone())).unwrap();
    let responses = build_openai_responses_request(&request(params)).unwrap();

    for body in [&anthropic, &openai, &responses] {
        assert_eq!(body["temperature"], 0.75);
        assert_eq!(body["top_p"], 0.1);
        assert_eq!(body["custom_option"], json!({"nested": true}));
    }
    assert_eq!(anthropic["stop_sequences"], json!(["END"]));
    assert_eq!(openai["stop"], json!(["END"]));
    assert!(responses.get("stop_sequences").is_none());

    let mut override_model = Map::new();
    override_model.insert("model".into(), json!("overridden"));
    let params = ModelParams {
        extra: Some(override_model),
        ..Default::default()
    };
    for body in [
        build_anthropic_messages_request(&request(params.clone())).unwrap(),
        build_openai_chat_request(&request(params.clone())).unwrap(),
        build_openai_responses_request(&request(params)).unwrap(),
    ] {
        assert_eq!(body["model"], "overridden");
    }
}
