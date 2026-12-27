use loom_providers::{
    DiscoveredModel, ModelDiscoveryConfig, discover_models, models_endpoint_url,
    parse_models_response,
};

#[test]
fn models_endpoint_url_normalizes_trailing_slash_and_v1_suffix() {
    assert_eq!(
        models_endpoint_url("https://api.example.com"),
        "https://api.example.com/v1/models"
    );
    assert_eq!(
        models_endpoint_url("https://api.example.com/"),
        "https://api.example.com/v1/models"
    );
    assert_eq!(
        models_endpoint_url("https://api.example.com/v1"),
        "https://api.example.com/v1/models"
    );
    assert_eq!(
        models_endpoint_url("https://api.example.com/v1/"),
        "https://api.example.com/v1/models"
    );
}

#[test]
fn parse_models_response_extracts_openai_and_anthropic_metadata() {
    let body = r#"{
        "data": [
            {
                "id": "claude-custom-1m",
                "display_name": "Claude Custom 1M",
                "context_window": 1000000,
                "max_output_tokens": 64000
            },
            {
                "id": "openai-style",
                "context_length": 131072,
                "max_completion_tokens": 16384
            },
            {
                "id": "anthropic-input-limit",
                "max_input_tokens": 200000
            },
            {
                "id": "   "
            },
            {
                "display_name": "missing-id"
            }
        ]
    }"#;

    let models = parse_models_response(body).expect("valid models payload");
    assert_eq!(
        models,
        vec![
            DiscoveredModel {
                id: "claude-custom-1m".to_string(),
                display_name: Some("Claude Custom 1M".to_string()),
                context_window: Some(1_000_000),
                max_output_tokens: Some(64_000),
            },
            DiscoveredModel {
                id: "openai-style".to_string(),
                display_name: None,
                context_window: Some(131_072),
                max_output_tokens: Some(16_384),
            },
            DiscoveredModel {
                id: "anthropic-input-limit".to_string(),
                display_name: None,
                context_window: Some(200_000),
                max_output_tokens: None,
            },
        ]
    );
}

#[test]
fn parse_models_response_rejects_malformed_payloads() {
    assert!(parse_models_response("not json").is_err());
    assert!(parse_models_response(r#"{"models": []}"#).is_err());
}

#[tokio::test]
async fn discover_models_is_noop_when_disabled() {
    let models = discover_models("http://127.0.0.1:1", None, &ModelDiscoveryConfig::default())
        .await
        .expect("disabled discovery must succeed without network");
    assert!(models.is_empty());
}
