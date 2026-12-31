use crate::app_server_support;
use std::sync::Arc;

use crate::app_server_support::{
    create_session, spawn_server, test_config, text_prompt, text_response, tool_call_response,
    wait_idle,
};
use loom_coding_agent::config::Config;
use loom_coding_agent::session::sessions_dir;
use loom_core::{
    AgentEndReason, ContentBlock, InteractionKind, InteractionResolution, ModelEvent,
    ModelProvider, ModelRequest, ModelStream,
};
use loom_protocol::SessionEvent;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::json;
use tempfile::tempdir;

fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    (dir, ws)
}

fn default_mode_config() -> Config {
    let mut config = test_config();
    config.permission_mode = Some("default".to_string());
    config
}

fn stored_entries(ws: &std::path::Path, session_id: &str) -> Vec<EntryKind> {
    let store = FileSessionStore::new(sessions_dir(ws));
    let session = store.load(session_id).unwrap();
    session
        .entries
        .into_iter()
        .map(|entry| entry.kind)
        .collect()
}

async fn wait_for_interaction(
    client: &mut app_server_support::Client,
) -> loom_core::PendingInteraction {
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. }))
        .await;
    events
        .into_iter()
        .rev()
        .find_map(|params| match params.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction),
            _ => None,
        })
        .expect("interaction_pending")
}

#[tokio::test]
async fn approval_flow_resolves_pending_interaction_and_runs_write() {
    let (_dir, ws) = workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(loom_testing::ScriptedProvider::new(vec![
        tool_call_response(
            "call-write",
            "write",
            json!({"path": "note.txt", "content": "approved content\n"}),
        ),
        text_response("wrote it"),
    ]));
    let (mut client, _handle) = spawn_server(&ws, default_mode_config(), Some(provider));
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "write a note", "follow_up"),
        )
        .await;

    let interaction = wait_for_interaction(&mut client).await;
    let interaction_id = interaction.id.clone();
    let InteractionKind::ToolApproval {
        call_id,
        tool_name,
        arguments,
        ..
    } = &interaction.kind
    else {
        panic!("expected tool approval interaction: {:?}", interaction.kind);
    };
    assert_eq!(call_id, "call-write");
    assert_eq!(tool_name, "write");
    assert_eq!(arguments["path"], "note.txt");
    assert!(
        !ws.join("note.txt").exists(),
        "write must wait for approval"
    );

    // While pending, the snapshot exposes the interaction and the store has a
    // persisted pending entry.
    let pending_snapshot = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        pending_snapshot["snapshot"]["pending_interactions"][0]["id"],
        interaction_id
    );
    let kinds = stored_entries(&ws, &session_id);
    assert!(kinds.iter().any(|kind| matches!(
        kind,
        EntryKind::PendingInteraction { interaction: pending }
            if pending.id == interaction_id
    )));

    let resolved = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    let repeat = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(repeat["status"], "already_resolved");

    let events = client.until_agent_end().await;
    let resolved_position = events
        .iter()
        .position(|params| {
            params.event
                == SessionEvent::InteractionResolved {
                    interaction_id: interaction_id.clone(),
                    resolution: InteractionResolution::approved(),
                }
        })
        .expect("interaction_resolved event");
    let tool_end_position = events
        .iter()
        .position(|params| matches!(params.event, SessionEvent::ToolEnd { .. }))
        .expect("tool_end after approval");
    assert!(resolved_position < tool_end_position);

    let tool_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                tool_call_id,
                is_error,
                error,
                ..
            } => Some((tool_call_id.clone(), *is_error, error.clone())),
            _ => None,
        })
        .expect("tool_end");
    assert_eq!(tool_end.0, "call-write");
    assert!(!tool_end.1);
    assert!(tool_end.2.is_none());
    let final_text = events
        .iter()
        .rev()
        .find_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. }
                if message.role == loom_core::Role::Assistant =>
            {
                Some(message.content.clone())
            }
            _ => None,
        })
        .expect("final assistant message");
    assert_eq!(final_text, vec![ContentBlock::text("wrote it")]);
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("note.txt")).unwrap(),
        "approved content\n"
    );

    let snapshot = wait_idle(&mut client, &session_id).await;
    assert_eq!(snapshot["pending_interactions"], json!([]));
    let kinds = stored_entries(&ws, &session_id);
    assert!(kinds.iter().any(|kind| matches!(
        kind,
        EntryKind::InteractionResolved {
            interaction_id: id,
            resolution: InteractionResolution::Approved { .. },
        } if id == &interaction_id
    )));
}

