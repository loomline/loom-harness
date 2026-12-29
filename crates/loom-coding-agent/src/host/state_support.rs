//! Config conversion, disabled-builtin mapping, and session-switch helpers for
//! [`super::state::CodingHostState`].

use loom_runtime::config::RuntimeConfig;
use loom_runtime::session::SessionSwitchHook;

use crate::builtin_policy::{BuiltinDisableSet, BuiltinKind};
use crate::config::Config;

use super::state::CodingHostState;

/// Convert runtime config fields back onto a coding config base while keeping
/// host-only settings (packages, builtins, resources, UI, subagent schema)
/// that the runtime config does not carry.
pub(crate) fn coding_config_from_runtime(base: &Config, runtime: &RuntimeConfig) -> Config {
    Config {
        model: runtime.model.clone(),
        provider: runtime.provider.clone(),
        base_url: runtime.base_url.clone(),
        params: runtime.params.clone(),
        thinking: runtime.thinking.clone(),
        prompt_cache: runtime.prompt_cache,
        cache_retention: runtime.cache_retention,
        models: runtime.models.clone(),
        providers: runtime.providers.clone(),
        compaction: runtime.compaction.clone(),
        trust_project: runtime.trust_project,
        output_budget_chars: runtime.output_budget_chars,
        max_turns: runtime.max_turns,
        permission_mode: runtime.permission_mode.clone(),
        permissions: runtime.permissions.clone(),
        packages: base.packages.clone(),
        builtins: base.builtins.clone(),
        retry: runtime.retry.clone(),
        tools: runtime.tools.clone(),
        media: runtime.media.clone(),
        subagent: base.subagent.clone(),
        subagents: base.subagents.clone(),
        user_subagents: base.user_subagents.clone(),
        project_subagents: base.project_subagents.clone(),
        subagent_layers_tracked: base.subagent_layers_tracked,
        resources: base.resources.clone(),
        ui: base.ui.clone(),
        extensions: runtime.extensions.clone(),
        extensions_enabled: runtime.extensions_enabled,
        extension_runtime: runtime.extension_runtime.clone(),
    }
}

/// Map disabled coding builtin selectors onto runtime config disabled tool and
/// middleware names so runtime middleware ordering and tool policy agree.
pub(crate) fn disabled_runtime_names(disabled: &BuiltinDisableSet) -> (Vec<String>, Vec<String>) {
    let mut tools = Vec::new();
    let mut middlewares = Vec::new();
    for selector in disabled.selectors() {
        let Ok((kind, name)) = crate::builtin_policy::parse_selector(&selector) else {
            continue;
        };
        match kind {
            BuiltinKind::Tool => tools.push(name.to_string()),
            BuiltinKind::Middleware => middlewares.push(name.to_string()),
            _ => {}
        }
    }
    (tools, middlewares)
}

/// Retargets coding host state when the runtime switches or resets the session
/// log identity.
pub(crate) struct CodingSessionSwitchHook {
    state: CodingHostState,
}

impl CodingSessionSwitchHook {
    pub(crate) fn new(state: CodingHostState) -> Self {
        Self { state }
    }
}

impl SessionSwitchHook for CodingSessionSwitchHook {
    fn before_switch(&self, _from_session_id: &str, to_session_id: &str) {
        let previous_active = self.state.plan_ref().is_active();
        self.state.set_plan_previous_active(Some(previous_active));
        self.state.plan_ref().reset_for_session(to_session_id);
        self.state.set_session_id(to_session_id);
        self.state
            .notifications()
            .set_owner(to_session_id.to_string());
        if let Some(task_notifications) = self.state.task_registry().notifications() {
            task_notifications.set_owner(to_session_id.to_string());
        }
    }

    fn on_rollback(&self, restored_session_id: &str) {
        let previous_active = self.state.take_plan_previous_active().unwrap_or(false);
        self.state.plan_ref().reset_for_session(restored_session_id);
        self.state.plan_ref().set_active(previous_active);
        self.state.set_session_id(restored_session_id);
        self.state
            .notifications()
            .set_owner(restored_session_id.to_string());
        if let Some(task_notifications) = self.state.task_registry().notifications() {
            task_notifications.set_owner(restored_session_id.to_string());
        }
    }
}
