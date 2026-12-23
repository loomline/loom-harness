use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::{
    ApprovalRecorder, BackendFactory, BackendRequest, PlanState, SessionBackend, SteerSink,
    WakeInput,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError, ModelProvider,
    PermissionBroker, UserInputBroker,
};
use loom_protocol::results::{CommandInfo, ExtensionInfo, ModelSummary, ResourceDiagnosticInfo};
use loom_protocol::ui_descriptors::{UiDescriptor, UiRenderDescriptor, UiSlot};
use loom_protocol::{ContextUsage, ExtensionStateSnapshot, SessionInfo, SessionUsageSummary};
use loom_session::SessionStore;
use serde_json::json;

pub use loom_runtime::model_list_summaries;

use crate::config::Config;
use crate::session::CodingSession;

/// Adapts [`CodingSession`] to the app-server's [`SessionBackend`] contract.
///
/// Most operations delegate to the coding host's [`loom_runtime::RuntimeSessionBackend`];
/// only coding-specific commands, pricing, and notification propagation are
/// added here.
pub struct CodingSessionBackend {
    session: CodingSession,
    last_host_descriptors: Vec<UiDescriptor>,
}

fn host_descriptor(id: &str, text: String) -> UiDescriptor {
    UiDescriptor {
        extension: "host".to_string(),
        id: id.to_string(),
        slot: UiSlot::Footer,
        text,
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
    }
}

fn host_ui_descriptors(session: &CodingSession) -> Vec<UiDescriptor> {
    let info = session.runtime_backend().session_info();
    let mut descriptors = Vec::new();
    if let Some(model) = info.model {
        descriptors.push(host_descriptor("model", model));
    }
    if let Some(mode) = info.permission_mode {
        descriptors.push(host_descriptor("permission", mode));
    }
    if info.plan.as_ref().is_some_and(|plan| plan.active) {
        descriptors.push(host_descriptor("plan", "plan".to_string()));
    }
    if let Some(level) = info.thinking_level {
        descriptors.push(host_descriptor("thinking", format!("thinking: {level}")));
    }
    descriptors
}

fn merge_host_descriptors(descriptors: &mut Vec<UiDescriptor>, host: Vec<UiDescriptor>) {
    descriptors.retain(|descriptor| descriptor.extension != "host");
    descriptors.extend(host);
    descriptors.sort_by(|left, right| {
        (left.extension.as_str(), left.id.as_str())
            .cmp(&(right.extension.as_str(), right.id.as_str()))
    });
}

fn latest_child_session_id(session: &CodingSession) -> Option<String> {
    let store = session.runtime_backend().store();
    let session_id = session.runtime_backend().session_id();
    let stored = store.load(&session_id).ok()?;
    stored
        .entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            loom_session::EntryKind::SubagentNotification {
                child_session_id, ..
            } => Some(child_session_id.clone()),
            _ => None,
        })
}

impl CodingSessionBackend {
    pub fn new(session: CodingSession) -> Self {
        let last_host_descriptors = host_ui_descriptors(&session);
        Self {
            session,
            last_host_descriptors,
        }
    }

    fn merged_ui_state(
        &self,
        descriptors: Vec<UiDescriptor>,
        render_descriptors: Vec<UiRenderDescriptor>,
    ) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        let mut descriptors = descriptors;
        merge_host_descriptors(&mut descriptors, host_ui_descriptors(&self.session));
        (descriptors, render_descriptors)
    }

    pub fn session(&self) -> &CodingSession {
        &self.session
    }

    pub fn into_session(self) -> CodingSession {
        self.session
    }
}

#[async_trait]
impl SessionBackend for CodingSessionBackend {
    fn session_id(&self) -> String {
        self.session.runtime_backend().session_id()
    }

    fn model(&self) -> Option<String> {
        self.session.runtime_backend().model()
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.session.runtime_backend().store()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.session
            .runtime_backend_mut()
            .set_permission_broker(broker);
    }

    fn set_user_input_broker(&mut self, broker: Option<Arc<dyn UserInputBroker>>) {
        self.session
            .runtime_backend_mut()
            .set_user_input_broker(broker);
    }

    fn set_extension_ui_broker(
        &mut self,
        broker: Option<Arc<dyn loom_app_server::ExtensionUiBroker>>,
    ) {
        self.session
            .runtime_backend_mut()
            .set_extension_ui_broker(broker);
    }