#[tokio::test]
async fn approval_denied_blocks_write_and_reports_error_tool_result() {
    let (_dir, ws) = workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(loom_testing::ScriptedProvider::new(vec![
        tool_call_response(
            "call-write",
            "write",
            json!({"path": "blocked.txt", "content": "no"}),
        ),
        text_response("could not write"),
    ]));
    let (mut client, _handle) = spawn_server(&ws, default_mode_config(), Some(provider));
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "write blocked", "follow_up"),
        )
        .await;
    let interaction = wait_for_interaction(&mut client).await;
    let resolved = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction.id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "denied", "reason": "not allowed"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    let events = client.until_agent_end().await;
    assert!(events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::InteractionResolved { resolution: InteractionResolution::Denied { reason: Some(reason) }, .. }
            if reason == "not allowed"
    )));
    let tool_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                is_error,
                result,
                error,
                ..
            } => Some((*is_error, result.clone(), error.clone())),
            _ => None,
        })
        .expect("tool_end");
    assert!(tool_end.0);
    assert!(tool_end.1.is_error);
    let result_text: String = tool_end
        .1
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        result_text.contains("not allowed") || result_text.contains("denied"),
        "denied tool result should explain why: {result_text}"
    );
    assert!(!ws.join("blocked.txt").exists());
    let snapshot = wait_idle(&mut client, &session_id).await;
    assert_eq!(snapshot["pending_interactions"], json!([]));
    let kinds = stored_entries(&ws, &session_id);
    assert!(kinds.iter().any(|kind| matches!(
        kind,
        EntryKind::InteractionResolved {
            interaction_id: id,
            resolution: InteractionResolution::Denied { reason: Some(reason) },
        } if id == &interaction.id && reason == "not allowed"
    )));
}

struct HangingProvider;

impl ModelProvider for HangingProvider {
    fn name(&self) -> &str {
        "hanging"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        use futures::StreamExt as _;
        Box::pin(
            futures::stream::iter(vec![ModelEvent::TextDelta {
                index: 0,
                delta: "partial".to_string(),
            }])
            .chain(futures::stream::pending()),
        )
    }
}

#[tokio::test]
async fn cancel_during_streaming_turn_ends_cancelled_without_pending_state() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(HangingProvider);
    let (mut client, _handle) = spawn_server(&ws, test_config(), Some(provider));
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "hang forever", "follow_up"),
        )
        .await;
    // Read until the streamed delta proves the model call is in flight.
    let before_cancel = client
        .events_until(|params| matches!(params.event, SessionEvent::MessageDelta { .. }))
        .await;
    assert!(before_cancel.iter().any(|params| matches!(
        &params.event,
        SessionEvent::MessageDelta { delta: loom_protocol::events::MessageDelta::TextDelta { delta, .. }, .. }
            if delta == "partial"
    )));

    let cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel["status"], "cancelling");
    let events = client.until_agent_end().await;
    assert!(
        !events
            .iter()
            .any(|params| matches!(params.event, SessionEvent::Error { .. }))
    );
    let turn_end_index = events
        .iter()
        .position(|params| matches!(params.event, SessionEvent::TurnEnd { .. }))
        .expect("turn_end");
    assert!(matches!(
        &events[turn_end_index].event,
        SessionEvent::TurnEnd {
            reason: Some(AgentEndReason::Cancelled),
            ..
        }
    ));
    assert_eq!(turn_end_index + 1, events.len() - 1);
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        }
    );

    let snapshot = wait_idle(&mut client, &session_id).await;
    assert_eq!(snapshot["pending_interactions"], json!([]));
    let store = FileSessionStore::new(sessions_dir(&ws));
    let session = store.load(&session_id).unwrap();
    assert!(
        loom_session::pending_interactions(&session)
            .unwrap()
            .is_empty()
    );
    let again = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(again["status"], "no_active_turn");
}
