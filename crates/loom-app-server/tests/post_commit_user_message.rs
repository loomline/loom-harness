//! Regression tests ensuring `loom-app-server` never fabricates user
//! `MessageStart`/`MessageEnd` events or `pending_user_messages` before the
//! backend commits the prompt to the canonical session log.

mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{MemoryBlobStore, TestClient, create_session, prompt_params};
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError, Message,
    PermissionBroker, Role,
};
use loom_protocol::SessionEvent;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::json;
use tempfile::TempDir;

struct NullSteer;
impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        false
    }
}

enum PromptCommitBehavior {
    /// Rejects or fails before canonical commit (e.g. transform_input error or writer_fenced).
    FailBeforeCommit(LoomError),
    /// Claims the input without persisting a model-bound user message (e.g. claim_input).
    ClaimWithoutCommit,
    /// Commits the user message canonically, then emits MessageStart/MessageEnd.
    CommitAndEmit,
}

struct CommitBehaviorBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    behavior: PromptCommitBehavior,
}

#[async_trait]
impl SessionBackend for CommitBehaviorBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }
    fn model(&self) -> Option<String> {
        None
    }
    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }
    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NullSteer)
    }
    async fn run_turn(
        &mut self,
        input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        match &self.behavior {
            PromptCommitBehavior::FailBeforeCommit(err) => Err(err.clone()),
            PromptCommitBehavior::ClaimWithoutCommit => {
                on_event(&AgentEvent::AgentStart);
                on_event(&AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed,
                });
                Ok(AgentEndReason::Completed)
            }
            PromptCommitBehavior::CommitAndEmit => {
                let message = input.to_user_message();
                self.store.append(
                    &self.session_id,
                    EntryKind::Message {
                        message: message.clone(),
                    },
                )?;
                on_event(&AgentEvent::AgentStart);
                on_event(&AgentEvent::TurnStart { turn: 1 });
                on_event(&AgentEvent::MessageStart {
                    message: message.clone(),
                });
                on_event(&AgentEvent::MessageEnd { message });
                let reply = Message::assistant_text("committed reply");
                self.store.append(
                    &self.session_id,
                    EntryKind::Message {
                        message: reply.clone(),
                    },
                )?;
                on_event(&AgentEvent::MessageStart {
                    message: Message::new(Role::Assistant, vec![]),
                });
                on_event(&AgentEvent::MessageEnd { message: reply });
                on_event(&AgentEvent::TurnEnd { turn: 1 });
                on_event(&AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed,
                });
                Ok(AgentEndReason::Completed)
            }
        }
    }
    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

fn spawn_behavior_server(
    behavior: impl Fn() -> PromptCommitBehavior + Send + Sync + 'static,
) -> (
    TempDir,
    TestClient,
    tokio::task::JoinHandle<Result<(), LoomError>>,
) {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("sessions");
    let behavior = Arc::new(behavior);
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(root.clone()));
        let session_id = match &request.session_id {
            Some(id) => {
                store.load(id)?;
                id.clone()
            }
            None => store.create()?.id,
        };
        Ok(Box::new(CommitBehaviorBackend {
            session_id,
            store,
            behavior: behavior(),
        }))
    });
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let handle =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
    (dir, TestClient::new(client_io), handle)
}

#[tokio::test]
async fn failed_or_claimed_prompt_emits_zero_user_messages_and_leaves_snapshot_clean() {
    for case in ["fail_fenced", "claim_input"] {
        let (_dir, mut client, handle) = spawn_behavior_server(move || match case {
            "fail_fenced" => PromptCommitBehavior::FailBeforeCommit(LoomError::new(
                ErrorKind::Conflict,
                "writer_fenced",
            )),
            _ => PromptCommitBehavior::ClaimWithoutCommit,
        });
        client.initialize().await;
        let session_id = create_session(&mut client).await;
        client
            .call(
                "session/prompt",
                prompt_params(&session_id, "must not fabricate", "follow_up"),
            )
            .await;
        let events = tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
            .await
            .expect("agent_end");
        assert!(
            events.iter().all(|params| !matches!(
                &params.event,
                SessionEvent::MessageStart {
                    role: Role::User,
                    ..
                }
            ) && !matches!(
                &params.event,
                SessionEvent::MessageEnd { message, .. } if message.role == Role::User
            )),
            "{case}: must emit zero user MessageStart/MessageEnd events: {events:?}"
        );
        let load = client
            .call("session/load", json!({"session_id": session_id}))
            .await;
        assert!(
            load["snapshot"]["messages"].as_array().unwrap().is_empty(),
            "{case}: snapshot must remain clean: {load}"
        );
        drop(client);
        let _ = handle.await;
    }
}

#[tokio::test]
async fn committed_prompt_emits_user_message_matching_canonical_log() {
    let (_dir, mut client, handle) = spawn_behavior_server(|| PromptCommitBehavior::CommitAndEmit);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "committed text", "follow_up"),
        )
        .await;
    let events = tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("agent_end");
    let user_starts = events
        .iter()
        .filter(|params| {
            matches!(
                params.event,
                SessionEvent::MessageStart {
                    role: Role::User,
                    ..
                }
            )
        })
        .count();
    let user_ends: Vec<_> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::User => {
                Some(message.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(user_starts, 1);
    assert_eq!(user_ends.len(), 1);
    assert_eq!(
        user_ends[0].content,
        vec![loom_core::ContentBlock::text("committed text")]
    );

    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let messages = load["snapshot"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert!(messages[0]["entry_id"].as_str().is_some());
    assert_eq!(messages[0]["message"]["role"], "user");
    assert_eq!(
        messages[0]["message"]["content"][0]["text"],
        "committed text"
    );

    drop(client);
    let _ = handle.await;
}
