//! Single-owner child session backend and lock-free model-switch handles.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use loom_app_server::{
    CommandFacet, ControlFacet, ModelSwitchHandle, ModelSwitchOutcome, SessionBackend, SteerSink,
    SubsessionControl,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError, ModelProvider,
    ModelSwitchSlot, PendingModelSwitch, PermissionBroker, UserInputBroker,
};
use loom_protocol::SessionInfo;
use loom_protocol::params::StreamingBehavior;
use loom_protocol::results::{CancelStatus, CommandInfo, ModelSummary, SessionPromptResult};
use loom_protocol::subsession::SubsessionDescriptor;
use loom_providers::ModelCatalog;
use loom_session::{EntryKind, SessionStore};
use loom_subagent::{
    ChildPhase, ChildRunSpec, ChildState, PauseReason, SendInputOutcome, SubagentDefinition,
    is_agent_input_empty, split_agent_input,
};

use crate::config::Config;
use crate::session::SessionServices;
use crate::subagent::{SubagentHost, child_metadata};

use super::registry::{
    SubagentHostRegistry, build_subsession_descriptor, emit_subsession_updated,
    latest_model_identity, persisted_child_ids_in_spawn_order, persisted_child_status,
};

fn is_child_killed(
    store: &dyn SessionStore,
    host: Option<&SubagentHost>,
    parent_session_id: &str,
    child_session_id: &str,
) -> bool {
    if let Some(host) = host
        && let Some(status) = host.runtime().child_status(child_session_id)
    {
        return status.state.is_killed();
    }
    persisted_child_status(store, parent_session_id, child_session_id).as_deref() == Some("killed")
}

fn session_killed_error(child_session_id: &str) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("child session `{child_session_id}` has been killed"),
    )
    .with_details(serde_json::json!({ "reason": "session_killed" }))
}

fn resolve_model_provider(
    model_id: &str,
    explicit_provider: Option<&str>,
    config: &Config,
    catalog: &ModelCatalog,
    services: &SessionServices,
    provider_override: Option<&Arc<dyn ModelProvider>>,
) -> Result<
    (
        Arc<dyn ModelProvider>,
        loom_core::ModelParams,
        String,
        String,
    ),
    LoomError,
> {
    let runtime = config.runtime_config();
    let active_provider = config
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|provider| !provider.is_empty());
    let info = loom_runtime::resolve_catalog_model_info_with_provider(
        &runtime,
        catalog,
        active_provider,
        model_id,
        explicit_provider,
    )
    .ok_or_else(|| {
        let display = match explicit_provider {
            Some(provider) => format!("{provider}/{model_id}"),
            None => model_id.to_string(),
        };
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!("unknown model: {display}"),
        )
    })?;
    let provider_name = info.provider.clone();
    let resolved_model_id = info.id.clone();
    if let Some(provider) = provider_override {
        return Ok((
            Arc::clone(provider),
            config.params.clone(),
            provider_name,
            resolved_model_id,
        ));
    }
    let mut temp_config = config.clone();
    temp_config.model = Some(resolved_model_id.clone());
    temp_config.provider = Some(provider_name.clone());
    let api_keys = services.api_key_store();
    let resolved =
        crate::session::resolve_explicit_model_with_env(&temp_config, catalog, &|key| {
            if key == "LOOM_PROVIDER" {
                None
            } else {
                api_keys.get(key)
            }
        })?;
    let request = crate::config::ProviderBuildRequest::from_keys(api_keys.as_ref())
        .with_header_hook(Some(services.header_hook()))
        .with_factory(services.provider_factory());
    let provider = crate::config::build_provider(&temp_config, &resolved, request)?;
    Ok((provider, resolved.params, resolved.provider, resolved.model))
}

