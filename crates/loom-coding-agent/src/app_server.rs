use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ApprovalRecorder, BackendFactory, BackendRequest, ChildEventSerializer, ExtensionUiBroker,
    PlanState, RememberedApproval, SessionBackend, SteerSink, WakeInput,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, InteractionKind,
    LoomError, ModelProvider, PendingInteraction, PermissionBroker, PermissionMode,
    PermissionRequest, UserInputBroker,
};
use loom_policy::PermissionRule;
use loom_protocol::results::{CommandInfo, ExtensionInfo, ModelSummary};
use loom_protocol::{
    ContextUsage, ExtensionStateSnapshot, SessionInfo, SessionPlanState, SessionUsageSummary,
};
use loom_session::SessionStore;

use crate::config::{self, Config};
use crate::session::{CodingSession, SteerHandle};

struct SessionSteerSink(SteerHandle);

impl SteerSink for SessionSteerSink {
    fn steer(&self, input: AgentInput) {
        self.0.steer(input);
    }
}

struct PermissionRuleMatcher(PermissionRule);

impl RememberedApproval for PermissionRuleMatcher {
    fn matches(&self, request: &PermissionRequest) -> bool {
        self.0.matches(request)
    }
}

/// Persists always-allow approvals into the user config and queues the rule
/// for the next run so the running backend lock is not required to remember
/// the approval.
struct CodingApprovalRecorder {
    user_config_path: PathBuf,
    pending_rules: Arc<Mutex<Vec<PermissionRule>>>,
}

impl ApprovalRecorder for CodingApprovalRecorder {
    fn remember_tool_approval(
        &self,
        interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        let InteractionKind::ToolApproval {
            tool_name,
            arguments,
            annotations,
            ..
        } = &interaction.kind
        else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "only tool approvals can be remembered",
            ));
        };
        let rule = crate::permission::always_allow_rule(tool_name, arguments, annotations);
        let mut pending = self
            .pending_rules
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Repeated decisions in one runtime must not append duplicate rules to
        // the user config file.
        if !pending.contains(&rule) {
            config::append_permission_rule(&self.user_config_path, &rule)?;
            pending.push(rule.clone());
        }
        drop(pending);
        Ok(Arc::new(PermissionRuleMatcher(rule)))
    }
}

fn protocol_ui_slot(slot: loom_ext::UiSlot) -> loom_protocol::ui_descriptors::UiSlot {
    use loom_protocol::ui_descriptors::UiSlot as Wire;
    match slot {
        loom_ext::UiSlot::Status => Wire::Status,
        loom_ext::UiSlot::Widget => Wire::Widget,
        loom_ext::UiSlot::Header => Wire::Header,
        loom_ext::UiSlot::Footer => Wire::Footer,
        loom_ext::UiSlot::Toast => Wire::Toast,
    }
}

fn protocol_ui_descriptor(
    descriptor: loom_ext::UiDescriptor,
) -> loom_protocol::ui_descriptors::UiDescriptor {
    use loom_protocol::ui_descriptors::UiDescriptorLevel as WireLevel;
    loom_protocol::ui_descriptors::UiDescriptor {
        extension: descriptor.extension,
        id: descriptor.id,
        slot: protocol_ui_slot(descriptor.slot),
        text: descriptor.text,
        title: descriptor.title,
        detail: descriptor.detail,
        level: descriptor.level.map(|level| match level {
            loom_ext::UiDescriptorLevel::Info => WireLevel::Info,
            loom_ext::UiDescriptorLevel::Warning => WireLevel::Warning,
            loom_ext::UiDescriptorLevel::Error => WireLevel::Error,
            loom_ext::UiDescriptorLevel::Success => WireLevel::Success,
        }),
        progress: descriptor.progress.map(|progress| {
            loom_protocol::ui_descriptors::UiDescriptorProgress {
                current: progress.current,
                total: progress.total,
            }
        }),
        custom_type: descriptor.custom_type,
        ephemeral: descriptor.ephemeral,
    }
}

fn protocol_ui_render_descriptor(
    descriptor: loom_ext::UiRenderDescriptor,
) -> loom_protocol::ui_descriptors::UiRenderDescriptor {
    use loom_protocol::ui_descriptors::UiRenderKind as Wire;
    let kind = match descriptor.kind {
        loom_ext::UiRenderKind::Message => Wire::Message,
        loom_ext::UiRenderKind::Entry => Wire::Entry,
        loom_ext::UiRenderKind::Tool => Wire::Tool,
    };
    loom_protocol::ui_descriptors::UiRenderDescriptor {
        extension: descriptor.extension,
        kind,
        custom_type: descriptor.custom_type,
        fallback_text: descriptor.fallback_text,
        title: descriptor.title,
        label: descriptor.label,
        accent: descriptor.accent,
        structured_content: descriptor.structured_content,
    }
}

