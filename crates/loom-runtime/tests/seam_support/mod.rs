#![allow(dead_code)]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::WakeInput;
use loom_core::{
    AgentInput, ErrorKind, Hook, HookRegistry, LoomError, Message, ModelSelectionAction,
    ModelSelectionContext,
};
use loom_ext::{BackgroundWorkSummary, ExtensionRuntimeHost, ExtensionSnapshot};
use loom_policy::PermissionRule;
use loom_providers::ModelCatalog;
use loom_runtime::catalog::ResolvedModel;
use loom_runtime::config::RuntimeConfig;
use loom_runtime::session::{
    BackgroundInputHook, ExtensionLoadPolicy, ModelConfigValidator, RebuildHook, RebuildView,
    SessionExtensionProvider,
};

pub struct RecordingBackground {
    events: Mutex<Vec<String>>,
    wake: Mutex<VecDeque<AgentInput>>,
    active: AtomicUsize,
    shutdowns: AtomicUsize,
}

impl RecordingBackground {
    pub fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            wake: Mutex::new(VecDeque::new()),
            active: AtomicUsize::new(0),
            shutdowns: AtomicUsize::new(0),
        }
    }

    pub fn queue_wake(&self, input: AgentInput) {
        self.wake.lock().unwrap().push_back(input);
    }

    pub fn set_active(&self, active: usize) {
        self.active.store(active, Ordering::SeqCst);
    }

    pub fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    pub fn shutdowns(&self) -> usize {
        self.shutdowns.load(Ordering::SeqCst)
    }

    pub fn clear_events(&self) {
        self.events.lock().unwrap().clear();
    }

    fn record(&self, entry: impl Into<String>) {
        self.events.lock().unwrap().push(entry.into());
    }
}

impl BackgroundInputHook for RecordingBackground {
    fn before_user_turn(&self) {
        self.wake.lock().unwrap().clear();
        self.record("before_user_turn");
    }

    fn before_wake_turn(&self, input: &AgentInput) {
        self.record(format!("before_wake_turn:{}", text_of(input)));
    }

    fn on_steered(&self, message: &Message) {
        let text = message
            .content
            .iter()
            .filter_map(|block| match block {
                loom_core::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        self.record(format!("on_steered:{text}"));
    }

    fn summary(&self) -> BackgroundWorkSummary {
        BackgroundWorkSummary {
            active: self.active.load(Ordering::SeqCst),
            queued: self.wake.lock().unwrap().len(),
        }
    }

    fn take_wake_inputs(&self) -> Vec<WakeInput> {
        self.wake
            .lock()
            .unwrap()
            .drain(..)
            .map(WakeInput::new)
            .collect()
    }

    fn shutdown(&self) {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
        self.record("shutdown");
    }
}

pub fn text_of(input: &AgentInput) -> String {
    input
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

pub type ValidatorCall = (String, String, Option<String>, String);

pub struct RecordingValidator {
    calls: Mutex<Vec<ValidatorCall>>,
    reject: Mutex<Option<String>>,
}

impl RecordingValidator {
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            reject: Mutex::new(None),
        }
    }

    pub fn set_reject(&self, message: Option<&str>) {
        *self.reject.lock().unwrap() = message.map(str::to_string);
    }

    pub fn calls(&self) -> Vec<ValidatorCall> {
        self.calls.lock().unwrap().clone()
    }

    pub fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }
}