/// Shared store, config, catalog, services, and optional provider override
/// passed into model-switch handles and child session backends.
#[derive(Clone)]
pub(crate) struct ModelSessionContext {
    pub(crate) store: Arc<dyn SessionStore>,
    pub(crate) config: Config,
    pub(crate) catalog: ModelCatalog,
    pub(crate) services: SessionServices,
    pub(crate) provider_override: Option<Arc<dyn ModelProvider>>,
}

/// Lock-free model-switch handle for root `CodingSessionBackend` instances.
pub struct ParentModelSwitchHandle {
    session_id: String,
    slot: ModelSwitchSlot,
    store: Arc<dyn SessionStore>,
    config: Config,
    catalog: ModelCatalog,
    services: SessionServices,
    provider_override: Option<Arc<dyn ModelProvider>>,
    running: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
}

impl ParentModelSwitchHandle {
    pub(crate) fn new(
        session_id: String,
        slot: ModelSwitchSlot,
        ctx: ModelSessionContext,
        running: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
    ) -> Self {
        Self {
            session_id,
            slot,
            store: ctx.store,
            config: ctx.config,
            catalog: ctx.catalog,
            services: ctx.services,
            provider_override: ctx.provider_override,
            running,
            paused,
        }
    }
}

impl ModelSwitchHandle for ParentModelSwitchHandle {
    fn request_model_switch(&self, model: &str) -> Result<ModelSwitchOutcome, LoomError> {
        self.request_model_switch_with_provider(model, None)
    }

    fn request_model_switch_with_provider(
        &self,
        model: &str,
        explicit_provider: Option<&str>,
    ) -> Result<ModelSwitchOutcome, LoomError> {
        let (provider, params, provider_name, resolved_model) = resolve_model_provider(
            model,
            explicit_provider,
            &self.config,
            &self.catalog,
            &self.services,
            self.provider_override.as_ref(),
        )?;
        let store = self.store.clone();
        let session_id = self.session_id.clone();
        let on_applied_provider = provider_name.clone();
        let switch = PendingModelSwitch::new(provider, &resolved_model, params).with_on_applied(
            Arc::new(move |m| {
                let _ = store.append(
                    &session_id,
                    EntryKind::ModelChange {
                        model: m.to_string(),
                        provider: Some(on_applied_provider.clone()),
                    },
                );
            }),
        );
        if self.paused.swap(false, Ordering::SeqCst) {
            self.slot.request_switch(switch);
            let _ = self.store.append(
                &self.session_id,
                EntryKind::ModelChange {
                    model: resolved_model.clone(),
                    provider: Some(provider_name.clone()),
                },
            );
            return Ok(ModelSwitchOutcome::Applied {
                model: resolved_model,
                provider: Some(provider_name),
                woke_paused: true,
            });
        }
        if self.running.load(Ordering::SeqCst) {
            self.slot.request_switch(switch);
            return Ok(ModelSwitchOutcome::Queued {
                model: resolved_model,
                provider: Some(provider_name),
            });
        }
        self.slot.request_switch(switch);
        Ok(ModelSwitchOutcome::Applied {
            model: resolved_model,
            provider: Some(provider_name),
            woke_paused: false,
        })
    }
}

struct ChildModelSwitchHandle {
    child_session_id: String,
    parent_session_id: String,
    host: Option<SubagentHost>,
    registry: SubagentHostRegistry,
    store: Arc<dyn SessionStore>,
    config: Config,
    catalog: ModelCatalog,
    services: SessionServices,
    provider_override: Option<Arc<dyn ModelProvider>>,
}

impl ModelSwitchHandle for ChildModelSwitchHandle {
    fn request_model_switch(&self, model: &str) -> Result<ModelSwitchOutcome, LoomError> {
        self.request_model_switch_with_provider(model, None)
    }