    fn set_wake_notifier(&mut self, notifier: Arc<dyn Fn() + Send + Sync>) {
        self.session.set_wake_notifier(notifier);
    }

    fn set_child_event_sink(&mut self, sink: Arc<dyn Fn(String, AgentEvent) + Send + Sync>) {
        self.session.set_child_event_sink(sink);
    }

    fn set_child_event_serializer(
        &mut self,
        serializer: Arc<dyn loom_app_server::ChildEventSerializer>,
    ) {
        self.session.set_child_event_serializer(serializer);
    }

    fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
        self.session.runtime_backend_mut().take_wake_inputs()
    }

    fn set_user_input_pending_flag(&mut self, flag: Arc<std::sync::atomic::AtomicBool>) {
        self.session
            .runtime_backend_mut()
            .set_user_input_pending_flag(flag);
    }

    fn take_extension_state_updates(&mut self) -> Vec<ExtensionStateSnapshot> {
        self.session
            .runtime_backend_mut()
            .take_extension_state_updates()
    }

    fn client_ui_state(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        let (descriptors, render_descriptors) = self.session.runtime_backend().client_ui_state();
        self.merged_ui_state(descriptors, render_descriptors)
    }

    fn take_ui_descriptor_updates(
        &mut self,
    ) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
        let runtime_update = self
            .session
            .runtime_backend_mut()
            .take_ui_descriptor_updates();
        let host = host_ui_descriptors(&self.session);
        let host_changed = host != self.last_host_descriptors;
        if runtime_update.is_none() && !host_changed {
            return None;
        }
        self.last_host_descriptors = host;
        let (descriptors, render_descriptors) = match runtime_update {
            Some(pair) => pair,
            None => self.session.runtime_backend().client_ui_state(),
        };
        Some(self.merged_ui_state(descriptors, render_descriptors))
    }

    async fn notify_settled(&mut self, reason: Option<AgentEndReason>, error: Option<LoomError>) {
        self.session
            .runtime_backend_mut()
            .notify_settled(reason, error)
            .await;
        self.session.sync_config();
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        self.session.runtime_backend().steering_handle()
    }

    fn prepare_turn_steering(&mut self) -> Box<dyn SteerSink> {
        self.session.runtime_backend_mut().prepare_turn_steering()
    }

    fn drain_undelivered_steers(&mut self) -> Vec<AgentInput> {
        self.session
            .runtime_backend_mut()
            .drain_undelivered_steers()
    }

    fn session_info(&self) -> SessionInfo {
        let mut info = self.session.runtime_backend().session_info();
        info.metadata.insert(
            "thinking_levels".to_string(),
            json!(crate::commands::THINKING_LEVELS),
        );
        if let Some(child) = latest_child_session_id(&self.session) {
            info.metadata
                .insert("side_panel".to_string(), json!({"session_id": child}));
        }
        info
    }

    fn context_window(&self) -> Option<u64> {
        self.session.runtime_backend().context_window()
    }

    fn context_usage(&self) -> Option<ContextUsage> {
        self.session.runtime_backend().context_usage()
    }

    async fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        let result = self
            .session
            .runtime_backend_mut()
            .set_thinking_level(level)
            .await;
        self.session.sync_config();
        result
    }

    fn approval_recorder(&self) -> Option<Arc<dyn ApprovalRecorder>> {
        self.session.runtime_backend().approval_recorder()
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.session.apply_pending_approvals_checked()?;
        let result = self
            .session
            .runtime_backend_mut()
            .run_turn(input, cancel, on_event)
            .await;
        self.session.sync_config();
        result
    }

    async fn run_wake_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.session.apply_pending_approvals_checked()?;
        let result = self
            .session
            .runtime_backend_mut()
            .run_wake_turn(input, cancel, on_event)
            .await;
        self.session.sync_config();
        result
    }

    fn reload_extensions(&mut self) -> bool {
        let result = self.session.runtime_backend_mut().reload_extensions();
        self.session.sync_config();
        result
    }

    fn resource_diagnostics(&self) -> Vec<ResourceDiagnosticInfo> {
        self.session.runtime_backend().resource_diagnostics()
    }

    async fn compact(&mut self) -> Result<bool, LoomError> {
        let result = self.session.runtime_backend_mut().compact().await;
        self.session.sync_config();
        result
    }

    fn usage_summary(&self) -> Option<SessionUsageSummary> {
        let mut summary = self.session.runtime_backend().usage_summary()?;
        if let Ok(report) = self.session.cost_report()
            && report.priced
        {
            summary.cost_usd = Some(report.total_usd);
        }
        Some(summary)
    }

    fn models(&self) -> Vec<ModelSummary> {
        self.session.runtime_backend().models()
    }

    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        let result = self.session.runtime_backend_mut().set_model(model).await;
        self.session.sync_config();
        result
    }

    async fn set_permission_mode(&mut self, mode: &str) -> Result<(), LoomError> {
        let result = self
            .session
            .runtime_backend_mut()
            .set_permission_mode(mode)
            .await;
        self.session.sync_config();
        result
    }

    async fn fork(&mut self, from_entry_id: Option<String>) -> Result<(), LoomError> {
        let result = self.session.runtime_backend_mut().fork(from_entry_id).await;
        self.session.sync_config();
        result
    }

    async fn switch_leaf(
        &mut self,
        entry_id: &str,
        summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        let result = self
            .session
            .runtime_backend_mut()
            .switch_leaf(entry_id, summarize)
            .await;
        self.session.sync_config();
        result
    }

    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        Ok(self.session.command_infos())
    }

    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<String, LoomError> {
        self.session.run_command(name, arguments).await
    }

    async fn list_extensions(
        &mut self,
        _session_id: &str,
    ) -> Result<(u64, Vec<ExtensionInfo>), LoomError> {
        Ok(self.session.extension_infos())
    }

    async fn plan(&mut self, active: Option<bool>) -> Result<PlanState, LoomError> {
        let result = self.session.runtime_backend_mut().plan(active).await;
        self.session.sync_config();
        result
    }
}