impl ModelConfigValidator for RecordingValidator {
    fn validate(
        &self,
        config: &RuntimeConfig,
        _catalog: &ModelCatalog,
        resolved: &ResolvedModel,
    ) -> Result<(), LoomError> {
        self.calls.lock().unwrap().push((
            config.model.clone().unwrap_or_default(),
            resolved.model.clone(),
            config.thinking.clone(),
            resolved.provider.clone(),
        ));
        if let Some(message) = self.reject.lock().unwrap().clone() {
            return Err(LoomError::new(ErrorKind::InvalidRequest, message));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RebuildSnapshot {
    pub model: String,
    pub provider: String,
    pub permission_mode: String,
    pub rule_tools: Vec<String>,
    pub tool_names: Vec<String>,
    pub system_prompt: String,
    pub plan_active: bool,
    pub has_extension_provider: bool,
    pub has_extension_host: bool,
    pub skill_names: Vec<String>,
    pub hook_count: usize,
    pub middleware_count: usize,
}

impl RebuildSnapshot {
    pub fn from_view(view: &RebuildView<'_>) -> Self {
        Self {
            model: view.resolved.model.clone(),
            provider: view.resolved.provider.clone(),
            permission_mode: view.permission_mode.as_str().to_string(),
            rule_tools: view
                .permission_rules
                .iter()
                .map(|rule| rule.tool.clone())
                .collect(),
            tool_names: view
                .tools
                .iter()
                .map(|tool| tool.name().to_string())
                .collect(),
            system_prompt: view.system_prompt.render(),
            plan_active: view.plan_active,
            has_extension_provider: view.extension_provider.is_some(),
            has_extension_host: view.extension_host.is_some(),
            skill_names: view
                .resources
                .skills
                .iter()
                .map(|skill| skill.name.clone())
                .collect(),
            hook_count: view.hooks.len(),
            middleware_count: view.middlewares.len(),
        }
    }
}

pub struct RecordingRebuildHook {
    name: String,
    log: Arc<Mutex<Vec<String>>>,
    reject: Mutex<Option<String>>,
    before_views: Mutex<Vec<RebuildSnapshot>>,
    after_views: Mutex<Vec<RebuildSnapshot>>,
}

impl RecordingRebuildHook {
    pub fn new(name: &str, log: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            name: name.to_string(),
            log,
            reject: Mutex::new(None),
            before_views: Mutex::new(Vec::new()),
            after_views: Mutex::new(Vec::new()),
        }
    }

    pub fn new_shared(name: &str) -> Self {
        Self::new(name, Arc::new(Mutex::new(Vec::new())))
    }

    pub fn with_log(self, log: &RecordingRebuildLog) -> Self {
        Self {
            log: log.0.clone(),
            ..self
        }
    }

    pub fn set_reject(&self, message: Option<&str>) {
        *self.reject.lock().unwrap() = message.map(str::to_string);
    }

    pub fn before_views(&self) -> Vec<RebuildSnapshot> {
        self.before_views.lock().unwrap().clone()
    }

    pub fn after_views(&self) -> Vec<RebuildSnapshot> {
        self.after_views.lock().unwrap().clone()
    }

    pub fn clear_views(&self) {
        self.before_views.lock().unwrap().clear();
        self.after_views.lock().unwrap().clear();
    }
}

impl RebuildHook for RecordingRebuildHook {
    fn before_commit(&self, view: &RebuildView<'_>) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:before", self.name));
        self.before_views
            .lock()
            .unwrap()
            .push(RebuildSnapshot::from_view(view));
        if let Some(message) = self.reject.lock().unwrap().clone() {
            return Err(LoomError::new(ErrorKind::InvalidRequest, message));
        }
        Ok(())
    }

    fn after_commit(&self, view: &RebuildView<'_>) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:after", self.name));
        self.after_views
            .lock()
            .unwrap()
            .push(RebuildSnapshot::from_view(view));
    }
}

#[derive(Clone)]
pub struct RecordingRebuildLog(pub Arc<Mutex<Vec<String>>>);

impl RecordingRebuildLog {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }

    pub fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

pub struct RecordingLoadPolicy {
    package_dirs: Mutex<Vec<PathBuf>>,
    fingerprint: Mutex<Option<u64>>,
    preview_error: Mutex<Option<String>>,
    previews: Mutex<Vec<(u64, usize)>>,
    on_reloaded: Mutex<Result<bool, String>>,
    reload_events: Mutex<Vec<String>>,
}

impl RecordingLoadPolicy {
    pub fn new() -> Self {
        Self {
            package_dirs: Mutex::new(Vec::new()),
            fingerprint: Mutex::new(None),
            preview_error: Mutex::new(None),
            previews: Mutex::new(Vec::new()),
            on_reloaded: Mutex::new(Ok(false)),
            reload_events: Mutex::new(Vec::new()),
        }
    }

    pub fn with_package_dirs(self, dirs: Vec<PathBuf>) -> Self {
        *self.package_dirs.lock().unwrap() = dirs;
        self
    }

    pub fn set_package_dirs(&self, dirs: Vec<PathBuf>) {
        *self.package_dirs.lock().unwrap() = dirs;
    }

    pub fn set_fingerprint(&self, fingerprint: Option<u64>) {
        *self.fingerprint.lock().unwrap() = fingerprint;
    }

    pub fn set_preview_error(&self, message: Option<&str>) {
        *self.preview_error.lock().unwrap() = message.map(str::to_string);
    }

    pub fn set_reselect(&self, reselect: bool) {
        *self.on_reloaded.lock().unwrap() = Ok(reselect);
    }

    pub fn set_reloaded_error(&self, message: Option<&str>) {
        *self.on_reloaded.lock().unwrap() = match message {
            Some(message) => Err(message.to_string()),
            None => Ok(false),
        };
    }

    pub fn previews(&self) -> Vec<(u64, usize)> {
        self.previews.lock().unwrap().clone()
    }

    pub fn reload_events(&self) -> Vec<String> {
        self.reload_events.lock().unwrap().clone()
    }
}

impl ExtensionLoadPolicy for RecordingLoadPolicy {
    fn package_dirs(&self) -> Vec<PathBuf> {
        self.package_dirs.lock().unwrap().clone()
    }

    fn source_fingerprint(&self) -> Option<u64> {
        *self.fingerprint.lock().unwrap()
    }

    fn validate_preview(&self, snapshot: &ExtensionSnapshot) -> Result<(), LoomError> {
        self.previews
            .lock()
            .unwrap()
            .push((snapshot.generation().get(), snapshot.extensions().len()));
        self.reload_events
            .lock()
            .unwrap()
            .push("validate_preview".to_string());
        if let Some(message) = self.preview_error.lock().unwrap().clone() {
            return Err(LoomError::new(ErrorKind::InvalidRequest, message));
        }
        Ok(())
    }

    fn on_reloaded(&self, host: Option<&Arc<dyn ExtensionRuntimeHost>>) -> Result<bool, LoomError> {
        self.reload_events
            .lock()
            .unwrap()
            .push(format!("on_reloaded:{}", host.is_some()));
        self.on_reloaded
            .lock()
            .unwrap()
            .clone()
            .map_err(|message| LoomError::new(ErrorKind::InvalidRequest, message))
    }
}

type SelectionAction = Box<
    dyn Fn(&mut ModelSelectionContext) -> Result<ModelSelectionAction, LoomError> + Send + Sync,
>;

pub struct RecordingSelectionHook {
    name: String,
    log: Arc<Mutex<Vec<String>>>,
    model: bool,
    thinking: bool,
    model_action: Mutex<Option<SelectionAction>>,
    thinking_action: Mutex<Option<SelectionAction>>,
}

impl RecordingSelectionHook {
    pub fn new(name: &str, log: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            name: name.to_string(),
            log,
            model: false,
            thinking: false,
            model_action: Mutex::new(None),
            thinking_action: Mutex::new(None),
        }
    }

    pub fn with_model(
        mut self,
        action: impl Fn(&mut ModelSelectionContext) -> Result<ModelSelectionAction, LoomError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.model = true;
        *self.model_action.lock().unwrap() = Some(Box::new(action));
        self
    }

    pub fn with_thinking(
        mut self,
        action: impl Fn(&mut ModelSelectionContext) -> Result<ModelSelectionAction, LoomError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.thinking = true;
        *self.thinking_action.lock().unwrap() = Some(Box::new(action));
        self
    }

    fn record(&self, phase: &str, selection: &ModelSelectionContext) {
        self.log.lock().unwrap().push(format!(
            "{}:{phase}:{}:{}:{:?}",
            self.name, selection.provider, selection.model, selection.trigger
        ));
    }
}

#[async_trait]
impl Hook for RecordingSelectionHook {
    fn has_model_selection_hook(&self, thinking: bool) -> bool {
        if thinking { self.thinking } else { self.model }
    }

