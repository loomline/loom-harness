#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_app_server::attachments::sha256_hex;
use loom_app_server::{
    ApprovalRecorder, BackendFactory, BackendRequest, ExtensionUiBroker, PlanState, ServerConfig,
    SessionBackend, SteerSink, serve,
};
use loom_artifacts::BlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, ArtifactRef, CancellationToken, ErrorKind, LoomError,
    MediaKind, Message, PermissionBroker, PermissionDecision, PermissionMode, PermissionRequest,
    Role, StopReason, ToolResult, Usage, UserInputBroker,
};
use loom_protocol::jsonrpc::{Request, RequestId};
use loom_protocol::results::{CommandInfo, ExtensionInfo};
use loom_protocol::ui_descriptors::{UiDescriptor, UiRenderDescriptor, UiResourceDeclaration};
use loom_protocol::{
    ContextUsage, SessionEvent, SessionEventParams, SessionInfo, SessionPlanState,
    SessionUsageSummary, read_frame, write_frame,
};
use loom_session::{
    EntryKind, FileSessionStore, SessionStore, Summarizer, switch_leaf, switch_leaf_with_summary,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

pub mod extension_ui;

#[derive(Default)]
pub struct MemoryBlobStore {
    pub blobs: Mutex<HashMap<String, Vec<u8>>>,
}

#[async_trait]
impl BlobStore for MemoryBlobStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        let sha = sha256_hex(&bytes);
        self.blobs
            .lock()
            .unwrap()
            .insert(sha.clone(), bytes.clone());
        Ok(ArtifactRef {
            id: sha.clone(),
            location: format!("memory://{sha}"),
            bytes: bytes.len(),
            sha256: Some(sha),
        })
    }

    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
        let blobs = self.blobs.lock().unwrap();
        let data = blobs.get(&artifact.id).ok_or_else(|| {
            LoomError::new(
                ErrorKind::NotFound,
                format!("artifact not found: {}", artifact.id),
            )
        })?;
        Ok(data.len() as u64)
    }

    async fn read(
        &self,
        artifact: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        let blobs = self.blobs.lock().unwrap();
        let data = blobs.get(&artifact.id).ok_or_else(|| {
            LoomError::new(
                ErrorKind::NotFound,
                format!("artifact not found: {}", artifact.id),
            )
        })?;
        if offset >= data.len() {
            return Ok(Vec::new());
        }
        let end = if limit == 0 {
            offset
        } else {
            offset.saturating_add(limit).min(data.len())
        };
        Ok(data[offset..end].to_vec())
    }
}

pub enum RunBehavior {
    Script(Vec<AgentEvent>),
    Approval {
        call_id: String,
        tool_name: String,
    },
    UserInput,
    UserInputOptions {
        prompt: String,
        options: Vec<String>,
    },
    WaitCancel,
    Gated {
        started: Arc<Notify>,
        release: Arc<Notify>,
    },
    GatedEnd {
        emitted: Arc<Notify>,
        release: Arc<Notify>,
    },
    Fail(LoomError),
    EndThenFail(LoomError),
}

pub struct SharedHooks {
    pub behaviors: Mutex<VecDeque<RunBehavior>>,
    pub inputs: Mutex<Vec<AgentInput>>,
    pub steers: Arc<Mutex<Vec<AgentInput>>>,
    pub approvals: Mutex<Vec<PermissionDecision>>,
    pub user_input_results: Mutex<Vec<Result<String, String>>>,
    pub compacts: Mutex<VecDeque<Result<bool, LoomError>>>,
    pub compact_calls: Mutex<usize>,
    pub compact_gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    pub usage_summary: Mutex<Option<SessionUsageSummary>>,
    pub commands: Mutex<Vec<CommandInfo>>,
    pub command_results: Mutex<VecDeque<Result<String, LoomError>>>,
    pub command_runs: Mutex<Vec<(String, String, String)>>,
    pub extensions: Mutex<(u64, Vec<ExtensionInfo>)>,
    pub extension_reload_result: Mutex<bool>,
    pub extension_reloads: Mutex<usize>,
    pub session_info: Mutex<Option<SessionInfo>>,
    pub context_window: Mutex<Option<u64>>,
    pub context_usage: Mutex<Option<ContextUsage>>,
    pub thinking_level: Mutex<Option<String>>,
    pub set_thinking_calls: Mutex<Vec<String>>,
    pub set_thinking_error: Mutex<Option<LoomError>>,
    pub approval_recorder: Mutex<Option<Arc<dyn ApprovalRecorder>>>,
    pub plan_active: Mutex<bool>,
    pub plan_contents: Mutex<Option<String>>,
    pub switch_leaf_calls: Mutex<Vec<(String, bool)>>,
    pub extension_ui: extension_ui::ExtensionUiHooks,
    pub ui_state: Mutex<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)>,
    pub ui_update: Mutex<Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)>>,
    pub ui_resources: Mutex<Vec<UiResourceDeclaration>>,
}