/// Builds the backend factory used by `serve`: creates new sessions or
/// resumes persisted ones in `workspace` under the layered config.
pub fn app_server_factory(
    workspace: PathBuf,
    config: Config,
    provider_override: Option<Arc<dyn ModelProvider>>,
) -> BackendFactory {
    app_server_factory_with_options(
        workspace,
        config,
        provider_override,
        crate::session::SessionOptions::default(),
    )
}

/// Backend factory variant using injected session options (stores, config
/// dir, model catalog, resource loader, event sink, clock, credentials).
pub fn app_server_factory_with_options(
    workspace: PathBuf,
    config: Config,
    provider_override: Option<Arc<dyn ModelProvider>>,
    options: crate::session::SessionOptions,
) -> BackendFactory {
    use crate::session::services::{catalog_for_options, options_api_key_store};
    Arc::new(move |request: BackendRequest| {
        if let Some(cwd) = &request.cwd
            && !cwd_matches(cwd, &workspace)
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "session cwd `{cwd}` does not match the server workspace `{}`",
                    workspace.display()
                ),
            ));
        }
        let mut session_config = config.clone();
        let env_store = options_api_key_store(&options);
        let catalog = catalog_for_options(&session_config, &options);
        if let Some(provider) = &provider_override {
            if let Some(model) = &request.model
                && catalog.get(model).is_none()
            {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("unknown model: {model}"),
                ));
            }
            if let Some(model) = &request.model {
                session_config.model = Some(model.clone());
            }
            let session = match request.session_id {
                Some(session_id) if request.model.is_some() => {
                    CodingSession::resume_with_provider_explicit_model_and_options(
                        workspace.clone(),
                        session_config,
                        &session_id,
                        provider.clone(),
                        options.clone(),
                    )
                }
                Some(session_id) => CodingSession::resume_with_provider_and_options(
                    workspace.clone(),
                    session_config,
                    &session_id,
                    provider.clone(),
                    options.clone(),
                ),
                None => CodingSession::new_with_options(
                    workspace.clone(),
                    session_config,
                    provider.clone(),
                    options.clone(),
                ),
            }
            .map_err(map_missing_session)?;
            return Ok(Box::new(CodingSessionBackend::new(session)));
        }
        // Real providers are built by CodingSession from the resolved model so
        // set_model and persisted ModelChange select the matching adapter.
        let resolved = crate::session::resolve_requested_model_with_env(
            &mut session_config,
            &catalog,
            request.model.as_deref(),
            &|key| env_store.get(key),
        )?;
        let session = match request.session_id {
            Some(session_id) if request.model.is_some() => {
                CodingSession::resume_with_config_and_resolved_explicit_model_and_options(
                    workspace.clone(),
                    session_config,
                    &session_id,
                    resolved,
                    options.clone(),
                )
            }
            Some(session_id) => CodingSession::resume_with_config_and_resolved_and_options(
                workspace.clone(),
                session_config,
                &session_id,
                resolved,
                options.clone(),
            ),
            None => CodingSession::new_with_config_and_resolved_and_options(
                workspace.clone(),
                session_config,
                resolved,
                options.clone(),
            ),
        }
        .map_err(map_missing_session)?;
        Ok(Box::new(CodingSessionBackend::new(session)))
    })
}

