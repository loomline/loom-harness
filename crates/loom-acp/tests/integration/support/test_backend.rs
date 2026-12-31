use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ApprovalRecorder, BackendFactory, BackendRequest, RememberedApproval, SessionBackend, SteerSink,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind,
    InteractionKind, LoomError, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest,
    PendingInteraction, PermissionBroker, PermissionDecision, PermissionMode, PermissionRequest,
    StopReason, ToolAnnotations, ToolResult,
};
use loom_session::{EntryKind, SessionStore};
use loom_testing::MemorySessionStore;
use serde_json::Value;

struct ToolNameApproval {
    tool_name: String,
}

impl RememberedApproval for ToolNameApproval {
    fn matches(&self, request: &PermissionRequest) -> bool {
        request.tool_name == self.tool_name
    }
}

/// Test approval recorder that remembers a tool name and records each call.
pub struct RecordingApproval {
    pub calls: Mutex<Vec<PendingInteraction>>,
}

impl RecordingApproval {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl ApprovalRecorder for RecordingApproval {
    fn remember_tool_approval(
        &self,
        interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(interaction.clone());
        let InteractionKind::ToolApproval { tool_name, .. } = &interaction.kind else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "only tool approvals can be remembered",
            ));
        };
        Ok(Arc::new(ToolNameApproval {
            tool_name: tool_name.clone(),
        }))
    }
}

struct NoopSteer;

impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct ScriptedBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    workspace: PathBuf,
    model: Option<String>,
    provider: Arc<dyn ModelProvider>,
    broker: Option<Arc<dyn PermissionBroker>>,
    require_approval: bool,
    approval_recorder: Option<Arc<dyn ApprovalRecorder>>,
}

impl ScriptedBackend {
    fn history(&self) -> Result<Vec<Message>, LoomError> {
        Ok(self
            .store
            .load(&self.session_id)?
            .entries
            .into_iter()
            .filter_map(|entry| match entry.kind {
                EntryKind::Message { message } => Some(message),
                _ => None,
            })
            .collect())
    }

    fn execute_tool(&self, name: &str, arguments: &Value) -> ToolResult {
        if name != "write" {
            return ToolResult::error(format!("unknown tool: {name}"));
        }
        let Some(path) = arguments.get("path").and_then(Value::as_str) else {
            return ToolResult::error("missing path");
        };
        let content = arguments
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("");
        let target = self.workspace.join(path);
        if let Some(parent) = target.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            return ToolResult::error(format!("write failed: {error}"));
        }
        match std::fs::write(&target, content) {
            Ok(()) => ToolResult::text(format!("wrote {path}")),
            Err(error) => ToolResult::error(format!("write failed: {error}")),
        }
    }
}