struct TestSummarizer;

#[async_trait]
impl Summarizer for TestSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        Ok("test branch summary".to_string())
    }
}

struct TestSteerSink(Arc<Mutex<Vec<AgentInput>>>);

impl SteerSink for TestSteerSink {
    fn steer(&self, input: AgentInput) -> bool {
        self.0.lock().unwrap().push(input);
        true
    }
}

struct TestBackend {
    session_id: String,
    store: Arc<FileSessionStore>,
    model: Option<String>,
    broker: Option<Arc<dyn PermissionBroker>>,
    user_input_broker: Option<Arc<dyn UserInputBroker>>,
    extension_ui_broker: Option<Arc<dyn ExtensionUiBroker>>,
    hooks: Arc<SharedHooks>,
}

impl TestBackend {
    fn append_assistant(&self, message: &Message) -> Result<(), LoomError> {
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: message.clone(),
            },
        )?;
        Ok(())
    }
}

#[async_trait]
impl SessionBackend for TestBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        self.model.clone()
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.broker = broker;
    }

    fn set_user_input_broker(&mut self, broker: Option<Arc<dyn UserInputBroker>>) {
        self.user_input_broker = broker;
    }

    fn set_extension_ui_broker(&mut self, broker: Option<Arc<dyn ExtensionUiBroker>>) {
        self.extension_ui_broker = broker;
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(TestSteerSink(self.hooks.steers.clone()))
    }

    fn usage_summary(&self) -> Option<SessionUsageSummary> {
        self.hooks.usage_summary.lock().unwrap().clone()
    }

    fn session_info(&self) -> SessionInfo {
        if let Some(info) = self.hooks.session_info.lock().unwrap().clone() {
            return info;
        }
        let mut info = SessionInfo::default();
        info.model = self.model.clone();
        info.thinking_level = self.hooks.thinking_level.lock().unwrap().clone();
        info.plan = Some(SessionPlanState {
            active: *self.hooks.plan_active.lock().unwrap(),
            contents: self.hooks.plan_contents.lock().unwrap().clone(),
        });
        info
    }

    fn context_window(&self) -> Option<u64> {
        *self.hooks.context_window.lock().unwrap()
    }

    fn context_usage(&self) -> Option<ContextUsage> {
        self.hooks.context_usage.lock().unwrap().clone()
    }

    async fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        self.hooks
            .set_thinking_calls
            .lock()
            .unwrap()
            .push(level.to_string());
        if let Some(error) = self.hooks.set_thinking_error.lock().unwrap().clone() {
            return Err(error);
        }
        if !["off", "low", "medium", "high"].contains(&level) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown thinking level: {level}"),
            ));
        }
        *self.hooks.thinking_level.lock().unwrap() = Some(level.to_string());
        if let Some(info) = self.hooks.session_info.lock().unwrap().as_mut() {
            info.thinking_level = Some(level.to_string());
        }
        Ok(())
    }

    fn approval_recorder(&self) -> Option<Arc<dyn ApprovalRecorder>> {
        self.hooks.approval_recorder.lock().unwrap().clone()
    }

    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.model = Some(model.to_string());
        if let Some(info) = self.hooks.session_info.lock().unwrap().as_mut() {
            info.model = Some(model.to_string());
        }
        Ok(())
    }

    async fn set_permission_mode(&mut self, mode: &str) -> Result<(), LoomError> {
        if let Some(info) = self.hooks.session_info.lock().unwrap().as_mut() {
            info.permission_mode = Some(mode.to_string());
        }
        Ok(())
    }

    async fn fork(&mut self, _from_entry_id: Option<String>) -> Result<(), LoomError> {
        Ok(())
    }

    async fn switch_leaf(
        &mut self,
        entry_id: &str,
        summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        self.hooks
            .switch_leaf_calls
            .lock()
            .unwrap()
            .push((entry_id.to_string(), summarize));
        let outcome = if summarize {
            switch_leaf_with_summary(
                self.store.as_ref(),
                &self.session_id,
                entry_id,
                &TestSummarizer,
            )
            .await?
        } else {
            switch_leaf(self.store.as_ref(), &self.session_id, entry_id)?
        };
        Ok(outcome.summary_entry.and_then(|entry| match entry.kind {
            EntryKind::BranchSummary { summary, .. } => Some(summary),
            _ => None,
        }))
    }

    async fn plan(&mut self, active: Option<bool>) -> Result<PlanState, LoomError> {
        if let Some(active) = active {
            *self.hooks.plan_active.lock().unwrap() = active;
        }
        Ok(PlanState {
            active: *self.hooks.plan_active.lock().unwrap(),
            contents: self.hooks.plan_contents.lock().unwrap().clone(),
        })
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.hooks.inputs.lock().unwrap().push(input.clone());
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: input.to_user_message(),
            },
        )?;
        let behavior = self
            .hooks
            .behaviors
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(RunBehavior::Script(Vec::new()));
        let usage = Some(Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            budget_units: None,
        });
        let mut emit = |event: AgentEvent| on_event(&event);
        match behavior {
            RunBehavior::Script(events) => {
                let mut reason = AgentEndReason::Completed;
                for event in events {
                    if let AgentEvent::MessageEnd { message } = &event {
                        self.append_assistant(message)?;
                    }
                    if let AgentEvent::AgentEnd { reason: end } = &event {
                        reason = end.clone();
                    }
                    emit(event);
                }
                Ok(reason)
            }
            RunBehavior::Approval { call_id, tool_name } => {
                emit(AgentEvent::AgentStart);
                emit(AgentEvent::TurnStart { turn: 0 });
                emit(AgentEvent::ToolExecutionStart {
                    tool_call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    arguments: json!({"path": "x"}),
                });
                let broker = self.broker.clone().expect("broker installed");
                let request = PermissionRequest::new(
                    call_id.clone(),
                    tool_name.clone(),
                    json!({"path": "x"}),
                    PermissionMode::default(),
                    false,
                );
                let decision = broker.request_approval(&request).await;
                self.hooks.approvals.lock().unwrap().push(decision.clone());
                let allowed = decision == PermissionDecision::Allow;
                let result = if allowed {
                    ToolResult::text("tool-ok")
                } else {
                    ToolResult::error("tool-denied")
                };
                emit(AgentEvent::ToolExecutionEnd {
                    tool_call_id: call_id,
                    tool_name,
                    result,
                    is_error: !allowed,
                });
                let text = if allowed { "approved" } else { "denied" };
                let message = assistant_with_usage(text, usage);
                emit(AgentEvent::MessageEnd {
                    message: message.clone(),
                });
                self.append_assistant(&message)?;
                emit(AgentEvent::TurnEnd { turn: 0 });
                emit(AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed,
                });
                Ok(AgentEndReason::Completed)
            }
            RunBehavior::UserInput => {
                emit(AgentEvent::AgentStart);
                emit(AgentEvent::TurnStart { turn: 0 });
                let broker = self
                    .user_input_broker
                    .clone()
                    .expect("user input broker installed");
                let outcome = broker.request_user_input("which file?").await;
                self.hooks
                    .user_input_results
                    .lock()
                    .unwrap()
                    .push(match &outcome {
                        Ok(answer) => Ok(answer.clone()),
                        Err(error) => Err(error.message.clone()),
                    });
                let text = match &outcome {
                    Ok(answer) => format!("answer: {answer}"),
                    Err(error) => format!("error: {}", error.message),
                };
                let message = assistant_with_usage(&text, usage);
                emit(AgentEvent::MessageEnd {
                    message: message.clone(),
                });
                self.append_assistant(&message)?;
                emit(AgentEvent::TurnEnd { turn: 0 });
                let reason = if cancel.is_cancelled() {
                    AgentEndReason::Cancelled
                } else {
                    AgentEndReason::Completed
                };
                emit(AgentEvent::AgentEnd {
                    reason: reason.clone(),
                });
                Ok(reason)
            }
            RunBehavior::UserInputOptions { prompt, options } => {
                emit(AgentEvent::AgentStart);
                emit(AgentEvent::TurnStart { turn: 0 });
                let broker = self
                    .user_input_broker
                    .clone()
                    .expect("user input broker installed");
                let outcome = broker
                    .request_user_input_with_options(&prompt, &options)
                    .await;
                self.hooks
                    .user_input_results
                    .lock()
                    .unwrap()
                    .push(match &outcome {
                        Ok(answer) => Ok(answer.clone()),
                        Err(error) => Err(error.message.clone()),
                    });
                let text = match &outcome {
                    Ok(answer) => format!("answer: {answer}"),
                    Err(error) => format!("error: {}", error.message),
                };
                let message = assistant_with_usage(&text, usage);
                emit(AgentEvent::MessageEnd {
                    message: message.clone(),
                });
                self.append_assistant(&message)?;
                emit(AgentEvent::TurnEnd { turn: 0 });
                let reason = if cancel.is_cancelled() {
                    AgentEndReason::Cancelled
                } else {
                    AgentEndReason::Completed
                };
                emit(AgentEvent::AgentEnd {
                    reason: reason.clone(),
                });
                Ok(reason)
            }
            RunBehavior::WaitCancel => {
                emit(AgentEvent::AgentStart);
                emit(AgentEvent::TurnStart { turn: 0 });
                let message = Message::assistant(vec![]);
                emit(AgentEvent::MessageStart {
                    message: message.clone(),
                });
                emit(AgentEvent::MessageUpdate {
                    delta: loom_core::MessageDelta::TextDelta {
                        index: 0,
                        delta: "partial".to_string(),
                    },
                });
                cancel.cancelled().await;
                emit(AgentEvent::AgentEnd {
                    reason: AgentEndReason::Cancelled,
                });
                Ok(AgentEndReason::Cancelled)
            }
            RunBehavior::Gated { started, release } => {
                emit(AgentEvent::AgentStart);
                emit(AgentEvent::TurnStart { turn: 0 });
                let message = Message::assistant(vec![]);
                emit(AgentEvent::MessageStart { message });
                emit(AgentEvent::MessageUpdate {
                    delta: loom_core::MessageDelta::TextDelta {
                        index: 0,
                        delta: "partial".to_string(),
                    },
                });
                started.notify_one();
                release.notified().await;
                let message = assistant_with_usage("partial", usage);
                emit(AgentEvent::MessageEnd {
                    message: message.clone(),
                });
                self.append_assistant(&message)?;
                emit(AgentEvent::TurnEnd { turn: 0 });
                emit(AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed,
                });
                Ok(AgentEndReason::Completed)
            }
            RunBehavior::GatedEnd { emitted, release } => {
                emit(AgentEvent::AgentStart);
                emit(AgentEvent::TurnStart { turn: 0 });
                emit(AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed,
                });
                emitted.notify_one();
                release.notified().await;
                Ok(AgentEndReason::Completed)
            }
            RunBehavior::Fail(error) => Err(error),
            RunBehavior::EndThenFail(error) => {
                let mut emit = |event: AgentEvent| on_event(&event);
                emit(AgentEvent::AgentStart);
                emit(AgentEvent::TurnStart { turn: 0 });
                emit(AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed,
                });
                Err(error)
            }
        }
    }

    async fn compact(&mut self) -> Result<bool, LoomError> {
        *self.hooks.compact_calls.lock().unwrap() += 1;
        let gate = self.hooks.compact_gate.lock().unwrap().clone();
        if let Some((started, release)) = gate {
            started.notify_one();
            release.notified().await;
        }
        self.hooks
            .compacts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(true))
    }

    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        Ok(self.hooks.commands.lock().unwrap().clone())
    }

    async fn run_command(
        &mut self,
        session_id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<String, LoomError> {
        self.hooks.command_runs.lock().unwrap().push((
            session_id.to_string(),
            name.to_string(),
            arguments.to_string(),
        ));
        if let Some(result) = extension_ui::maybe_run_command(
            self.extension_ui_broker.as_ref(),
            session_id,
            &self.hooks,
        )
        .await
        {
            return result;
        }
        self.hooks
            .command_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(format!("ran {name} {arguments}")))
    }

    async fn list_extensions(
        &mut self,
        _session_id: &str,
    ) -> Result<(u64, Vec<ExtensionInfo>), LoomError> {
        Ok(self.hooks.extensions.lock().unwrap().clone())
    }

    fn reload_extensions(&mut self) -> bool {
        *self.hooks.extension_reloads.lock().unwrap() += 1;
        *self.hooks.extension_reload_result.lock().unwrap()
    }

    fn client_ui_state(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        self.hooks.ui_state.lock().unwrap().clone()
    }

    fn take_ui_descriptor_updates(
        &mut self,
    ) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
        self.hooks.ui_update.lock().unwrap().take()
    }

    fn ui_resources(&self) -> Vec<UiResourceDeclaration> {
        self.hooks.ui_resources.lock().unwrap().clone()
    }
}