fn map_missing_session(error: LoomError) -> LoomError {
    if error.kind == ErrorKind::Session && error.message.starts_with("session not found") {
        LoomError::new(ErrorKind::NotFound, error.message)
    } else {
        error
    }
}

/// A session's requested working directory must name the server workspace.
fn cwd_matches(cwd: &str, workspace: &std::path::Path) -> bool {
    let requested = std::path::Path::new(cwd);
    if requested == workspace {
        return true;
    }
    match (
        std::fs::canonicalize(requested),
        std::fs::canonicalize(workspace),
    ) {
        (Ok(requested), Ok(workspace)) => requested == workspace,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use loom_core::{
        InteractionKind, PendingInteraction, PermissionDecision, PermissionMode, PermissionRequest,
        ToolAnnotations,
    };
    use loom_policy::PermissionRule;
    use serde_json::json;
    use tempfile::tempdir;

    use crate::config::Config;
    use crate::host::CodingApprovalRecorder;
    use crate::session::{CodingSession, SessionOptions};

    fn approval_request(tool: &str, arguments: serde_json::Value) -> PermissionRequest {
        PermissionRequest::new(
            "call-1",
            tool,
            arguments,
            PermissionMode::new("default"),
            false,
        )
    }

    #[test]
    fn recorder_persists_rule_queues_it_and_matches_requests() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("nested").join("config.toml");
        let pending_rules = Arc::new(Mutex::new(Vec::new()));
        let recorder = CodingApprovalRecorder::new(config_path.clone(), pending_rules.clone());
        let interaction = PendingInteraction::tool_approval(
            "int-1",
            "call-1",
            "write",
            json!({"path": "src/a.rs"}),
            None,
        )
        .with_tool_annotations(ToolAnnotations::default().with_file_edit_hint(true));
        let matcher = recorder.remember_tool_approval(&interaction).unwrap();
        assert!(matcher.matches(&approval_request("write", json!({"path": "./src/a.rs"}))));
        assert!(!matcher.matches(&approval_request("write", json!({"path": "src/b.rs"}))));
        assert!(!matcher.matches(&approval_request("read", json!({"path": "src/a.rs"}))));

        let rule = PermissionRule::new("write", PermissionDecision::allow())
            .with_path("src/a.rs")
            .with_source(loom_policy::RuleSource::Grant);
        assert_eq!(*pending_rules.lock().unwrap(), vec![rule.clone()]);
        let persisted = Config::load_file(&config_path).unwrap().unwrap();
        assert_eq!(persisted.permissions.rules.len(), 1);
        assert_eq!(persisted.permissions.rules[0].action, "allow");
        assert_eq!(persisted.permissions.rules[0].tool, "write");
        assert_eq!(
            persisted.permissions.rules[0].path.as_deref(),
            Some("src/a.rs")
        );

        // Repeating the same approval does not duplicate the queued or
        // persisted rule.
        recorder.remember_tool_approval(&interaction).unwrap();
        assert_eq!(*pending_rules.lock().unwrap(), vec![rule]);
        let persisted = Config::load_file(&config_path).unwrap().unwrap();
        assert_eq!(persisted.permissions.rules.len(), 1);
    }

    #[test]
    fn recorder_failure_does_not_queue_rule() {
        let dir = tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "not a directory").unwrap();
        let pending_rules = Arc::new(Mutex::new(Vec::new()));
        let recorder =
            CodingApprovalRecorder::new(blocker.join("config.toml"), pending_rules.clone());
        let interaction = PendingInteraction::tool_approval(
            "int-1",
            "call-1",
            "bash",
            json!({"command": "ls"}),
            None,
        )
        .with_tool_annotations(ToolAnnotations::default().with_shell_command_arg("command"));
        let error = recorder
            .remember_tool_approval(&interaction)
            .err()
            .expect("recorder error");
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(pending_rules.lock().unwrap().is_empty());
    }

    #[test]
    fn recorder_rejects_non_tool_interactions() {
        let dir = tempdir().unwrap();
        let recorder = CodingApprovalRecorder::new(
            dir.path().join("config.toml"),
            Arc::new(Mutex::new(Vec::new())),
        );
        let interaction = PendingInteraction::user_input("int-1", "which file?");
        let error = recorder
            .remember_tool_approval(&interaction)
            .err()
            .expect("recorder error");
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(!dir.path().join("config.toml").exists());
    }

    #[test]
    fn session_applies_pending_approval_rules_once() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = Config {
            model: Some("test-model".to_string()),
            provider: Some("openai".to_string()),
            ..Config::default()
        };
        config.models.insert(
            "test-model".to_string(),
            crate::config::ModelOverride {
                provider: Some("openai".to_string()),
                context_window: None,
                max_output_tokens: None,
                ..Default::default()
            },
        );
        let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![]));
        let session = CodingSession::new_with_provider(&workspace, config, provider).unwrap();
        let rule = PermissionRule::new("write", PermissionDecision::allow())
            .with_path("src/a.rs")
            .with_source(loom_policy::RuleSource::Grant);
        session
            .pending_approval_rules()
            .lock()
            .unwrap()
            .push(rule.clone());
        let mut session = session;
        assert_eq!(session.apply_pending_approval_rules(), 1);
        assert!(session.permission_rules().contains(&rule));
        assert_eq!(session.apply_pending_approval_rules(), 0);
        session
            .pending_approval_rules()
            .lock()
            .unwrap()
            .push(rule.clone());
        assert_eq!(session.apply_pending_approval_rules(), 0);
        assert_eq!(
            session
                .permission_rules()
                .iter()
                .filter(|existing| **existing == rule)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn backend_approval_recorder_drains_before_turns_and_wake_turns() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = Config {
            model: Some("test-model".to_string()),
            provider: Some("openai".to_string()),
            permission_mode: Some("default".to_string()),
            ..Config::default()
        };
        config.models.insert(
            "test-model".to_string(),
            crate::config::ModelOverride {
                provider: Some("openai".to_string()),
                context_window: None,
                max_output_tokens: None,
                ..Default::default()
            },
        );
        let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![
            vec![loom_core::ModelEvent::Message(
                loom_core::Message::assistant_text("turn"),
            )],
            vec![loom_core::ModelEvent::Message(
                loom_core::Message::assistant_text("wake"),
            )],
        ]));
        let options = SessionOptions::new().with_config_dir(dir.path().join("config"));
        let mut session =
            CodingSession::new_with_options(&workspace, config, provider, options).unwrap();
        session.set_user_config_path(config_path.clone());
        let mut backend = CodingSessionBackend::new(session);
        let recorder = backend.approval_recorder().expect("recorder");
        let interaction = PendingInteraction::tool_approval(
            "int-1",
            "call-1",
            "write",
            json!({"path": "src/a.rs"}),
            None,
        )
        .with_tool_annotations(ToolAnnotations::default().with_file_edit_hint(true));
        recorder.remember_tool_approval(&interaction).unwrap();

        let mut events = Vec::new();
        backend
            .run_turn(
                AgentInput::text("hello"),
                CancellationToken::new(),
                &mut |event| events.push(event.clone()),
            )
            .await
            .unwrap();
        let rule = PermissionRule::new("write", PermissionDecision::allow())
            .with_path("src/a.rs")
            .with_source(loom_policy::RuleSource::Grant);
        assert!(
            backend.session().permission_rules().contains(&rule),
            "turn must apply queued approval rules first"
        );
        assert!(config_path.exists());

        let interaction2 = PendingInteraction::tool_approval(
            "int-2",
            "call-2",
            "edit",
            json!({"path": "src/b.rs"}),
            None,
        )
        .with_tool_annotations(ToolAnnotations::default().with_file_edit_hint(true));
        recorder.remember_tool_approval(&interaction2).unwrap();
        backend
            .run_wake_turn(
                AgentInput::text("wake"),
                CancellationToken::new(),
                &mut |event| events.push(event.clone()),
            )
            .await
            .unwrap();
        let edit_rule = PermissionRule::new("edit", PermissionDecision::allow())
            .with_path("src/b.rs")
            .with_source(loom_policy::RuleSource::Grant);
        assert!(
            backend.session().permission_rules().contains(&edit_rule),
            "wake turn must apply queued approval rules first"
        );
        assert!(matches!(
            interaction.kind,
            InteractionKind::ToolApproval { .. }
        ));
    }

    #[tokio::test]
    async fn backend_propagates_wake_notifier_and_child_event_sinks_to_notifications() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = Config {
            model: Some("test-model".to_string()),
            provider: Some("openai".to_string()),
            ..Config::default()
        };
        config.models.insert(
            "test-model".to_string(),
            crate::config::ModelOverride {
                provider: Some("openai".to_string()),
                context_window: None,
                max_output_tokens: None,
                ..Default::default()
            },
        );
        let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![]));
        let options = SessionOptions::new().with_config_dir(dir.path().join("config"));
        let session =
            CodingSession::new_with_options(&workspace, config, provider, options).unwrap();
        let mut backend = CodingSessionBackend::new(session);

        let wake_hits = Arc::new(AtomicUsize::new(0));
        let wake_counter = wake_hits.clone();
        backend.set_wake_notifier(Arc::new(move || {
            wake_counter.fetch_add(1, Ordering::SeqCst);
        }));
        let child_hits = Arc::new(Mutex::new(Vec::new()));
        let child_sink_hits = child_hits.clone();
        backend.set_child_event_sink(Arc::new(move |child_id, _event| {
            child_sink_hits.lock().unwrap().push(child_id);
        }));
        let serializer_hits = Arc::new(AtomicUsize::new(0));
        struct CountingSerializer(Arc<AtomicUsize>);
        impl loom_app_server::ChildEventSerializer for CountingSerializer {
            fn serialize(&self, run: &mut dyn FnMut()) {
                self.0.fetch_add(1, Ordering::SeqCst);
                run();
            }
        }
        backend.set_child_event_serializer(Arc::new(CountingSerializer(serializer_hits.clone())));

        let session_id = backend.session().session_id().to_string();
        let notifications = backend.session().notifications().clone();
        notifications
            .deliver(
                &session_id,
                loom_session::SubagentNotificationKind::Completed,
                "child-1",
                None,
                "done",
            )
            .unwrap();
        assert_eq!(wake_hits.load(Ordering::SeqCst), 1);
        notifications.emit_child_event("child-1", &AgentEvent::AgentStart);
        assert_eq!(*child_hits.lock().unwrap(), vec!["child-1".to_string()]);
        notifications.serialize_child_event(|| {});
        assert_eq!(serializer_hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn factory_validates_requested_cwd_against_workspace() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let other = dir.path().join("elsewhere");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let mut config = Config {
            model: Some("test-model".to_string()),
            provider: Some("openai".to_string()),
            ..Config::default()
        };
        config.models.insert(
            "test-model".to_string(),
            crate::config::ModelOverride {
                provider: Some("openai".to_string()),
                context_window: None,
                max_output_tokens: None,
                ..Default::default()
            },
        );
        let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![]));
        let factory = app_server_factory(workspace.clone(), config, Some(provider));
        let error = factory(BackendRequest {
            session_id: None,
            model: None,
            cwd: Some(other.to_string_lossy().into_owned()),
            capabilities: loom_app_server::BackendCapabilities::default(),
        })
        .err()
        .expect("cwd outside workspace must be rejected");
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("does not match"),
            "{}",
            error.message
        );
        let backend = factory(BackendRequest {
            session_id: None,
            model: None,
            cwd: Some(workspace.to_string_lossy().into_owned()),
            capabilities: loom_app_server::BackendCapabilities::default(),
        })
        .expect("matching cwd is accepted");
        drop(backend);
    }
}
