use std::sync::Arc;

use loom_coding_agent::config::{Config, resolved_thinking};
use loom_coding_agent::repl::{CommandAction, handle_command};
use loom_coding_agent::session::CodingSession;
use loom_core::{CancellationToken, ErrorKind, Message, ModelEvent, ThinkingConfig, Usage};
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

fn test_config() -> Config {
    Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    }
}

fn priced_config() -> Config {
    Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        ..Config::default()
    }
}

fn assistant_message(text: &str, usage: Option<Usage>) -> Message {
    let mut message = Message::assistant_text(text);
    message.usage = usage;
    message
}

fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(assistant_message(text, None))]
}

fn usage_response(text: &str, usage: Usage) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(assistant_message(text, Some(usage)))]
}

fn sample_usage() -> Usage {
    Usage {
        input_tokens: 1000,
        output_tokens: 100,
        cache_read_input_tokens: Some(500),
        cache_creation_input_tokens: Some(200),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    }
}

async fn run_turn(session: &mut CodingSession, text: &str) {
    let mut events = Vec::new();
    session
        .run_turn(text, CancellationToken::new(), &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();
}

fn output_of(action: CommandAction) -> String {
    match action {
        CommandAction::Output(text) => text,
        other => panic!("expected output action, got {other:?}"),
    }
}

#[test]
fn config_parses_and_merges_thinking_and_prompt_cache() {
    let config: Config = toml::from_str(
        r#"
thinking = "high"
prompt_cache = true
"#,
    )
    .unwrap();
    assert_eq!(config.thinking.as_deref(), Some("high"));
    assert_eq!(config.prompt_cache, Some(true));

    let dir = tempdir().unwrap();
    let user = dir.path().join("user.toml");
    let project = dir.path().join("project.toml");
    std::fs::write(&user, "thinking = \"low\"\nprompt_cache = false\n").unwrap();
    std::fs::write(&project, "thinking = \"medium\"\n").unwrap();
    let merged = Config::load_paths(Some(&project), Some(&user)).unwrap();
    assert_eq!(merged.thinking.as_deref(), Some("medium"));
    assert_eq!(merged.prompt_cache, Some(false));

    let fallback = Config::default();
    assert!(resolved_thinking(&fallback).unwrap().is_none());
}

#[test]
fn resolved_thinking_overrides_params_and_clamps_budget() {
    let mut config = test_config();
    config.thinking = Some("high".to_string());
    assert_eq!(
        resolved_thinking(&config).unwrap(),
        Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(8192),
        })
    );

    config.params.max_tokens = Some(1024);
    assert_eq!(
        resolved_thinking(&config).unwrap(),
        Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(1023),
        })
    );

    config.params.max_tokens = Some(1);
    assert_eq!(
        resolved_thinking(&config).unwrap(),
        Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(1),
        })
    );

    config.thinking = Some("off".to_string());
    assert_eq!(
        resolved_thinking(&config).unwrap(),
        Some(ThinkingConfig {
            enabled: false,
            budget_tokens: None,
        })
    );

    // Without a configured level, params.thinking is preserved.
    let mut fallback = test_config();
    fallback.params.thinking = Some(ThinkingConfig {
        enabled: true,
        budget_tokens: Some(512),
    });
    assert_eq!(
        resolved_thinking(&fallback).unwrap(),
        Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(512),
        })
    );
}

#[test]
fn invalid_thinking_level_fails_session_construction() {
    let dir = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut config = test_config();
    config.thinking = Some("extreme".to_string());
    let error = match CodingSession::builder(dir.path())
        .config(config)
        .provider(provider)
        .build()
    {
        Ok(_) => panic!("expected invalid thinking level to fail"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::Config);
}

#[tokio::test]
async fn set_thinking_level_applies_to_next_model_request_and_off_disables() {
    let dir = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_response("one"),
        text_response("two"),
    ]));
    let mut session = CodingSession::builder(dir.path())
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let output = output_of(
        handle_command(&mut session, "/thinking high")
            .await
            .unwrap(),
    );
    assert!(output.contains("high"), "{output}");
    assert_eq!(session.thinking_level(), Some("high"));
    run_turn(&mut session, "hello").await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].params.thinking,
        Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(8192),
        })
    );

    let output = output_of(handle_command(&mut session, "/thinking").await.unwrap());
    assert!(output.contains("high"), "{output}");
    assert!(output.contains("enabled"), "{output}");

    handle_command(&mut session, "/thinking off").await.unwrap();
    run_turn(&mut session, "bye").await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].params.thinking.as_ref().map(|t| t.enabled),
        Some(false)
    );
}