pub fn assistant_with_usage(text: &str, usage: Option<Usage>) -> Message {
    let mut message = Message::assistant_text(text);
    message.stop_reason = Some(StopReason::EndTurn);
    message.usage = usage;
    message
}

pub struct TestEnv {
    _tmp: TempDir,
    sessions_root: PathBuf,
    pub blobs: Arc<MemoryBlobStore>,
    pub hooks: Arc<SharedHooks>,
    pub requests: Arc<Mutex<Vec<BackendRequest>>>,
    pub factory: BackendFactory,
    pub model: Option<String>,
}

impl TestEnv {
    pub fn new(behaviors: Vec<RunBehavior>) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let sessions_root = tmp.path().join("sessions");
        let hooks = Arc::new(SharedHooks {
            behaviors: Mutex::new(VecDeque::from(behaviors)),
            inputs: Mutex::new(Vec::new()),
            steers: Arc::new(Mutex::new(Vec::new())),
            approvals: Mutex::new(Vec::new()),
            user_input_results: Mutex::new(Vec::new()),
            compacts: Mutex::new(VecDeque::new()),
            compact_calls: Mutex::new(0),
            compact_gate: Mutex::new(None),
            usage_summary: Mutex::new(None),
            commands: Mutex::new(Vec::new()),
            command_results: Mutex::new(VecDeque::new()),
            command_runs: Mutex::new(Vec::new()),
            extensions: Mutex::new((0, Vec::new())),
            extension_reload_result: Mutex::new(false),
            extension_reloads: Mutex::new(0),
            session_info: Mutex::new(None),
            context_window: Mutex::new(None),
            context_usage: Mutex::new(None),
            thinking_level: Mutex::new(None),
            set_thinking_calls: Mutex::new(Vec::new()),
            set_thinking_error: Mutex::new(None),
            approval_recorder: Mutex::new(None),
            plan_active: Mutex::new(false),
            plan_contents: Mutex::new(None),
            switch_leaf_calls: Mutex::new(Vec::new()),
            extension_ui: extension_ui::ExtensionUiHooks::default(),
            ui_state: Mutex::new((Vec::new(), Vec::new())),
            ui_update: Mutex::new(None),
            ui_resources: Mutex::new(Vec::new()),
        });
        let requests = Arc::new(Mutex::new(Vec::new()));
        let model = Some("test-model".to_string());
        let factory_hooks = hooks.clone();
        let factory_requests = requests.clone();
        let factory_root = sessions_root.clone();
        let factory_model = model.clone();
        let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
            factory_requests.lock().unwrap().push(request.clone());
            let store = Arc::new(FileSessionStore::new(factory_root.clone()));
            let session_id = match &request.session_id {
                Some(id) => {
                    store.load(id)?;
                    id.clone()
                }
                None => store.create()?.id,
            };
            let model = request.model.clone().or_else(|| factory_model.clone());
            Ok(Box::new(TestBackend {
                session_id,
                store,
                model,
                broker: None,
                user_input_broker: None,
                extension_ui_broker: None,
                hooks: factory_hooks.clone(),
            }))
        });
        Self {
            _tmp: tmp,
            sessions_root,
            blobs: Arc::new(MemoryBlobStore::default()),
            hooks,
            requests,
            factory,
            model,
        }
    }

    pub fn server_config(&self) -> ServerConfig {
        let mut config = ServerConfig::new(self.blobs.clone());
        config.server_name = "loom-app-server-test".to_string();
        config
    }

    pub fn store(&self) -> FileSessionStore {
        FileSessionStore::new(self.sessions_root.clone())
    }

    pub fn push_behavior(&self, behavior: RunBehavior) {
        self.hooks.behaviors.lock().unwrap().push_back(behavior);
    }

    pub fn push_compact(&self, result: Result<bool, LoomError>) {
        self.hooks.compacts.lock().unwrap().push_back(result);
    }

    pub fn set_compact_gate(&self, started: Arc<Notify>, release: Arc<Notify>) {
        *self.hooks.compact_gate.lock().unwrap() = Some((started, release));
    }

    pub fn inputs(&self) -> Vec<AgentInput> {
        self.hooks.inputs.lock().unwrap().clone()
    }

    pub fn set_usage_summary(&self, summary: Option<SessionUsageSummary>) {
        *self.hooks.usage_summary.lock().unwrap() = summary;
    }

    pub fn set_commands(&self, commands: Vec<CommandInfo>) {
        *self.hooks.commands.lock().unwrap() = commands;
    }

    pub fn push_command_result(&self, result: Result<String, LoomError>) {
        self.hooks.command_results.lock().unwrap().push_back(result);
    }

    pub fn command_runs(&self) -> Vec<(String, String, String)> {
        self.hooks.command_runs.lock().unwrap().clone()
    }

    pub fn switch_leaf_calls(&self) -> Vec<(String, bool)> {
        self.hooks.switch_leaf_calls.lock().unwrap().clone()
    }

    pub fn set_extensions(&self, generation: u64, extensions: Vec<ExtensionInfo>) {
        *self.hooks.extensions.lock().unwrap() = (generation, extensions);
    }

    pub fn set_extension_reload_result(&self, reloaded: bool) {
        *self.hooks.extension_reload_result.lock().unwrap() = reloaded;
    }

    pub fn extension_reloads(&self) -> usize {
        *self.hooks.extension_reloads.lock().unwrap()
    }

    pub fn set_session_info(&self, info: Option<SessionInfo>) {
        *self.hooks.session_info.lock().unwrap() = info;
    }

    pub fn set_context_window(&self, window: Option<u64>) {
        *self.hooks.context_window.lock().unwrap() = window;
    }

    pub fn set_context_usage(&self, usage: Option<ContextUsage>) {
        *self.hooks.context_usage.lock().unwrap() = usage;
    }

    pub fn set_thinking_level(&self, level: Option<&str>) {
        *self.hooks.thinking_level.lock().unwrap() = level.map(str::to_string);
    }

    pub fn set_thinking_error(&self, error: Option<LoomError>) {
        *self.hooks.set_thinking_error.lock().unwrap() = error;
    }

    pub fn set_approval_recorder(&self, recorder: Option<Arc<dyn ApprovalRecorder>>) {
        *self.hooks.approval_recorder.lock().unwrap() = recorder;
    }

    pub fn set_plan(&self, active: bool, contents: Option<&str>) {
        *self.hooks.plan_active.lock().unwrap() = active;
        *self.hooks.plan_contents.lock().unwrap() = contents.map(str::to_string);
    }

    pub fn set_ui_state(
        &self,
        descriptors: Vec<UiDescriptor>,
        render_descriptors: Vec<UiRenderDescriptor>,
    ) {
        *self.hooks.ui_state.lock().unwrap() = (descriptors, render_descriptors);
    }

    pub fn set_ui_update(
        &self,
        descriptors: Vec<UiDescriptor>,
        render_descriptors: Vec<UiRenderDescriptor>,
    ) {
        *self.hooks.ui_update.lock().unwrap() = Some((descriptors, render_descriptors));
    }

    pub fn set_ui_resources(&self, resources: Vec<UiResourceDeclaration>) {
        *self.hooks.ui_resources.lock().unwrap() = resources;
    }
}