fn protocol_ui_state(
    (descriptors, render_descriptors): (
        Vec<loom_ext::UiDescriptor>,
        Vec<loom_ext::UiRenderDescriptor>,
    ),
) -> (
    Vec<loom_protocol::ui_descriptors::UiDescriptor>,
    Vec<loom_protocol::ui_descriptors::UiRenderDescriptor>,
) {
    (
        descriptors
            .into_iter()
            .map(protocol_ui_descriptor)
            .collect(),
        render_descriptors
            .into_iter()
            .map(protocol_ui_render_descriptor)
            .collect(),
    )
}

/// Adapts [`CodingSession`] to the app-server's [`SessionBackend`] contract.
pub struct CodingSessionBackend {
    session: CodingSession,
}

impl CodingSessionBackend {
    pub fn new(session: CodingSession) -> Self {
        Self { session }
    }

    pub fn session(&self) -> &CodingSession {
        &self.session
    }

    pub fn into_session(self) -> CodingSession {
        self.session
    }
}

/// Maps a model catalog to the protocol `model/list` summary shape.
pub fn model_list_summaries(catalog: &loom_providers::ModelCatalog) -> Vec<ModelSummary> {
    catalog
        .iter()
        .map(|info| ModelSummary {
            id: info.id.clone(),
            provider: info.provider.clone(),
            context_window: info.effective.context_window,
            max_output_tokens: info.effective.max_output_tokens,
        })
        .collect()
}

#[async_trait]
impl SessionBackend for CodingSessionBackend {
    fn session_id(&self) -> String {
        self.session.session_id().to_string()
    }

    fn model(&self) -> Option<String> {
        Some(self.session.model().to_string())
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.session.store()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.session.set_permission_broker(broker);
    }

    fn set_user_input_broker(&mut self, broker: Option<Arc<dyn UserInputBroker>>) {
        self.session.set_user_input_broker(broker);
    }

    fn set_extension_ui_broker(&mut self, broker: Option<Arc<dyn ExtensionUiBroker>>) {
        self.session.set_extension_ui_broker(broker);
    }

    fn set_wake_notifier(&mut self, notifier: Arc<dyn Fn() + Send + Sync>) {
        self.session.set_wake_notifier(notifier);
    }

    fn set_child_event_sink(&mut self, sink: Arc<dyn Fn(String, AgentEvent) + Send + Sync>) {
        self.session.set_child_event_sink(sink);
    }

    fn set_child_event_serializer(&mut self, serializer: Arc<dyn ChildEventSerializer>) {
        self.session.set_child_event_serializer(serializer);
    }

    fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
        self.session.take_wake_inputs()
    }

    fn set_user_input_pending_flag(&mut self, flag: Arc<AtomicBool>) {
        self.session.set_extension_user_input_pending_flag(flag);
    }

    fn take_extension_state_updates(&mut self) -> Vec<ExtensionStateSnapshot> {
        self.session.take_extension_state_updates()
    }

    fn client_ui_state(
        &self,
    ) -> (
        Vec<loom_protocol::ui_descriptors::UiDescriptor>,
        Vec<loom_protocol::ui_descriptors::UiRenderDescriptor>,
    ) {
        protocol_ui_state(self.session.ui_descriptor_state())
    }

    fn take_ui_descriptor_updates(
        &mut self,
    ) -> Option<(
        Vec<loom_protocol::ui_descriptors::UiDescriptor>,
        Vec<loom_protocol::ui_descriptors::UiRenderDescriptor>,
    )> {
        self.session
            .take_ui_descriptor_updates()
            .map(protocol_ui_state)
    }

    async fn notify_settled(&mut self, reason: Option<AgentEndReason>, error: Option<LoomError>) {
        if let Err(control) = self.session.process_extension_control_requests().await {
            tracing::warn!(
                error = %control,
                "extension session control request failed before settled dispatch"
            );
        }
        let trigger = self.session.extension_runtime().last_trigger();
        let _ = self.session.dispatch_settled(&trigger, reason, error).await;
        if let Err(control) = self.session.process_extension_control_requests().await {
            tracing::warn!(
                error = %control,
                "extension session control request failed after settled dispatch"
            );
        }
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(SessionSteerSink(self.session.steering_handle()))
    }

    fn session_info(&self) -> SessionInfo {
        let mut info = SessionInfo::default();
        info.model = Some(self.session.model().to_string());
        info.permission_mode = Some(self.session.permission_mode().as_str().to_string());
        info.thinking_level = self.session.thinking_level().map(str::to_string);
        info.plan = Some(SessionPlanState {
            active: self.session.is_plan_mode(),
            contents: self.session.plan_contents(),
        });
        info
    }

    fn context_window(&self) -> Option<u64> {
        Some(self.session.info().effective.context_window as u64)
    }

    fn context_usage(&self) -> Option<ContextUsage> {
        let session = self.session.load_session().ok()?;
        let usage = loom_session::latest_usage(&session).ok()??;
        let context_window = self.context_window()?;
        Some(ContextUsage {
            prompt_tokens: usage.prompt_tokens(),
            context_window,
        })
    }

    async fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        self.session.set_thinking_level(level)
    }

    fn approval_recorder(&self) -> Option<Arc<dyn ApprovalRecorder>> {
        Some(Arc::new(CodingApprovalRecorder {
            user_config_path: self.session.user_config_path().to_path_buf(),
            pending_rules: self.session.pending_approval_rules(),
        }))
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        // `CodingSession::run_turn` takes a plain `&mut dyn FnMut(&AgentEvent)`;
        // the wrapper re-borrows each event for the HRTB callback so lifetimes
        // stay local to this call.
        let mut forward = |event: &AgentEvent| on_event(event);
        self.session.run_turn(input, cancel, &mut forward).await
    }

    async fn run_wake_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let mut forward = |event: &AgentEvent| on_event(event);
        self.session
            .run_wake_turn(input, cancel, &mut forward)
            .await
    }

    fn reload_extensions(&mut self) -> bool {
        self.session.reload_extensions()
    }

    async fn compact(&mut self) -> Result<bool, LoomError> {
        self.session
            .compact(true)
            .await
            .map(|entry| entry.is_some())
    }

    fn usage_summary(&self) -> Option<SessionUsageSummary> {
        let report = self.session.cost_report().ok()?;
        let mut summary = SessionUsageSummary {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            cost_usd: None,
        };
        for model in &report.models {
            summary.input_tokens += model.input_tokens;
            summary.output_tokens += model.output_tokens;
            summary.cache_read_input_tokens += model.cache_read_input_tokens;
            summary.cache_creation_input_tokens += model.cache_creation_input_tokens;
        }
        if report.priced {
            summary.cost_usd = Some(report.total_usd);
        }
        Some(summary)
    }

    fn models(&self) -> Vec<ModelSummary> {
        self.session
            .model_infos()
            .into_iter()
            .map(|info| ModelSummary {
                id: info.id,
                provider: info.provider,
                context_window: info.effective.context_window,
                max_output_tokens: info.effective.max_output_tokens,
            })
            .collect()
    }

    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        if !self
            .session
            .model_infos()
            .iter()
            .any(|info| info.id == model)
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown model: {model}"),
            ));
        }
        self.session.switch_model(model)
    }

    async fn set_permission_mode(&mut self, mode: &str) -> Result<(), LoomError> {
        if !PermissionMode::BUILTIN_MODES.contains(&mode) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown permission mode: {mode}"),
            ));
        }
        self.session.set_permission_mode(PermissionMode::new(mode))
    }

    async fn fork(&mut self, from_entry_id: Option<String>) -> Result<(), LoomError> {
        let entry_id = match from_entry_id {
            Some(entry_id) => entry_id,
            None => self
                .session
                .load_session()?
                .leaf
                .ok_or_else(|| LoomError::session("session has no leaf to fork"))?,
        };
        self.session.fork(&entry_id).await?;
        Ok(())
    }

    async fn switch_leaf(
        &mut self,
        entry_id: &str,
        summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        self.session.switch_leaf(entry_id, summarize).await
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
        if let Some(active) = active {
            self.session.set_plan_mode(active);
        }
        Ok(PlanState {
            active: self.session.is_plan_mode(),
            contents: self.session.plan_contents(),
        })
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
            return Ok(Box::new(CodingSessionBackend { session }));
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
        Ok(Box::new(CodingSessionBackend { session }))
    })
}

fn map_missing_session(error: LoomError) -> LoomError {
    if error.kind == ErrorKind::Session && error.message.starts_with("session not found") {
        LoomError::new(ErrorKind::NotFound, error.message)
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::{PermissionDecision, PermissionRequest, ToolAnnotations};
    use serde_json::json;
    use tempfile::tempdir;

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
        let recorder = CodingApprovalRecorder {
            user_config_path: config_path.clone(),
            pending_rules: pending_rules.clone(),
        };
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

        let rule = PermissionRule::new("write", PermissionDecision::allow()).with_path("src/a.rs");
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
        let recorder = CodingApprovalRecorder {
            user_config_path: blocker.join("config.toml"),
            pending_rules: pending_rules.clone(),
        };
        let interaction = PendingInteraction::tool_approval(
            "int-1",
            "call-1",
            "bash",
            json!({"command": "ls"}),
            None,
        );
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
        let recorder = CodingApprovalRecorder {
            user_config_path: dir.path().join("config.toml"),
            pending_rules: Arc::new(Mutex::new(Vec::new())),
        };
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
        let rule = PermissionRule::new("write", PermissionDecision::allow()).with_path("src/a.rs");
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
}
