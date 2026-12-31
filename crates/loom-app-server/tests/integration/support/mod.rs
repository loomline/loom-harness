#![allow(dead_code)]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, WakeInput, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError, Message,
    PermissionBroker, Role,
};
use loom_protocol::results::CommandInfo;
use loom_protocol::{ExtensionStateSnapshot, SessionEvent, SessionEventParams};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::common::{MemoryBlobStore, TestClient};

#[derive(Debug, Clone)]
pub struct SettledCall {
    pub reason: Option<AgentEndReason>,
    pub error: Option<LoomError>,
}

pub enum Behavior {
    Reply(String),
    Gated {
        started: Arc<Notify>,
        release: Arc<Notify>,
        reply: String,
    },
    Fail(LoomError),
    /// Appends the entries, queues the extension state updates without
    /// notifying (as a backend does while a turn is running), then replies.
    UpdatesDuringTurn {
        entries: Vec<EntryKind>,
        updates: Vec<ExtensionStateSnapshot>,
        reply: String,
    },
    /// Appends entries during the turn before replying.
    ReplyWithEntries {
        entries: Vec<EntryKind>,
        reply: String,
    },
}

#[derive(Default)]
pub struct Hooks {
    pub notifier: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    pub wake_inputs: Mutex<VecDeque<WakeInput>>,
    pub extension_updates: Mutex<VecDeque<ExtensionStateSnapshot>>,
    pub extension_content_updates: Mutex<VecDeque<(String, Message)>>,
    pub behaviors: Mutex<VecDeque<Behavior>>,
    pub run_inputs: Mutex<Vec<AgentInput>>,
    pub wake_runs: Mutex<Vec<AgentInput>>,
    pub steers: Arc<Mutex<Vec<AgentInput>>>,
    pub settled_calls: Mutex<Vec<SettledCall>>,
    pub settled_wake: Mutex<VecDeque<WakeInput>>,
    pub pending_flag: Mutex<Option<Arc<AtomicBool>>>,
    pub list_commands_gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    pub compact_gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

impl Hooks {
    pub fn push_behavior(&self, behavior: Behavior) {
        self.behaviors.lock().unwrap().push_back(behavior);
    }

    pub fn queue_wake_input(&self, input: WakeInput) {
        self.wake_inputs.lock().unwrap().push_back(input);
        self.notify();
    }

    pub fn queue_settled_wake(&self, input: WakeInput) {
        self.settled_wake.lock().unwrap().push_back(input);
    }

    pub fn queue_extension_update(&self, update: ExtensionStateSnapshot) {
        self.extension_updates.lock().unwrap().push_back(update);
        self.notify();
    }

    pub fn queue_extension_content_update(&self, message_id: impl Into<String>, message: Message) {
        self.extension_content_updates
            .lock()
            .unwrap()
            .push_back((message_id.into(), message));
        self.notify();
    }

    pub fn notify(&self) {
        let notifier = self.notifier.lock().unwrap().clone();
        if let Some(notifier) = notifier {
            notifier();
        }
    }

    pub fn settled_calls(&self) -> Vec<SettledCall> {
        self.settled_calls.lock().unwrap().clone()
    }

    pub fn pending_flag(&self) -> Option<bool> {
        self.pending_flag
            .lock()
            .unwrap()
            .as_ref()
            .map(|flag| flag.load(Ordering::SeqCst))
    }