pub type ServerHandle = JoinHandle<Result<(), LoomError>>;

pub fn spawn_server_with(
    env: &TestEnv,
    config: ServerConfig,
    duplex_bytes: usize,
) -> (TestClient, ServerHandle) {
    let (server_io, client_io) = tokio::io::duplex(duplex_bytes);
    let (server_read, server_write) = tokio::io::split(server_io);
    let factory = env.factory.clone();
    let handle =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
    (TestClient::new(client_io), handle)
}

pub fn spawn_server(env: &TestEnv) -> (TestClient, ServerHandle) {
    spawn_server_with(env, env.server_config(), 64 * 1024)
}

pub struct TestClient {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: i64,
    pub inbox: Vec<Value>,
    pub responses: Vec<Value>,
}

fn response_outcome(message: Value) -> Result<Value, Value> {
    match message.get("error") {
        Some(error) => Err(error.clone()),
        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
    }
}

impl TestClient {
    pub fn new(stream: DuplexStream) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(read),
            writer: write,
            next_id: 1,
            inbox: Vec::new(),
            responses: Vec::new(),
        }
    }

    pub async fn send_line(&mut self, line: &str) {
        write_frame(&mut self.writer, line)
            .await
            .expect("write frame");
    }

    pub async fn send_bytes(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.expect("write bytes");
        self.writer.flush().await.expect("flush");
    }

    pub async fn read_raw_opt(&mut self) -> Option<Value> {
        read_frame(&mut self.reader, 16 * 1024 * 1024)
            .await
            .expect("read frame")
            .map(|frame| serde_json::from_slice(&frame).expect("json frame"))
    }

    pub async fn read_raw(&mut self) -> Value {
        self.read_raw_opt().await.expect("frame before EOF")
    }

    fn take_response(&mut self, id: i64) -> Option<Result<Value, Value>> {
        let position = self
            .responses
            .iter()
            .position(|message| message.get("id").and_then(Value::as_i64) == Some(id))?;
        let message = self.responses.remove(position);
        Some(response_outcome(message))
    }

    pub async fn request_id(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request::new(id, method).with_params(params);
        self.send_line(&serde_json::to_string(&request).unwrap())
            .await;
        id
    }

    pub async fn wait_response(&mut self, id: i64) -> Result<Value, Value> {
        loop {
            if let Some(outcome) = self.take_response(id) {
                return outcome;
            }
            let message = self.read_raw().await;
            if message.get("method").is_some() {
                self.inbox.push(message);
            } else if message.get("id").and_then(Value::as_i64) == Some(id) {
                return response_outcome(message);
            } else {
                self.responses.push(message);
            }
        }
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.request_id(method, params).await;
        self.wait_response(id).await
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Value {
        match self.request(method, params).await {
            Ok(result) => result,
            Err(error) => panic!("{method} failed: {error}"),
        }
    }

    pub async fn call_err(&mut self, method: &str, params: Value) -> Value {
        match self.request(method, params).await {
            Ok(result) => panic!("{method} unexpectedly succeeded: {result}"),
            Err(error) => error,
        }
    }

    pub async fn initialize(&mut self) -> Value {
        self.call(
            "initialize",
            json!({
                "client_info": {"name": "test-client", "version": "0.1.0"},
                "protocol_version": 1
            }),
        )
        .await
    }

    pub async fn next_event(&mut self) -> SessionEventParams {
        loop {
            let position = self.inbox.iter().position(|message| {
                message.get("method").and_then(Value::as_str) == Some("session/event")
            });
            if let Some(position) = position {
                let message = self.inbox.remove(position);
                return parse_event(message);
            }
            let message = self.read_raw().await;
            if message.get("method").and_then(Value::as_str) == Some("session/event") {
                return parse_event(message);
            }
            if message.get("method").is_some() {
                self.inbox.push(message);
            } else {
                self.responses.push(message);
            }
        }
    }

    pub async fn events_until(
        &mut self,
        mut predicate: impl FnMut(&SessionEventParams) -> bool,
    ) -> Vec<SessionEventParams> {
        let mut events = Vec::new();
        loop {
            let params = self.next_event().await;
            let done = predicate(&params);
            events.push(params);
            if done {
                return events;
            }
        }
    }

    pub async fn until_agent_end(&mut self) -> Vec<SessionEventParams> {
        self.events_until(|params| matches!(params.event, SessionEvent::AgentEnd { .. }))
            .await
    }
}

