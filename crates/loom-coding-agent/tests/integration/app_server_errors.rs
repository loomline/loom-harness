use loom_testing::ScriptedProvider;
use std::sync::Arc;

use crate::app_server_support::{
    create_session, spawn_server, test_config, text_prompt, text_response, wait_idle,
};
use loom_coding_agent::config::RetrySettings;
use loom_core::{AgentEndReason, ErrorKind, LoomError, ModelEvent, RetryOutcome};
use loom_protocol::SessionEvent;
use serde_json::json;
use tempfile::tempdir;

fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    (dir, ws)
}

#[tokio::test]
async fn retryable_model_error_emits_retry_events_then_content() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.retry = RetrySettings {
        max_retries: Some(2),
        initial_backoff_ms: Some(1),
        max_backoff_ms: Some(1),
        jitter: Some(false),
    };
    let error = LoomError::new(ErrorKind::RateLimit, "rate limited")
        .with_retryable(true)
        .with_details(json!({"http_status": 429}))
        .with_provider_code("rate_limit");
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(error)],
        text_response("recovered"),
    ]));
    let (mut client, _handle) = spawn_server(&ws, config, Some(provider.clone()));
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "hello", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;

    // Retry start precedes retry end and the recovered content.
    let retry_start = events
        .iter()
        .position(|params| matches!(params.event, SessionEvent::RetryStart { .. }))
        .expect("retry_start");
    let retry_end = events
        .iter()
        .position(|params| matches!(params.event, SessionEvent::RetryEnd { .. }))
        .expect("retry_end");
    let message_end = events
        .iter()
        .position(|params| {
            matches!(
                &params.event,
                SessionEvent::MessageEnd { message, .. }
                    if message.role == loom_core::Role::Assistant
            )
        })
        .expect("assistant message_end");
    assert!(retry_start < retry_end && retry_end < message_end);

    match &events[retry_start].event {
        SessionEvent::RetryStart {
            attempt,
            delay_ms,
            reason,
            status_code,
            provider_code,
        } => {
            assert_eq!(*attempt, 1);
            assert!(*delay_ms <= 1000);
            assert_eq!(reason.kind, ErrorKind::RateLimit);
            assert_eq!(*status_code, Some(429));
            assert_eq!(provider_code.as_deref(), Some("rate_limit"));
        }
        other => panic!("expected retry_start, got {other:?}"),
    }
    assert_eq!(
        events[retry_end].event,
        SessionEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Succeeded
        }
    );
    assert!(
        !events
            .iter()
            .any(|params| matches!(params.event, SessionEvent::Error { .. }))
    );
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    );
    assert_eq!(provider.requests().len(), 2);
    let snapshot = wait_idle(&mut client, &session_id).await;
    let messages = snapshot["messages"].as_array().unwrap();
    assert_eq!(
        messages.last().unwrap()["message"]["content"][0]["text"],
        "recovered"
    );
}

#[tokio::test]
async fn non_retryable_auth_error_emits_error_event_and_agent_end_error() {
    let (_dir, ws) = workspace();
    let error =
        LoomError::new(ErrorKind::Auth, "bad api key").with_details(json!({"http_status": 401}));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(error)]]));
    let (mut client, _handle) = spawn_server(&ws, test_config(), Some(provider.clone()));
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "hello", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;
    let error_event = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::Error { error, turn_id } => Some((error.clone(), turn_id.clone())),
            _ => None,
        })
        .expect("error event");
    assert_eq!(error_event.0.kind, ErrorKind::Auth);
    assert_eq!(error_event.0.message, "bad api key");
    assert!(error_event.1.is_some(), "error event should carry turn_id");
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Error
        }
    );
    // Non-retryable errors are not retried.
    assert_eq!(provider.requests().len(), 1);
    let snapshot = wait_idle(&mut client, &session_id).await;
    assert_eq!(snapshot["status"], "idle");
    assert_eq!(snapshot["pending_interactions"], json!([]));
}