    pub async fn wait_pending_flag(&self, expected: bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if self.pending_flag() == Some(expected) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "pending flag never became {expected}; current={:?}",
                self.pending_flag()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub async fn wait_settled_calls(&self, count: usize) -> Vec<SettledCall> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let calls = self.settled_calls();
            if calls.len() >= count {
                return calls;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "settled calls never reached {count}; got {}",
                calls.len()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

struct SupportSteerSink(Arc<Mutex<Vec<AgentInput>>>);

impl SteerSink for SupportSteerSink {
    fn steer(&self, input: AgentInput) -> bool {
        self.0.lock().unwrap().push(input);
        true
    }
}

struct SupportBackend {
    session_id: String,
    store: Arc<FileSessionStore>,
    model: Option<String>,
    hooks: Arc<Hooks>,
}

impl SupportBackend {
    fn append_entry(&self, kind: EntryKind) -> Result<(), LoomError> {
        self.store.append(&self.session_id, kind)?;
        Ok(())
    }

    async fn run_behavior(
        &mut self,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let behavior = self
            .hooks
            .behaviors
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Behavior::Reply("unexpected turn".to_string()));
        match behavior {
            Behavior::Fail(error) => Err(error),
            Behavior::Gated {
                started,
                release,
                reply,
            } => {
                {
                    let mut emit = |event: AgentEvent| on_event(&event);
                    emit(AgentEvent::AgentStart);
                    emit(AgentEvent::TurnStart { turn: 0 });
                }
                started.notify_one();
                tokio::select! {
                    _ = release.notified() => {}
                    _ = cancel.cancelled() => {
                        let mut emit = |event: AgentEvent| on_event(&event);
                        emit(AgentEvent::AgentEnd { reason: AgentEndReason::Cancelled });
                        return Ok(AgentEndReason::Cancelled);
                    }
                }
                self.reply(&reply, on_event)
            }
            Behavior::Reply(reply) => self.reply(&reply, on_event),
            Behavior::UpdatesDuringTurn {
                entries,
                updates,
                reply,
            } => {
                for entry in entries {
                    self.append_entry(entry)?;
                }
                self.hooks.extension_updates.lock().unwrap().extend(updates);
                self.reply(&reply, on_event)
            }
            Behavior::ReplyWithEntries { entries, reply } => {
                for entry in entries {
                    self.append_entry(entry)?;
                }
                self.reply(&reply, on_event)
            }
        }
    }

    fn reply(
        &self,
        reply: &str,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let message = Message::assistant_text(reply);
        self.append_entry(EntryKind::Message {
            message: message.clone(),
        })?;
        {
            let mut emit = |event: AgentEvent| on_event(&event);
            emit(AgentEvent::AgentStart);
            emit(AgentEvent::TurnStart { turn: 0 });
            emit(AgentEvent::MessageEnd { message });
            emit(AgentEvent::TurnEnd { turn: 0 });
            emit(AgentEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            });
        }
        Ok(AgentEndReason::Completed)
    }
}

#[async_trait]
impl SessionBackend for SupportBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        self.model.clone()
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

    fn set_wake_notifier(&mut self, notifier: Arc<dyn Fn() + Send + Sync>) {
        *self.hooks.notifier.lock().unwrap() = Some(notifier);
    }

    fn set_user_input_pending_flag(&mut self, flag: Arc<AtomicBool>) {
        *self.hooks.pending_flag.lock().unwrap() = Some(flag);
    }

    fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
        self.hooks.wake_inputs.lock().unwrap().drain(..).collect()
    }

    fn extension_facet(&self) -> Option<&dyn loom_app_server::ExtensionFacet> {
        Some(self)
    }

    fn extension_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ExtensionFacet> {
        Some(self)
    }

    fn command_facet(&self) -> Option<&dyn loom_app_server::CommandFacet> {
        Some(self)
    }

    fn command_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::CommandFacet> {
        Some(self)
    }

    async fn notify_settled(&mut self, reason: Option<AgentEndReason>, error: Option<LoomError>) {
        self.hooks
            .settled_calls
            .lock()
            .unwrap()
            .push(SettledCall { reason, error });
        let admitted: Vec<WakeInput> = self.hooks.settled_wake.lock().unwrap().drain(..).collect();
        if !admitted.is_empty() {
            self.hooks.wake_inputs.lock().unwrap().extend(admitted);
            self.hooks.notify();
        }
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(SupportSteerSink(self.hooks.steers.clone()))
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.hooks.run_inputs.lock().unwrap().push(input.clone());
        let user_message = input.to_user_message();
        self.append_entry(EntryKind::Message {
            message: user_message.clone(),
        })?;
        on_event(&AgentEvent::MessageStart {
            message: user_message.clone(),
        });
        on_event(&AgentEvent::MessageEnd {
            message: user_message,
        });
        self.run_behavior(cancel, on_event).await
    }