pub fn parse_event(message: Value) -> SessionEventParams {
    let params = message.get("params").cloned().expect("event params");
    serde_json::from_value(params).expect("valid session event params")
}

pub fn prompt_params(session_id: &str, text: &str, behavior: &str) -> Value {
    json!({
        "session_id": session_id,
        "content": [{"type": "text", "text": text}],
        "streaming_behavior": behavior
    })
}

pub async fn create_session(client: &mut TestClient) -> String {
    let result = client.call("session/create", json!({})).await;
    result["session_id"]
        .as_str()
        .expect("session id")
        .to_string()
}

pub async fn prompt_and_run(client: &mut TestClient, session_id: &str, text: &str) -> Value {
    let result = client
        .call(
            "session/prompt",
            prompt_params(session_id, text, "follow_up"),
        )
        .await;
    client.until_agent_end().await;
    result
}

pub async fn upload(
    client: &mut TestClient,
    session_id: &str,
    upload_id: &str,
    name: &str,
    mime: &str,
    data: &[u8],
) -> Value {
    let sha = sha256_hex(data);
    client
        .call(
            "attachment/begin",
            json!({
                "upload_id": upload_id,
                "session_id": session_id,
                "name": name,
                "mime": mime,
                "total_bytes": data.len(),
                "total_chunks": 1,
                "sha256": sha
            }),
        )
        .await;
    client
        .call(
            "attachment/chunk",
            json!({
                "upload_id": upload_id,
                "chunk_index": 0,
                "data_base64": STANDARD.encode(data)
            }),
        )
        .await;
    client
        .call("attachment/commit", json!({"upload_id": upload_id}))
        .await
}

pub fn request_id_number(id: i64) -> RequestId {
    RequestId::Number(id)
}

pub fn media_kind_image() -> MediaKind {
    MediaKind::Image
}

pub fn role_user() -> Role {
    Role::User
}

/// Issues an unrelated request after the caller expects no pending
/// notifications: any notification read while waiting for its response would
/// be parked in the inbox, so an event-free inbox proves nothing was emitted.
pub async fn assert_no_pending_events(client: &mut TestClient, session_id: &str) {
    let _ = client
        .request("session/cancel", json!({"session_id": session_id}))
        .await;
    let stray: Vec<&Value> = client
        .inbox
        .iter()
        .chain(client.responses.iter())
        .filter(|message| message.get("method").and_then(Value::as_str) == Some("session/event"))
        .collect();
    assert!(stray.is_empty(), "unexpected events: {stray:?}");
}