    fn request_model_switch_with_provider(
        &self,
        model: &str,
        explicit_provider: Option<&str>,
    ) -> Result<ModelSwitchOutcome, LoomError> {
        let host = self
            .host
            .clone()
            .or_else(|| self.registry.host_for_parent(&self.parent_session_id));
        if is_child_killed(
            self.store.as_ref(),
            host.as_ref(),
            &self.parent_session_id,
            &self.child_session_id,
        ) {
            return Err(session_killed_error(&self.child_session_id));
        }
        let host = host.ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "parent host for child `{}` is not loaded",
                    self.child_session_id
                ),
            )
        })?;
        let (provider, params, provider_name, resolved_model) = resolve_model_provider(
            model,
            explicit_provider,
            &self.config,
            &self.catalog,
            &self.services,
            self.provider_override.as_ref(),
        )?;
        let switch = PendingModelSwitch::new(provider, &resolved_model, params);
        match host.request_child_model_switch_with_provider(
            &self.parent_session_id,
            &self.child_session_id,
            switch,
            Some(provider_name.clone()),
        )? {
            loom_subagent::ModelSwitchOutcome::Queued => Ok(ModelSwitchOutcome::Queued {
                model: resolved_model,
                provider: Some(provider_name),
            }),
            loom_subagent::ModelSwitchOutcome::Applied => Ok(ModelSwitchOutcome::Applied {
                model: resolved_model,
                provider: Some(provider_name),
                woke_paused: false,
            }),
            loom_subagent::ModelSwitchOutcome::AppliedAndWoke => {
                if let Some(ownership) = self.registry.ownership() {
                    let desc = build_subsession_descriptor(
                        &self.child_session_id,
                        &self.parent_session_id,
                        Some(&host),
                        &self.store,
                    );
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn(async move {
                            emit_subsession_updated(Some(&ownership), desc).await;
                        });
                    }
                }
                Ok(ModelSwitchOutcome::Applied {
                    model: resolved_model,
                    provider: Some(provider_name),
                    woke_paused: true,
                })
            }
        }
    }
}

struct ChildSteerSink {
    child_session_id: String,
    parent_session_id: String,
    host: Option<SubagentHost>,
    registry: SubagentHostRegistry,
}

impl SteerSink for ChildSteerSink {
    fn steer(&self, input: AgentInput) -> bool {
        if is_agent_input_empty(&input) {
            return false;
        }
        let Some(host) = self
            .host
            .clone()
            .or_else(|| self.registry.host_for_parent(&self.parent_session_id))
        else {
            return false;
        };
        host.send_agent_input_with_steer(
            &self.parent_session_id,
            &self.child_session_id,
            input,
            true,
        )
        .is_ok()
    }
}

/// Lock-free [`SubsessionControl`] routing parent-tab DMs and stops directly
/// into the live parent [`SubagentHost`] without materializing standalone
/// child session runtimes or acquiring the parent backend lock.
pub(crate) struct CodingSubsessionControl {
    parent_session_id: String,
    host: SubagentHost,
    store: Arc<dyn SessionStore>,
    registry: Option<SubagentHostRegistry>,
}

impl CodingSubsessionControl {
    pub(crate) fn new(
        parent_session_id: String,
        host: SubagentHost,
        store: Arc<dyn SessionStore>,
        registry: Option<SubagentHostRegistry>,
    ) -> Self {
        Self {
            parent_session_id,
            host,
            store,
            registry,
        }
    }

    fn is_child_killed(&self, child_session_id: &str) -> bool {
        if let Some(status) = self.host.runtime().child_status(child_session_id) {
            return status.state.is_killed();
        }
        persisted_child_status(
            self.store.as_ref(),
            &self.parent_session_id,
            child_session_id,
        )
        .as_deref()
            == Some("killed")
    }

    async fn emit_descriptor(&self, child_session_id: &str) {
        let Some(ownership) = self.registry.as_ref().and_then(|r| r.ownership()) else {
            return;
        };
        let descriptor = build_subsession_descriptor(
            child_session_id,
            &self.parent_session_id,
            Some(&self.host),
            &self.store,
        );
        emit_subsession_updated(Some(&ownership), descriptor).await;
    }
}