#[tokio::test]
async fn thinking_level_clamps_to_max_tokens_and_prints_when_unset() {
    let dir = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![text_response("ok")]));
    let mut config = test_config();
    config.params.max_tokens = Some(2048);
    let mut session = CodingSession::builder(dir.path())
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    let output = output_of(handle_command(&mut session, "/thinking").await.unwrap());
    assert!(output.contains("unset"), "{output}");
    assert!(output.contains("disabled"), "{output}");

    handle_command(&mut session, "/thinking high")
        .await
        .unwrap();
    run_turn(&mut session, "hello").await;
    let requests = provider.requests();
    assert_eq!(
        requests[0].params.thinking,
        Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(2047),
        })
    );

    let invalid = handle_command(&mut session, "/thinking bogus")
        .await
        .unwrap_err();
    assert_eq!(invalid.kind, ErrorKind::Config);
    assert_eq!(session.thinking_level(), Some("high"));
}

#[tokio::test]
async fn cost_report_prices_known_models_and_sums_cache_tokens() {
    let dir = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        usage_response("first", sample_usage()),
        usage_response("second", sample_usage()),
    ]));
    let mut session = CodingSession::builder(dir.path())
        .config(priced_config())
        .provider(provider)
        .build()
        .unwrap();
    run_turn(&mut session, "one").await;
    run_turn(&mut session, "two").await;

    let report = session.cost_report().unwrap();
    assert!(report.priced);
    assert_eq!(report.models.len(), 1);
    let model = &report.models[0];
    assert_eq!(model.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(model.input_tokens, 2000);
    assert_eq!(model.output_tokens, 200);
    assert_eq!(model.cache_read_input_tokens, 1000);
    assert_eq!(model.cache_creation_input_tokens, 400);
    let cost = model.cost_usd.expect("priced model");
    assert!((cost - 0.0108).abs() < 1e-9, "unexpected cost {cost}");
    assert!((report.total_usd - 0.0108).abs() < 1e-9);

    let rendered = output_of(handle_command(&mut session, "/cost").await.unwrap());
    assert!(rendered.contains("claude-sonnet-4-5"), "{rendered}");
    assert!(rendered.contains("input=2000"), "{rendered}");
    assert!(rendered.contains("output=200"), "{rendered}");
    assert!(rendered.contains("cache_read=1000"), "{rendered}");
    assert!(rendered.contains("cache_write=400"), "{rendered}");
    assert!(rendered.contains("$0.010800"), "{rendered}");
    assert!(rendered.contains("total: $0.010800"), "{rendered}");
}

#[tokio::test]
async fn cost_report_marks_unknown_models_unpriced() {
    let dir = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![usage_response(
        "hello",
        sample_usage(),
    )]));
    let mut session = CodingSession::builder(dir.path())
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    run_turn(&mut session, "one").await;

    let report = session.cost_report().unwrap();
    assert!(!report.priced);
    assert_eq!(report.total_usd, 0.0);
    assert_eq!(report.models.len(), 1);
    let model = &report.models[0];
    assert_eq!(model.model.as_deref(), Some("test-model"));
    assert_eq!(model.input_tokens, 1000);
    assert!(model.cost_usd.is_none());

    let rendered = output_of(handle_command(&mut session, "/cost").await.unwrap());
    assert!(rendered.contains("unpriced"), "{rendered}");
    assert!(rendered.contains("input=1000"), "{rendered}");
    assert!(rendered.contains("total: unpriced"), "{rendered}");
}

#[tokio::test]
async fn cost_command_without_usage_reports_no_usage() {
    let dir = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(dir.path())
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    let rendered = output_of(handle_command(&mut session, "/cost").await.unwrap());
    assert_eq!(rendered, "no usage recorded");

    let report = session.cost_report().unwrap();
    assert!(report.models.is_empty());
    assert!(!report.priced);
    assert_eq!(report.total_usd, 0.0);
}

#[test]
fn usage_help_lists_thinking_and_cost() {
    let help = loom_coding_agent::repl::usage();
    assert!(help.contains("/thinking"), "{help}");
    assert!(help.contains("/cost"), "{help}");
}