#[async_trait]
impl SessionBackend for ScriptedBackend {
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

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let user_message = input.to_user_message();
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: user_message,
            },
        )?;
        let mut history = self.history()?;
        on_event(&AgentEvent::AgentStart);
        on_event(&AgentEvent::TurnStart { turn: 0 });
        let end_reason = loop {
            if cancel.is_cancelled() {
                break AgentEndReason::Cancelled;
            }
            let request = ModelRequest {
                model: self
                    .model
                    .clone()
                    .unwrap_or_else(|| "test-model".to_string()),
                system: None,
                messages: history.clone(),
                tools: Vec::new(),
                params: ModelParams::default(),
                attempt: loom_core::ModelAttemptContext::from_cancel(cancel.clone()),
                ..Default::default()
            };
            let stream = self.provider.stream(request);
            tokio::pin!(stream);
            on_event(&AgentEvent::MessageStart {
                message: Message::assistant(vec![]),
            });
            let mut final_message = None;
            let mut failure = None;
            while let Some(event) = futures::StreamExt::next(&mut stream).await {
                match event {
                    ModelEvent::Message(message) => final_message = Some(message),
                    ModelEvent::Error(error) => {
                        failure = Some(error);
                        break;
                    }
                    other => {
                        if let Some(delta) = other.to_delta() {
                            on_event(&AgentEvent::MessageUpdate { delta });
                        }
                    }
                }
            }
            if let Some(error) = failure {
                if error.kind == ErrorKind::Cancelled || cancel.is_cancelled() {
                    break AgentEndReason::Cancelled;
                }
                on_event(&AgentEvent::Error { error });
                break AgentEndReason::Error;
            }
            let Some(message) = final_message else {
                on_event(&AgentEvent::Error {
                    error: LoomError::provider("scripted response missing message"),
                });
                break AgentEndReason::Error;
            };
            self.store.append(
                &self.session_id,
                EntryKind::Message {
                    message: message.clone(),
                },
            )?;
            history.push(message.clone());
            on_event(&AgentEvent::MessageEnd {
                message: message.clone(),
            });

            let mut tool_calls = Vec::new();
            for block in &message.content {
                if let ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } = block
                {
                    tool_calls.push((id.clone(), name.clone(), arguments.clone()));
                }
            }
            if tool_calls.is_empty() {
                if message.stop_reason == Some(StopReason::Error) {
                    break AgentEndReason::Error;
                }
                break AgentEndReason::Completed;
            }

            let mut result_blocks = Vec::new();
            for (id, name, arguments) in tool_calls {
                on_event(&AgentEvent::ToolExecutionStart {
                    tool_call_id: id.clone(),
                    tool_name: name.clone(),
                    arguments: arguments.clone(),
                });
                let allowed = if self.require_approval {
                    let broker = self.broker.clone();
                    match broker {
                        Some(broker) => {
                            let request = PermissionRequest::new(
                                id.clone(),
                                name.clone(),
                                arguments.clone(),
                                PermissionMode::new("default"),
                                false,
                            )
                            .with_annotations(ToolAnnotations::default().with_file_edit_hint(true));
                            broker.request_approval(&request).await == PermissionDecision::Allow
                        }
                        None => false,
                    }
                } else {
                    true
                };
                let result = if allowed {
                    self.execute_tool(&name, &arguments)
                } else {
                    ToolResult::error("permission denied")
                };
                let is_error = result.is_error;
                result_blocks.push(ContentBlock::tool_result(
                    id.clone(),
                    Some(name.clone()),
                    result.content.clone(),
                    is_error,
                ));
                on_event(&AgentEvent::ToolExecutionEnd {
                    tool_call_id: id,
                    tool_name: name,
                    result,
                    is_error,
                });
            }
            let tool_message = Message::tool_results(result_blocks);
            self.store.append(
                &self.session_id,
                EntryKind::Message {
                    message: tool_message.clone(),
                },
            )?;
            history.push(tool_message);
        };
        on_event(&AgentEvent::TurnEnd { turn: 0 });
        on_event(&AgentEvent::AgentEnd {
            reason: end_reason.clone(),
        });
        Ok(end_reason)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn approval_recorder(&self) -> Option<Arc<dyn ApprovalRecorder>> {
        self.approval_recorder.clone()
    }
}

/// Builds a minimal app-server backend over a scripted provider. The backend
/// streams thinking/text deltas, runs a single `write` tool with an optional
/// permission broker round-trip, persists messages in a shared in-memory
/// session store, and maps provider errors to turn end reasons.
pub fn backend_factory(
    workspace: PathBuf,
    provider: Arc<dyn ModelProvider>,
    require_approval: bool,
) -> BackendFactory {
    backend_factory_with_recorder(workspace, provider, require_approval, None)
}

/// Like [`backend_factory`] with an optional approval recorder installed on
/// each session backend.
pub fn backend_factory_with_recorder(
    workspace: PathBuf,
    provider: Arc<dyn ModelProvider>,
    require_approval: bool,
    approval_recorder: Option<Arc<dyn ApprovalRecorder>>,
) -> BackendFactory {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    Arc::new(move |request: BackendRequest| {
        let session_id = match &request.session_id {
            Some(id) => {
                store.load(id)?;
                id.clone()
            }
            None => store.create()?.id,
        };
        Ok(Box::new(ScriptedBackend {
            session_id,
            store: store.clone(),
            workspace: workspace.clone(),
            model: request
                .model
                .clone()
                .or_else(|| Some("test-model".to_string())),
            provider: provider.clone(),
            broker: None,
            require_approval,
            approval_recorder: approval_recorder.clone(),
        }))
    })
}