#[async_trait]
impl SubsessionControl for CodingSubsessionControl {
    fn owns_subsession(&self, child_session_id: &str) -> bool {
        if self
            .host
            .runtime()
            .list_children(Some(&self.parent_session_id))
            .iter()
            .any(|child| child.child_session_id == child_session_id)
        {
            return true;
        }
        persisted_child_ids_in_spawn_order(self.store.as_ref(), &self.parent_session_id)
            .iter()
            .any(|(id, _, _)| id == child_session_id)
    }

    fn is_subsession_running(&self, child_session_id: &str) -> bool {
        self.owns_subsession(child_session_id)
            && self
                .host
                .runtime()
                .child_status(child_session_id)
                .is_some_and(|status| status.state.is_running())
    }

    async fn prompt_subsession(
        &self,
        child_session_id: &str,
        input: AgentInput,
        behavior: StreamingBehavior,
    ) -> Result<SessionPromptResult, LoomError> {
        if !self.owns_subsession(child_session_id) {
            return Err(LoomError::new(
                ErrorKind::NotFound,
                format!("session not found: {child_session_id}"),
            ));
        }
        if self.is_child_killed(child_session_id) {
            return Err(session_killed_error(child_session_id));
        }
        if is_agent_input_empty(&input) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child input must not be empty",
            ));
        }
        let steer = matches!(behavior, StreamingBehavior::Steer);
        let outcome = self.host.send_agent_input_with_steer(
            &self.parent_session_id,
            child_session_id,
            input,
            steer,
        )?;
        let queued = matches!(
            outcome,
            SendInputOutcome::Steered | SendInputOutcome::Queued
        );
        if outcome == SendInputOutcome::Resumed {
            self.emit_descriptor(child_session_id).await;
        }
        Ok(SessionPromptResult {
            turn_id: None,
            queued,
        })
    }

    async fn cancel_subsession(&self, child_session_id: &str) -> Result<CancelStatus, LoomError> {
        if !self.owns_subsession(child_session_id) {
            return Err(LoomError::new(
                ErrorKind::NotFound,
                format!("session not found: {child_session_id}"),
            ));
        }
        let is_running = self
            .host
            .runtime()
            .child_status(child_session_id)
            .is_some_and(|status| status.state.is_running());
        if !is_running {
            return Ok(CancelStatus::NoActiveTurn);
        }
        match self
            .host
            .stop_subagent_from(&self.parent_session_id, child_session_id)
        {
            Ok(()) => {
                self.emit_descriptor(child_session_id).await;
                Ok(CancelStatus::Cancelling)
            }
            Err(error)
                if error.message.contains("is not running")
                    || error
                        .details
                        .as_ref()
                        .and_then(|details| details.get("reason"))
                        .and_then(|reason| reason.as_str())
                        == Some("session_killed") =>
            {
                Ok(CancelStatus::NoActiveTurn)
            }
            Err(error) => Err(error),
        }
    }
}

/// Single-owner app-server [`SessionBackend`] for a child session.
///
/// Guarantees child RPCs (`session/subscribe`, `session/prompt`,
/// `session/cancel`, `session/set_model`, `interaction/resolve`) always execute
/// under the child's narrowed `ChildExecutionSpec`/tools/permissions/worktree
/// via the owning parent [`SubagentHost`], never as a root `CodingSession`.
pub struct ChildCodingSessionBackend {
    child_session_id: String,
    parent_session_id: String,
    host: Option<SubagentHost>,
    registry: SubagentHostRegistry,
    store: Arc<dyn SessionStore>,
    config: Config,
    catalog: ModelCatalog,
    services: SessionServices,
    provider_override: Option<Arc<dyn ModelProvider>>,
}

impl ChildCodingSessionBackend {
    pub(crate) fn new(
        child_session_id: String,
        parent_session_id: String,
        host: Option<SubagentHost>,
        registry: SubagentHostRegistry,
        ctx: ModelSessionContext,
    ) -> Self {
        registry.register_child(child_session_id.clone(), parent_session_id.clone());
        Self {
            child_session_id,
            parent_session_id,
            host,
            registry,
            store: ctx.store,
            config: ctx.config,
            catalog: ctx.catalog,
            services: ctx.services,
            provider_override: ctx.provider_override,
        }
    }

