//! Runtime helpers wiring declarative extension tool groups, prompt sections,
//! and session-level tool control into `RuntimeSession`.

#[cfg(feature = "extensions")]
use loom_core::{HookRegistry, Toolkit};
use loom_core::{ToolGroup, ToolOrigin};
#[cfg(feature = "extensions")]
use loom_ext::abi::ExtensionContributionSet;

use crate::prompt::PromptParts;

/// Authorizes migrating a dynamically registered tool across an agent rebuild:
/// rejects disabled/policy-denied tools, MCP tools whose server is no longer
/// enabled in `mcp`, and extension tools whose extension is no longer loaded
/// in `contributions`.
pub(crate) fn allow_migrated_dynamic_tool(
    name: &str,
    origin: &ToolOrigin,
    policy: &dyn crate::tools::ToolOverlayPolicy,
    #[cfg(feature = "mcp")] mcp: Option<&crate::mcp::McpManager>,
    #[cfg(feature = "extensions")] contributions: Option<&ExtensionContributionSet>,
) -> bool {
    if policy.is_disabled(name) {
        return false;
    }
    if !origin.is_builtin() && !policy.allow_external(name, origin) {
        return false;
    }
    match origin {
        ToolOrigin::Mcp(server) => {
            #[cfg(feature = "mcp")]
            {
                mcp.is_some_and(|manager| {
                    manager
                        .settings()
                        .servers
                        .get(server)
                        .is_some_and(|cfg| !cfg.disabled)
                })
            }
            #[cfg(not(feature = "mcp"))]
            {
                let _ = server;
                false
            }
        }
        ToolOrigin::Extension(ext_id) => {
            #[cfg(feature = "extensions")]
            {
                contributions.is_some_and(|set| {
                    set.entries.iter().any(|entry| {
                        entry.extension_id == *ext_id || entry.origin.to_tool_origin() == *origin
                    })
                })
            }
            #[cfg(not(feature = "extensions"))]
            {
                let _ = ext_id;
                false
            }
        }
        ToolOrigin::Builtin | ToolOrigin::Package(_) | ToolOrigin::Custom(_) => true,
    }
}

/// Appends declarative extension tool groups without overriding host-owned
/// groups of the same name.
#[cfg(feature = "extensions")]
pub(crate) fn append_extension_tool_groups(
    groups: &mut Vec<ToolGroup>,
    contributions: Option<&ExtensionContributionSet>,
    active_group_override: Option<&[String]>,
    disabled: bool,
) {
    if disabled {
        return;
    }
    let Some(contributions) = contributions else {
        return;
    };
    for contributed in contributions.tool_groups() {
        if groups
            .iter()
            .any(|existing| existing.name == contributed.name)
        {
            continue;
        }
        let mut group = contributed.to_tool_group();
        if let Some(active) = active_group_override {
            group.default_active = active.iter().any(|name| name == &group.name);
        }
        groups.push(group);
    }
}

/// Appends declarative extension prompt sections in deterministic
/// `(priority, id)` order without overriding host-owned sections with the same
/// id.
#[cfg(feature = "extensions")]
pub(crate) fn append_extension_prompt_sections(
    parts: &mut PromptParts,
    contributions: Option<&ExtensionContributionSet>,
    disabled: bool,
) {
    if disabled {
        return;
    }
    let Some(contributions) = contributions else {
        return;
    };
    let mut sections: Vec<_> = contributions.prompt_sections().collect();
    if sections.is_empty() {
        return;
    }
    sections.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
    for contributed in sections {
        let already_present = parts.role.as_ref().is_some_and(|s| s.id == contributed.id)
            || parts
                .environment
                .as_ref()
                .is_some_and(|s| s.id == contributed.id)
            || parts
                .guidelines
                .as_ref()
                .is_some_and(|s| s.id == contributed.id)
            || parts.instructions.iter().any(|s| s.id == contributed.id)
            || parts.context.iter().any(|s| s.id == contributed.id)
            || parts.extra.iter().any(|s| s.id == contributed.id);
        if already_present {
            continue;
        }
        parts.extra.push(contributed.to_prompt_section());
    }
}

#[cfg(not(feature = "extensions"))]
#[allow(dead_code)]
pub(crate) fn noop_prompt_parts(_parts: &mut PromptParts, _groups: &mut Vec<ToolGroup>) {}

/// Registers `toolkit` on the session's [`crate::extensions::RuntimeExtensionController`]
/// tool registry and installs the narrow-only `tool_loadout` hook on
/// `agent_hooks`.
#[cfg(feature = "extensions")]
pub(crate) fn wire_tool_control_hook(
    controller: Option<&std::sync::Arc<crate::extensions::RuntimeExtensionController>>,
    session_id: &str,
    agent_hooks: &mut HookRegistry,
) {
    let Some(controller) = controller else {
        return;
    };
    agent_hooks.add_with_registration(
        controller.tool_registry.loadout_hook(session_id),
        crate::extensions::abi_services::SessionToolRegistry::loadout_hook_registration(),
    );
}

#[cfg(feature = "extensions")]
pub(crate) fn sync_tool_control_toolkit(
    controller: Option<&std::sync::Arc<crate::extensions::RuntimeExtensionController>>,
    session_id: &str,
    base_toolkit: &Toolkit,
    store: &dyn loom_session::SessionStore,
    restore_from_store: bool,
) {
    let Some(controller) = controller else {
        return;
    };
    let persisted = if restore_from_store
        || controller
            .tool_registry
            .base_toolkit_for(session_id)
            .is_none()
    {
        store
            .load(session_id)
            .ok()
            .map(|session| crate::extensions::abi_services::read_persisted_tool_control(&session))
    } else {
        None
    };
    controller
        .tool_registry
        .register_toolkit(session_id, base_toolkit.clone(), persisted);
}
