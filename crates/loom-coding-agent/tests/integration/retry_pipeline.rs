use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride, RetrySettings};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ErrorKind, LoomError, Message, ModelEvent,
    RetryOutcome,
};
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

fn test_config(retry: RetrySettings) -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        retry,
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn retry_settings(max_retries: u32) -> RetrySettings {
    RetrySettings {
        max_retries: Some(max_retries),
        initial_backoff_ms: Some(0),
        max_backoff_ms: Some(0),
        jitter: Some(false),
    }
}

fn rate_limit_error() -> LoomError {
    LoomError::new(ErrorKind::RateLimit, "rate limited")
        .with_retryable(true)
        .with_retry_after_ms(0)
}

fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

async fn run_turn(session: &mut CodingSession, input: &str) -> (AgentEndReason, Vec<AgentEvent>) {
    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let reason = session
        .run_turn(input, cancel, &mut |event| events.push(event.clone()))
        .await
        .unwrap();
    (reason, events)
}

#[tokio::test]
async fn configured_retry_recovers_from_retryable_model_error() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(rate_limit_error())],
        text_response("retried answer"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config(retry_settings(2)))
        .provider(provider.clone())
        .build()
        .unwrap();

    let (reason, events) = run_turn(&mut session, "hello").await;
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 2);

    let retry_start = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::RetryStart {
                attempt,
                delay_ms,
                reason,
            } => Some((*attempt, *delay_ms, reason.kind)),
            _ => None,
        })
        .expect("RetryStart event");
    assert_eq!(retry_start, (1, 0, ErrorKind::RateLimit));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Succeeded
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error { .. })),
        "successful retry must not surface an error"
    );
    assert_eq!(
        session.project().unwrap().last().unwrap(),
        &Message::assistant_text("retried answer")
    );
}

#[tokio::test]
async fn retries_are_bounded_and_exhaustion_reports_error() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(rate_limit_error())],
        vec![ModelEvent::Error(rate_limit_error())],
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config(retry_settings(1)))
        .provider(provider.clone())
        .build()
        .unwrap();

    let (reason, events) = run_turn(&mut session, "hello").await;
    assert_eq!(reason, AgentEndReason::Error);
    assert_eq!(
        provider.requests().len(),
        2,
        "one initial call plus one retry"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::RetryStart { attempt: 1, .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Exhausted
        }
    )));
    let error = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::Error { error } => Some(error.clone()),
            _ => None,
        })
        .expect("error event");
    assert_eq!(error.kind, ErrorKind::RateLimit);
}

#[tokio::test]
async fn zero_max_retries_disables_retry() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        rate_limit_error(),
    )]]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config(retry_settings(0)))
        .provider(provider.clone())
        .build()
        .unwrap();

    let (reason, events) = run_turn(&mut session, "hello").await;
    assert_eq!(reason, AgentEndReason::Error);
    assert_eq!(provider.requests().len(), 1);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::RetryStart { .. }))
    );
}

#[tokio::test]
async fn non_retryable_error_is_not_retried() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let auth_error = LoomError::new(ErrorKind::Auth, "bad key").with_retryable(false);
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(auth_error)],
        text_response("must not be used"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config(retry_settings(3)))
        .provider(provider.clone())
        .build()
        .unwrap();

    let (reason, events) = run_turn(&mut session, "hello").await;
    assert_eq!(reason, AgentEndReason::Error);
    assert_eq!(provider.requests().len(), 1);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::RetryStart { .. }))
    );
}