    fn resolve_host(&self) -> Option<SubagentHost> {
        self.host
            .clone()
            .or_else(|| self.registry.host_for_parent(&self.parent_session_id))
    }

    fn child_run_spec(
        &self,
        input: AgentInput,
        host: &SubagentHost,
    ) -> Result<ChildRunSpec, LoomError> {
        let session = self.store.load(&self.child_session_id)?;
        let meta = child_metadata(&session).ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "child session `{}` is missing subagent metadata",
                    self.child_session_id
                ),
            )
        })?;
        let definition = meta
            .definition_spec
            .unwrap_or_else(|| SubagentDefinition::named("subagent"));
        let depth = meta.depth.unwrap_or(1);
        let max_turns = definition
            .max_turns
            .unwrap_or(host.runtime().limits().max_turns);
        let timeout_ms = definition.timeout_ms.filter(|&ms| ms > 0);
        let (prompt, extra_content) = split_agent_input(&input);
        Ok(ChildRunSpec {
            child_session_id: self.child_session_id.clone(),
            definition,
            depth,
            prompt,
            max_turns,
            timeout_ms,
            context_manifest: meta.context_manifest,
            extra_content,
        })
    }
}

#[async_trait]
impl SessionBackend for ChildCodingSessionBackend {
    fn session_id(&self) -> String {
        self.child_session_id.clone()
    }

    fn model(&self) -> Option<String> {
        self.subsession_descriptor().and_then(|d| d.model)
    }