    async fn model_select(
        &self,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        self.record("model", selection);
        let action = self
            .model_action
            .lock()
            .unwrap()
            .as_ref()
            .map(|action| action(selection))
            .transpose()?;
        Ok(action.unwrap_or(ModelSelectionAction::Continue))
    }

    async fn thinking_select(
        &self,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        self.record("thinking", selection);
        let action = self
            .thinking_action
            .lock()
            .unwrap()
            .as_ref()
            .map(|action| action(selection))
            .transpose()?;
        Ok(action.unwrap_or(ModelSelectionAction::Continue))
    }
}

pub struct RecordingShutdownHook {
    calls: AtomicUsize,
}

impl RecordingShutdownHook {
    pub fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl loom_runtime::session::ShutdownHook for RecordingShutdownHook {
    fn shutdown(&self) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

pub fn rule(tool: &str) -> PermissionRule {
    PermissionRule::new(tool, loom_core::PermissionDecision::allow())
}

pub fn shared_log() -> Arc<Mutex<Vec<String>>> {
    Arc::new(Mutex::new(Vec::new()))
}

pub struct RecordingExtensionProvider {
    hooks: HookRegistry,
}

impl RecordingExtensionProvider {
    pub fn new(hooks: HookRegistry) -> Self {
        Self { hooks }
    }
}

impl SessionExtensionProvider for RecordingExtensionProvider {
    fn hooks(&self) -> HookRegistry {
        self.hooks.clone()
    }
}
