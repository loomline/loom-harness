//! Integration tests for lock-free `command/complete` and authoritative UI
//! prompt wait state tracking across interactions and nested extension UI prompts.

mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::extension_ui::ExtensionUiCommand;
use common::{RunBehavior, TestClient, TestEnv, create_session, prompt_params, spawn_server};
use loom_app_server::CommandCompleter;
use loom_core::{CancellationToken, LoomError};
use loom_protocol::results::CommandCompleteResult;
use loom_protocol::triggers::{TriggerItem, TriggerKind};
use loom_protocol::{SessionEvent, UiDocument, UiNode};
use serde_json::{Value, json};
use tokio::sync::Notify;

struct StaticCompleter {
    items: Vec<TriggerItem>,
}

#[async_trait]
impl CommandCompleter for StaticCompleter {
    async fn complete(
        &self,
        command: &str,
        prefix: &str,
        _limit: usize,
        _cancel: CancellationToken,
    ) -> Result<CommandCompleteResult, LoomError> {
        let items = self
            .items
            .iter()
            .filter(|item| item.label.starts_with(prefix) || prefix.is_empty())
            .cloned()
            .map(|mut item| {
                item.group = Some(command.to_string());
                item
            })
            .collect();
        Ok(CommandCompleteResult {
            items,
            truncated: false,
        })
    }
}

struct HangingCompleter {
    token: Arc<std::sync::Mutex<Option<CancellationToken>>>,
}

#[async_trait]
impl CommandCompleter for HangingCompleter {
    async fn complete(
        &self,
        _command: &str,
        _prefix: &str,
        _limit: usize,
        cancel: CancellationToken,
    ) -> Result<CommandCompleteResult, LoomError> {
        *self.token.lock().unwrap() = Some(cancel.clone());
        cancel.cancelled().await;
        Err(LoomError::cancel())
    }
}

fn ui_doc(title: &str) -> UiDocument {
    UiDocument {
        title: Some(title.to_string()),
        body: vec![UiNode::Text {
            text: "Choose".to_string(),
            link: None,
        }],
    }
}

async fn next_notification(client: &mut TestClient, method: &str) -> Value {
    if let Some(position) = client
        .inbox
        .iter()
        .position(|message| message.get("method").and_then(Value::as_str) == Some(method))
    {
        return client.inbox.remove(position);
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = client.read_raw().await;
            if message.get("method").and_then(Value::as_str) == Some(method) {
                return message;
            }
            if message.get("method").is_some() {
                client.inbox.push(message);
            } else {
                client.responses.push(message);
            }
        }
    })
    .await
    .expect("notification timeout")
}

#[tokio::test]
async fn command_complete_succeeds_while_backend_lock_is_held() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let env = TestEnv::new(vec![RunBehavior::Gated {
        started: started.clone(),
        release: release.clone(),
    }]);
    *env.hooks.command_completer.lock().unwrap() = Some(Arc::new(StaticCompleter {
        items: vec![
            TriggerItem {
                id: "1".to_string(),
                label: "staging".to_string(),
                insert_text: "staging".to_string(),
                description: "Staging env".to_string(),
                kind: TriggerKind::Custom,
                group: None,
                color: None,
                disambiguator: None,
            },
            TriggerItem {
                id: "2".to_string(),
                label: "prod".to_string(),
                insert_text: "prod".to_string(),
                description: "Production env".to_string(),
                kind: TriggerKind::Custom,
                group: None,
                color: None,
                disambiguator: None,
            },
        ],
    }));

    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hold lock", "follow_up"),
        )
        .await;
    started.notified().await;

    let result = tokio::time::timeout(
        Duration::from_secs(1),
        client.call(
            "command/complete",
            json!({
                "session_id": session_id,
                "command": "deploy",
                "prefix": "st",
            }),
        ),
    )
    .await
    .expect("command/complete must not block on backend lock");
    assert_eq!(result["items"].as_array().unwrap().len(), 1);
    assert_eq!(result["items"][0]["label"], "staging");
    assert_eq!(result["truncated"], false);

    release.notify_waiters();
    client
        .events_until(|p| matches!(p.event, SessionEvent::AgentEnd { .. }))
        .await;
}