    fn provider(&self) -> Option<String> {
        let child_session = self.store.load(&self.child_session_id).ok();
        let (persisted_model, persisted_provider) = child_session
            .as_ref()
            .map(latest_model_identity)
            .unwrap_or((None, None));
        if let Some(provider) = persisted_provider
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
        {
            return Some(provider);
        }
        let model = persisted_model
            .or_else(|| {
                child_session
                    .as_ref()
                    .and_then(child_metadata)
                    .and_then(|m| m.definition_spec)
                    .and_then(|d| d.model)
            })
            .or_else(|| self.model())?;
        let runtime = self.config.runtime_config();
        let active_provider = self
            .config
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty());
        loom_runtime::resolve_catalog_model_info_with_provider(
            &runtime,
            &self.catalog,
            active_provider,
            &model,
            None,
        )
        .map(|info| info.provider.clone())
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        if let Some(host) = self.resolve_host()
            && host.service_grants().allow_approval_broker
            && broker.is_some()
        {
            // Keep host's per-child ProtocolPermissionBroker factory active
            // when already installed so child_session_id stays pinned.
            let _ = broker;
        }
    }

    fn set_user_input_broker(&mut self, _broker: Option<Arc<dyn UserInputBroker>>) {}

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(ChildSteerSink {
            child_session_id: self.child_session_id.clone(),
            parent_session_id: self.parent_session_id.clone(),
            host: self.host.clone(),
            registry: self.registry.clone(),
        })
    }

    fn session_info(&self) -> SessionInfo {
        let mut info = SessionInfo::default();
        info.model = self.model();
        info.provider = self.provider();
        info.metadata.insert(
            "parent_session_id".to_string(),
            serde_json::json!(self.parent_session_id),
        );
        info
    }

    fn command_facet(&self) -> Option<&dyn CommandFacet> {
        Some(self)
    }

    fn command_facet_mut(&mut self) -> Option<&mut dyn CommandFacet> {
        Some(self)
    }

    fn control_facet(&self) -> Option<&dyn ControlFacet> {
        Some(self)
    }

    fn control_facet_mut(&mut self) -> Option<&mut dyn ControlFacet> {
        Some(self)
    }

    fn is_narrowed_child(&self) -> bool {
        true
    }

    fn is_killed(&self) -> bool {
        let host = self.resolve_host();
        is_child_killed(
            self.store.as_ref(),
            host.as_ref(),
            &self.parent_session_id,
            &self.child_session_id,
        )
    }

    fn pause_reason(&self) -> Option<String> {
        if let Some(host) = self.resolve_host()
            && let Some(status) = host.runtime().child_status(&self.child_session_id)
        {
            return match status.state {
                ChildState::Paused {
                    reason: PauseReason::QuotaExhausted,
                } => Some("quota_exhausted".to_string()),
                _ => None,
            };
        }
        if persisted_child_status(
            self.store.as_ref(),
            &self.parent_session_id,
            &self.child_session_id,
        )
        .as_deref()
            == Some("paused")
        {
            Some("quota_exhausted".to_string())
        } else {
            None
        }
    }

    fn subsession_descriptor(&self) -> Option<SubsessionDescriptor> {
        let host = self.resolve_host();
        Some(build_subsession_descriptor(
            &self.child_session_id,
            &self.parent_session_id,
            host.as_ref(),
            &self.store,
        ))
    }

    fn model_switch_handle(&self) -> Option<Arc<dyn ModelSwitchHandle>> {
        Some(Arc::new(ChildModelSwitchHandle {
            child_session_id: self.child_session_id.clone(),
            parent_session_id: self.parent_session_id.clone(),
            host: self.host.clone(),
            registry: self.registry.clone(),
            store: self.store.clone(),
            config: self.config.clone(),
            catalog: self.catalog.clone(),
            services: self.services.clone(),
            provider_override: self.provider_override.clone(),
        }))
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        if self.is_killed() {
            return Err(session_killed_error(&self.child_session_id));
        }
        let host = self.resolve_host().ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "parent session `{}` must be loaded before messaging child `{}`",
                    self.parent_session_id, self.child_session_id
                ),
            )
        })?;
        if is_agent_input_empty(&input) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child input must not be empty",
            ));
        }
        // If a background execution is already running for this child, queue
        // the message into that active run rather than starting a second loop.
        if host
            .runtime()
            .child_status(&self.child_session_id)
            .is_some_and(|s| s.state.is_running())
        {
            host.send_agent_input_with_steer(
                &self.parent_session_id,
                &self.child_session_id,
                input,
                false,
            )?;
            return Ok(AgentEndReason::Completed);
        }

        let spec = self.child_run_spec(input, &host)?;
        let child_name = self
            .store
            .load(&self.child_session_id)
            .ok()
            .and_then(|s| child_metadata(&s))
            .and_then(|m| m.name);
        if !host.runtime().ensure_tracked_child(
            &self.child_session_id,
            loom_subagent::TrackedChildMeta::new(
                &self.parent_session_id,
                Some(&spec.definition),
                spec.depth,
                child_name,
            ),
            ChildState::Running,
            ChildPhase::Starting,
        ) {
            return Err(session_killed_error(&self.child_session_id));
        }
        host.runtime()
            .attach_child_cancel(&self.child_session_id, cancel.clone());
        if !host.runtime().has_resume_setup(&self.child_session_id)
            && let Ok(meta_session) = self.store.load(&self.child_session_id)
        {
            let meta = child_metadata(&meta_session);
            let worktree = meta
                .as_ref()
                .is_some_and(|m| m.worktree || m.worktree_path.is_some());
            let mut session_spec = loom_subagent::ChildSessionSpec::new(
                self.parent_session_id.clone(),
                loom_subagent::ChildSessionMode::Fresh,
            )
            .with_definition(spec.definition.clone())
            .with_depth(spec.depth);
            if let Some(name) = meta.as_ref().and_then(|m| m.name.clone()) {
                session_spec = session_spec.with_name(name);
            }
            if let Some(manifest) = spec.context_manifest.clone() {
                session_spec = session_spec.with_context_manifest(manifest);
            }
            let notifications = host
                .context_for(&self.parent_session_id)
                .ok()
                .and_then(|ctx| ctx.notifications)
                .unwrap_or_else(|| crate::subagent::SubagentNotifications::new(self.store.clone()));
            let sink =
                crate::subagent::notification_sink(notifications, self.parent_session_id.clone());
            let setup = loom_subagent::ChildResumeSetup::new(
                session_spec,
                host.background_launcher(worktree),
                host.background_runner(worktree),
                sink,
            )
            .with_max_turns(spec.max_turns)
            .with_timeout_ms(spec.timeout_ms);
            host.runtime()
                .register_child_resume_setup(&self.child_session_id, setup);
        }
        let ownership = self.registry.ownership();
        emit_subsession_updated(
            ownership.as_deref(),
            build_subsession_descriptor(
                &self.child_session_id,
                &self.parent_session_id,
                Some(&host),
                &self.store,
            ),
        )
        .await;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
        let _sink_guard = host.set_child_turn_event_tx(&self.child_session_id, tx);
        let run_future = host.resume_child_with_worktree_deferred(&spec, cancel.clone(), None);
        tokio::pin!(run_future);
        let result = loop {
            tokio::select! {
                maybe_event = rx.recv() => {
                    if let Some(event) = maybe_event {
                        on_event(&event);
                    }
                }
                outcome = &mut run_future => {
                    break outcome;
                }
            }
        };
        while let Ok(event) = rx.try_recv() {
            on_event(&event);
        }
        drop(_sink_guard);

        let (final_state, return_val) = match &result {
            Ok(_) => (ChildState::Idle, Ok(AgentEndReason::Completed)),
            Err(err) if err.kind == ErrorKind::QuotaExhausted => (
                ChildState::Paused {
                    reason: PauseReason::QuotaExhausted,
                },
                Err(err.clone()),
            ),
            Err(err) if err.kind == ErrorKind::ToolTimeout => {
                (ChildState::TimedOut, Err(err.clone()))
            }
            Err(err) if err.kind == ErrorKind::Cancelled => {
                (ChildState::Interrupted, Ok(AgentEndReason::Cancelled))
            }
            Err(err) => (ChildState::Failed, Err(err.clone())),
        };
        host.runtime().update_child_state(
            &self.child_session_id,
            final_state,
            ChildPhase::Finished,
        );
        emit_subsession_updated(
            ownership.as_deref(),
            build_subsession_descriptor(
                &self.child_session_id,
                &self.parent_session_id,
                Some(&host),
                &self.store,
            ),
        )
        .await;
        return_val
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        if self.is_killed() {
            return Err(session_killed_error(&self.child_session_id));
        }
        Ok(false)
    }
}

#[async_trait]
impl CommandFacet for ChildCodingSessionBackend {
    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        // Expose only commands actually supported on promoted child sessions so
        // `/model` opens the model picker instead of falling through to
        // `command/run`.
        Ok(
            crate::commands::coding_command_infos(&self.config.disabled_builtins())
                .into_iter()
                .filter(|cmd| cmd.name == "model")
                .collect(),
        )
    }
}

#[async_trait]
impl ControlFacet for ChildCodingSessionBackend {
    fn models(&self) -> Vec<ModelSummary> {
        loom_runtime::model_list_summaries(&self.catalog)
    }

    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.set_model_with_provider(model, None).await
    }

    async fn set_model_with_provider(
        &mut self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<(), LoomError> {
        ChildModelSwitchHandle {
            child_session_id: self.child_session_id.clone(),
            parent_session_id: self.parent_session_id.clone(),
            host: self.host.clone(),
            registry: self.registry.clone(),
            store: self.store.clone(),
            config: self.config.clone(),
            catalog: self.catalog.clone(),
            services: self.services.clone(),
            provider_override: self.provider_override.clone(),
        }
        .request_model_switch_with_provider(model, provider)
        .map(|_| ())
    }
}