    async fn run_wake_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.hooks.wake_runs.lock().unwrap().push(input);
        self.run_behavior(cancel, on_event).await
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        let gate = self.hooks.compact_gate.lock().unwrap().clone();
        if let Some((started, release)) = gate {
            started.notify_one();
            release.notified().await;
        }
        Ok(true)
    }
}

#[async_trait]
impl loom_app_server::ExtensionFacet for SupportBackend {
    fn take_extension_state_updates(&mut self) -> Vec<ExtensionStateSnapshot> {
        self.hooks
            .extension_updates
            .lock()
            .unwrap()
            .drain(..)
            .collect()
    }

    fn take_extension_content_updates(&mut self) -> Vec<(String, Message)> {
        self.hooks
            .extension_content_updates
            .lock()
            .unwrap()
            .drain(..)
            .collect()
    }
}

#[async_trait]
impl loom_app_server::CommandFacet for SupportBackend {
    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        let gate = self.hooks.list_commands_gate.lock().unwrap().clone();
        if let Some((started, release)) = gate {
            started.notify_one();
            release.notified().await;
        }
        Ok(Vec::new())
    }
}

pub struct SupportEnv {
    _tmp: TempDir,
    pub hooks: Arc<Hooks>,
    root: PathBuf,
}

impl SupportEnv {
    pub fn store(&self) -> FileSessionStore {
        FileSessionStore::new(self.root.clone())
    }
}

pub fn spawn_support_server() -> (TestClient, JoinHandle<Result<(), LoomError>>, SupportEnv) {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path().join("sessions");
    let hooks = Arc::new(Hooks::default());
    let blobs = Arc::new(MemoryBlobStore::default());
    let mut config = ServerConfig::new(blobs);
    config.server_name = "loom-app-server-support-test".to_string();
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let factory_hooks = hooks.clone();
    let factory_root = root.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let store = Arc::new(FileSessionStore::new(factory_root.clone()));
        let session_id = match &request.session_id {
            Some(id) => {
                store.load(id)?;
                id.clone()
            }
            None => store.create()?.id,
        };
        Ok(Box::new(SupportBackend {
            session_id,
            store,
            model: Some("support-model".to_string()),
            hooks: factory_hooks.clone(),
        }))
    });
    let handle =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
    (
        TestClient::new(client_io),
        handle,
        SupportEnv {
            _tmp: tmp,
            hooks,
            root,
        },
    )
}

pub async fn collect_agent_ends(client: &mut TestClient, count: usize) -> Vec<SessionEventParams> {
    let mut events = Vec::new();
    let mut ends = 0;
    while ends < count {
        let params = tokio::time::timeout(Duration::from_secs(2), client.next_event())
            .await
            .expect("events before timeout");
        if matches!(params.event, SessionEvent::AgentEnd { .. }) {
            ends += 1;
        }
        events.push(params);
    }
    events
}

pub fn user_texts(events: &[SessionEventParams]) -> Vec<String> {
    events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::User => {
                text_of(message)
            }
            _ => None,
        })
        .collect()
}

pub fn assistant_texts(events: &[SessionEventParams]) -> Vec<String> {
    events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => {
                text_of(message)
            }
            _ => None,
        })
        .collect()
}

pub fn text_of(message: &Message) -> Option<String> {
    message.content.iter().find_map(|block| match block {
        loom_core::ContentBlock::Text { text } => Some(text.clone()),
        _ => None,
    })
}

pub fn snapshot_texts(response: &serde_json::Value) -> Vec<String> {
    response["snapshot"]["messages"]
        .as_array()
        .expect("snapshot messages")
        .iter()
        .map(|item| {
            let message: Message =
                serde_json::from_value(item["message"].clone()).expect("snapshot message decodes");
            text_of(&message).unwrap_or_default()
        })
        .collect()
}

pub fn history_texts(response: &serde_json::Value) -> Vec<String> {
    response["messages"]
        .as_array()
        .expect("history messages")
        .iter()
        .map(|item| {
            let message: Message =
                serde_json::from_value(item["message"].clone()).expect("history message decodes");
            text_of(&message).unwrap_or_default()
        })
        .collect()
}

pub fn error_kind() -> LoomError {
    LoomError::new(ErrorKind::Upstream, "support failure")
}