#[tokio::test]
async fn command_complete_enforces_bounds_and_cancels_on_timeout() {
    let env = TestEnv::new(vec![]);
    let long = "z".repeat(400);
    let items: Vec<TriggerItem> = (0..80)
        .map(|i| TriggerItem {
            id: format!("id-{i}"),
            label: long.clone(),
            insert_text: format!("v-{i}"),
            description: long.clone(),
            kind: TriggerKind::Custom,
            group: None,
            color: None,
            disambiguator: Some(long.clone()),
        })
        .collect();
    *env.hooks.command_completer.lock().unwrap() = Some(Arc::new(StaticCompleter { items }));

    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let res = client
        .call(
            "command/complete",
            json!({
                "session_id": session_id,
                "command": "deploy",
                "prefix": "",
                "limit": 100,
            }),
        )
        .await;
    assert_eq!(res["items"].as_array().unwrap().len(), 50);
    assert_eq!(res["truncated"], true);
    assert!(res["items"][0]["label"].as_str().unwrap().len() <= 256);
    assert!(res["items"][0]["description"].as_str().unwrap().len() <= 256);
    assert!(res["items"][0]["disambiguator"].as_str().unwrap().len() <= 256);

    let token = Arc::new(std::sync::Mutex::new(None));
    *env.hooks.command_completer.lock().unwrap() = Some(Arc::new(HangingCompleter {
        token: token.clone(),
    }));
    let session_id_2 = create_session(&mut client).await;
    let err = client
        .call_err(
            "command/complete",
            json!({
                "session_id": session_id_2,
                "command": "slow",
                "prefix": "",
            }),
        )
        .await;
    let msg = err["message"].as_str().unwrap_or("");
    assert!(msg.contains("timed out"), "got: {err}");
    let observed = token
        .lock()
        .unwrap()
        .clone()
        .expect("completer received cancellation token");
    assert!(observed.is_cancelled());
}

#[tokio::test]
async fn nested_ui_prompts_track_exact_depth_and_survive_snapshot_read() {
    let env = TestEnv::new(vec![RunBehavior::Approval {
        call_id: "call-1".to_string(),
        tool_name: "write".to_string(),
    }]);
    let (mut client, _handle) = spawn_server(&env);
    client
        .call(
            "initialize",
            json!({
                "client_info": {"name": "test-client", "version": "0.1.0"},
                "protocol_version": 1,
                "capabilities": { "extension_ui": true }
            }),
        )
        .await;
    let session_id = create_session(&mut client).await;

    // Open extension UI prompt B first (leaves a live modal open while idle).
    env.push_extension_ui(ExtensionUiCommand::ShowOnly {
        document: ui_doc("Prompt B"),
    });
    let _ = client
        .call(
            "command/run",
            json!({ "session_id": session_id, "name": "ui" }),
        )
        .await;
    let show_notif = next_notification(&mut client, "extension/ui/show").await;
    let ext_request_id = show_notif["params"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 1,
                    depth: 1,
                    waiting_for_input: true,
                }
            )
        })
        .await;

    // Open interaction prompt A while extension UI prompt B is still pending.
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "write it", "follow_up"),
        )
        .await;
    let events = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 2,
                    depth: 2,
                    waiting_for_input: true,
                }
            )
        })
        .await;
    let interaction_id = events
        .into_iter()
        .find_map(|p| match p.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction.id),
            _ => None,
        })
        .expect("interaction id");

    // Snapshot reconnect reports authoritative active count = 2.
    let read = client
        .call("session/read", json!({ "session_id": session_id }))
        .await;
    assert_eq!(read["snapshot"]["pending_ui_prompt_count"], 2);

    // Close prompt B -> count drops to 1, still waiting_for_input = true.
    client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": ext_request_id,
                "action": "cancelled",
            }),
        )
        .await;
    let _ = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 1,
                    depth: 1,
                    waiting_for_input: true,
                }
            )
        })
        .await;

    // Close prompt A -> count drops to 0, waiting_for_input = false.
    client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "resolution": { "type": "denied", "reason": "done" },
            }),
        )
        .await;
    let _ = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 0,
                    depth: 0,
                    waiting_for_input: false,
                }
            )
        })
        .await;

    let read_after = client
        .call("session/read", json!({ "session_id": session_id }))
        .await;
    assert_eq!(
        read_after["snapshot"]
            .get("pending_ui_prompt_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        0
    );
}
