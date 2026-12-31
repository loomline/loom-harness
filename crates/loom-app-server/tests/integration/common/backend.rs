use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ApprovalRecorder, CommandCompleter, ExtensionUiBroker, SessionBackend, SteerSink,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError, Message,
    PermissionBroker, PermissionDecision, PermissionMode, PermissionRequest, StopReason,
    ToolResult, Usage, UserInputBroker,
};
use loom_protocol::results::{CommandInfo, CommandRunResult, ExtensionInfo, ResourceReloadResult};
use loom_protocol::ui_descriptors::{UiDescriptor, UiRenderDescriptor, UiResourceDeclaration};
use loom_protocol::{ContextUsage, SessionInfo, SessionUsageSummary};
use loom_session::{
    EntryKind, FileSessionStore, SessionStore, Summarizer, switch_leaf, switch_leaf_with_summary,
};
use serde_json::json;
use tokio::sync::Notify;

use super::extension_ui;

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
    pub commands_changed: Mutex<bool>,
    pub command_results: Mutex<VecDeque<Result<CommandRunResult, LoomError>>>,
    pub command_runs: Mutex<Vec<(String, String, String)>>,
    pub command_completer: Mutex<Option<Arc<dyn CommandCompleter>>>,
    pub extensions: Mutex<(u64, Vec<ExtensionInfo>)>,
    pub extension_reload_result: Mutex<bool>,
    pub extension_reloads: Mutex<usize>,
    pub resource_reload_results: Mutex<VecDeque<Result<ResourceReloadResult, LoomError>>>,
    pub resource_reloads: Mutex<usize>,
    pub session_idle: Mutex<bool>,
    pub session_info: Mutex<Option<SessionInfo>>,
    pub context_window: Mutex<Option<u64>>,
    pub context_usage: Mutex<Option<ContextUsage>>,
    pub thinking_level: Mutex<Option<String>>,
    pub set_thinking_calls: Mutex<Vec<String>>,
    pub set_thinking_error: Mutex<Option<LoomError>>,
    pub approval_recorder: Mutex<Option<Arc<dyn ApprovalRecorder>>>,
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

pub(super) struct TestBackend {
    pub(super) session_id: String,
    pub(super) store: Arc<FileSessionStore>,
    pub(super) model: Option<String>,
    pub(super) broker: Option<Arc<dyn PermissionBroker>>,
    pub(super) user_input_broker: Option<Arc<dyn UserInputBroker>>,
    pub(super) extension_ui_broker: Option<Arc<dyn ExtensionUiBroker>>,
    pub(super) hooks: Arc<SharedHooks>,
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
        info
    }

    fn context_window(&self) -> Option<u64> {
        *self.hooks.context_window.lock().unwrap()
    }

    fn context_usage(&self) -> Option<ContextUsage> {
        self.hooks.context_usage.lock().unwrap().clone()
    }

    fn approval_recorder(&self) -> Option<Arc<dyn ApprovalRecorder>> {
        self.hooks.approval_recorder.lock().unwrap().clone()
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

    fn ui_facet(&self) -> Option<&dyn loom_app_server::UiFacet> {
        Some(self)
    }

    fn ui_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::UiFacet> {
        Some(self)
    }

    fn control_facet(&self) -> Option<&dyn loom_app_server::ControlFacet> {
        Some(self)
    }

    fn control_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ControlFacet> {
        Some(self)
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.hooks.inputs.lock().unwrap().push(input.clone());
        let user_message = input.to_user_message();
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: user_message.clone(),
            },
        )?;
        on_event(&AgentEvent::MessageStart {
            message: user_message.clone(),
        });
        on_event(&AgentEvent::MessageEnd {
            message: user_message,
        });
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
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            budget_units: None,
            reasoning_tokens: None,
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

    async fn compact(&mut self, cancel: CancellationToken) -> Result<bool, LoomError> {
        *self.hooks.compact_calls.lock().unwrap() += 1;
        let gate = self.hooks.compact_gate.lock().unwrap().clone();
        if let Some((started, release)) = gate {
            started.notify_one();
            tokio::select! {
                _ = cancel.cancelled() => return Err(LoomError::cancel()),
                _ = release.notified() => {}
            }
        }
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        self.hooks
            .compacts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(true))
    }

    fn is_session_idle(&self) -> bool {
        *self.hooks.session_idle.lock().unwrap()
    }

    async fn reload_resources(
        &mut self,
        _session_id: &str,
    ) -> Result<ResourceReloadResult, LoomError> {
        *self.hooks.resource_reloads.lock().unwrap() += 1;
        self.hooks
            .resource_reload_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Ok(ResourceReloadResult {
                    added: Vec::new(),
                    updated: Vec::new(),
                    removed: Vec::new(),
                    invalid: Vec::new(),
                    generation: 1,
                    diagnostics: Vec::new(),
                    model_index_changed: false,
                    commands_changed: false,
                })
            })
    }

    fn command_completer(&self) -> Option<Arc<dyn CommandCompleter>> {
        self.hooks.command_completer.lock().unwrap().clone()
    }
}

#[async_trait]
impl loom_app_server::ExtensionFacet for TestBackend {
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
}

#[async_trait]
impl loom_app_server::CommandFacet for TestBackend {
    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        Ok(self.hooks.commands.lock().unwrap().clone())
    }

    async fn run_command(
        &mut self,
        session_id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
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
            return result.map(CommandRunResult::display);
        }
        self.hooks
            .command_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(CommandRunResult::display(format!("ran {name} {arguments}"))))
    }

    fn take_commands_changed(&mut self) -> bool {
        let mut flag = self.hooks.commands_changed.lock().unwrap();
        std::mem::replace(&mut *flag, false)
    }
}

#[async_trait]
impl loom_app_server::UiFacet for TestBackend {
    fn set_extension_ui_broker(&mut self, broker: Option<Arc<dyn ExtensionUiBroker>>) {
        self.extension_ui_broker = broker;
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

#[async_trait]
impl loom_app_server::ControlFacet for TestBackend {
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
}

pub fn assistant_with_usage(text: &str, usage: Option<Usage>) -> Message {
    let mut message = Message::assistant_text(text);
    message.stop_reason = Some(StopReason::EndTurn);
    message.usage = usage;
    message
}
