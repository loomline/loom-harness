//! Permission policy, tool overlay policy, and mode helpers used during
//! `RuntimeSession` agent assembly.

use std::sync::Arc;

use loom_core::{
    PermissionDecision, PermissionPolicy, PermissionRequest, ToolDefinition, ToolOrigin,
};
use loom_policy::PolicyEngine;

use crate::config::RuntimeConfig;
use crate::permission::PermissionOverlay;
use crate::services::SessionServices;
use crate::tools::ToolOverlayPolicy;

use super::hooks::RuntimeHooks;

/// Base policy plus optional host overlay.
pub(crate) struct RuntimePermissionPolicy {
    base: PolicyEngine,
    overlay: Option<Arc<dyn PermissionOverlay>>,
}

impl RuntimePermissionPolicy {
    pub(crate) fn new(base: PolicyEngine, overlay: Option<Arc<dyn PermissionOverlay>>) -> Self {
        Self { base, overlay }
    }
}

impl PermissionPolicy for RuntimePermissionPolicy {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        let base = self.base.evaluate(request);
        let has_rule = self.base.has_matching_rule(request);
        match &self.overlay {
            Some(overlay) => overlay.overlay(request, base, has_rule),
            None => base,
        }
    }
}

pub(crate) struct HostToolPolicy<'a> {
    pub(crate) inner: &'a dyn ToolOverlayPolicy,
    pub(crate) config: &'a RuntimeConfig,
}

impl ToolOverlayPolicy for HostToolPolicy<'_> {
    fn allow_external(&self, name: &str, origin: &ToolOrigin) -> bool {
        self.inner.allow_external(name, origin)
    }

    fn allow_replace_base(&self, name: &str, origin: &ToolOrigin) -> bool {
        self.inner.allow_replace_base(name, origin)
    }

    fn is_disabled(&self, name: &str) -> bool {
        self.config.is_tool_disabled(name) || self.inner.is_disabled(name)
    }
}

pub(crate) fn tool_names_from_definitions(definitions: &[ToolDefinition]) -> Vec<String> {
    definitions
        .iter()
        .map(|definition| definition.name.clone())
        .collect()
}

pub(crate) fn collect_custom_permission_modes(
    services: &SessionServices,
    hooks: &RuntimeHooks,
) -> Vec<String> {
    let mut modes = Vec::new();
    for mode in services
        .custom_permission_modes()
        .iter()
        .chain(hooks.custom_permission_modes.iter())
    {
        let trimmed = mode.trim();
        if !trimmed.is_empty() && !modes.iter().any(|existing: &String| existing == trimmed) {
            modes.push(trimmed.to_string());
        }
    }
    modes
}

pub(crate) fn is_allowed_permission_mode(mode: &str, custom_modes: &[String]) -> bool {
    let trimmed = mode.trim();
    loom_core::PermissionMode::BUILTIN_MODES.contains(&trimmed)
        || custom_modes.iter().any(|custom| custom.trim() == trimmed)
}
