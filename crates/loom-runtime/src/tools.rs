//! Tool overlay assembly with host-owned policy callbacks.
//!
//! Hosts supply base tools plus ordered external registrations carrying their
//! origin. The policy callback decides eligibility, replacement of base tools,
//! and disabled names; origin attribution always follows the winning
//! registration.

use std::collections::HashMap;
use std::sync::Arc;

use loom_core::{Tool, ToolOrigin};

pub mod context_tools;
pub mod tool_search;
pub use context_tools::{
    ContextHandleRef, ContextReadTool, ContextSearchTool, ContextToolsConfig, HandleAccessPolicy,
};
pub use tool_search::{
    DefaultBm25ToolSearchIndex, LazyGroupLoadOutcome, LazyGroupLoader, ToolSearchIndex,
    ToolSearchTool, toolkit_with_tool_search, toolkit_with_tool_search_and_loader,
    toolkit_with_tool_search_and_loader_and_index, toolkit_with_tool_search_with_origins,
    toolkit_with_tool_search_with_origins_policy,
};

/// Host policy consulted while overlaying external tools onto base tools.
pub trait ToolOverlayPolicy: Send + Sync {
    /// Whether an external non-builtin registration may be added or replace a
    /// base tool. Builtin-origin registrations bypass this check.
    fn allow_external(&self, name: &str, origin: &ToolOrigin) -> bool {
        let _ = (name, origin);
        true
    }

    /// Whether an external non-builtin registration may replace a base tool
    /// with the same name. New names always append; disabled builtins are
    /// removed by the caller (see [`Self::is_disabled`]).
    fn allow_replace_base(&self, name: &str, origin: &ToolOrigin) -> bool {
        let _ = (name, origin);
        true
    }

    /// Names disabled for this host. Applied to base tools and to builtin
    /// origin entries; a non-builtin replacement survives removal.
    fn is_disabled(&self, name: &str) -> bool {
        let _ = name;
        false
    }
}

/// Permissive policy: every external registration is eligible, base tools can
/// be replaced, and no tool is disabled.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAllToolPolicy;

impl ToolOverlayPolicy for AllowAllToolPolicy {}

/// Result of overlaying external tools on the base list.
#[derive(Clone, Default)]
pub struct ToolOverlay {
    /// Final tools in deterministic order: base slots keep their positions
    /// when replaced, new tools append in registration order.
    pub tools: Vec<Arc<dyn Tool>>,
    /// Winning origin for each tool name.
    pub origins: HashMap<String, ToolOrigin>,
}

impl ToolOverlay {
    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    pub fn into_tools(self) -> Vec<Arc<dyn Tool>> {
        self.tools
    }

    pub fn origins(&self) -> &HashMap<String, ToolOrigin> {
        &self.origins
    }

    pub fn origin(&self, name: &str) -> Option<&ToolOrigin> {
        self.origins.get(name)
    }
}

fn find_tool(tools: &[Arc<dyn Tool>], name: &str) -> Option<usize> {
    tools.iter().position(|tool| tool.name() == name)
}

/// Overlay `external` registrations onto `base` tools. Base tools keep their
/// order; a same-named eligible replacement takes the existing slot, while new
/// names append. Builtin-origin external entries follow builtin eligibility
/// (they are not rejected by [`ToolOverlayPolicy::allow_external`]) and match
/// base names directly. Disabled builtin-origin tools are removed at the end,
/// so a non-builtin replacement for a disabled base name survives.
pub fn overlay_tools(
    base: Vec<Arc<dyn Tool>>,
    external: Vec<(Arc<dyn Tool>, ToolOrigin)>,
    policy: &dyn ToolOverlayPolicy,
) -> ToolOverlay {
    let mut tools = Vec::new();
    let mut origins: HashMap<String, ToolOrigin> = HashMap::new();
    for tool in base {
        let name = tool.name().to_string();
        if policy.is_disabled(&name) {
            continue;
        }
        origins.insert(name, ToolOrigin::Builtin);
        tools.push(tool);
    }
    // Apply builtin-origin external registrations before non-builtin ones so
    // extension overrides always take precedence over built-in extensions
    // regardless of adapter registration order.
    let (builtin_external, other_external): (Vec<_>, Vec<_>) = external
        .into_iter()
        .partition(|(_, origin)| *origin == ToolOrigin::Builtin);
    for (tool, origin) in builtin_external.into_iter().chain(other_external) {
        let name = tool.name().to_string();
        if origin != ToolOrigin::Builtin && !policy.allow_external(&name, &origin) {
            continue;
        }
        if let Some(slot) = find_tool(&tools, &name) {
            let existing_origin = origins.get(&name).cloned().unwrap_or(ToolOrigin::Builtin);
            if origin != ToolOrigin::Builtin
                && existing_origin == ToolOrigin::Builtin
                && !policy.allow_replace_base(&name, &origin)
            {
                continue;
            }
            tools[slot] = tool;
        } else {
            tools.push(tool);
        }
        origins.insert(name, origin);
    }
    tools.retain(|tool| {
        let name = tool.name();
        !(origins.get(name) == Some(&ToolOrigin::Builtin) && policy.is_disabled(name))
    });
    ToolOverlay { tools, origins }
}
