#[cfg(test)]
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_core::{Agent, AgentInput, LoomError, ToolDefinition, ToolGroup};
use loom_resources::ResourceSet;
#[cfg(test)]
use loom_runtime::ToolOverlayPolicy;

use crate::config::{self, Config};

pub const SESSIONS_SUBDIR: &str = ".loom/sessions";

/// Sentinel stored in `builtin_tool_names` when origin tracking is active but
/// no active tool is built-in (every stock name was overridden by an
/// extension or MCP layer). Never a real tool name.
pub(crate) const BUILTIN_ORIGINS_TRACKED: &str = "\0loom-builtin-origins-tracked";

pub fn sessions_dir(workspace: &Path) -> PathBuf {
    crate::config::workspace_layout(workspace)
        .state_dir()
        .join("sessions")
}

fn collect_extension_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_file() {
        files.push(dir.to_path_buf());
        return;
    }
    if !meta.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    children.sort();
    for child in children {
        collect_extension_files(&child, files);
    }
}

/// Cheap content fingerprint of every file that can affect extension loading:
/// user and trusted workspace script directories plus the active package
/// directories. Used to decide whether a reload must be previewed before the
/// live extension host is mutated.
pub(crate) fn extension_source_fingerprint_with_base(
    workspace: &Path,
    config: &Config,
    config_dir: &Path,
    base: &ResourceSet,
    include_bundled_goal: bool,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    let layout = config::workspace_layout_with_config_dir(workspace, config_dir);
    let mut roots = Vec::new();
    if let Some(dir) = layout.user_extensions_dir() {
        roots.push(dir);
    }
    if config.trust_project {
        roots.push(layout.extensions_dir());
    }
    let layer = crate::packages::discover_package_layer_with_base_and_bundled(
        &layout,
        config,
        base,
        include_bundled_goal,
    );
    roots.extend(layer.dirs.iter().cloned());
    roots.hash(&mut hasher);
    for root in roots {
        let mut files = Vec::new();
        collect_extension_files(&root, &mut files);
        files.sort();
        for path in files {
            path.hash(&mut hasher);
            match std::fs::read(&path) {
                Ok(bytes) => {
                    0u8.hash(&mut hasher);
                    bytes.hash(&mut hasher);
                }
                Err(error) => {
                    error.kind().hash(&mut hasher);
                }
            }
        }
        // Separates file lists across roots so moving a file between roots
        // changes the fingerprint.
        1u8.hash(&mut hasher);
    }
    hasher.finish()
}

/// User-level resource/config directory: explicit `LOOM_CONFIG_DIR`, then
/// `$HOME/.config/loom`, falling back to a per-process directory under the OS
/// temp directory so workspace `.loom` can never be promoted to a trusted user
/// layer when both environment variables are unset.
pub fn config_dir(workspace: &Path) -> PathBuf {
    crate::config::config_dir(workspace)
}

#[derive(Clone)]
pub struct SteerHandle {
    pub(crate) agent: Agent,
    pub(crate) pending: Arc<Mutex<Vec<AgentInput>>>,
    pub(crate) pending_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl SteerHandle {
    /// Queue steering input for the running turn.
    pub fn steer(&self, input: impl Into<AgentInput>) {
        let input = input.into();
        self.agent.steer(input.clone());
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(input);
        if let Some(flag) = &self.pending_flag {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

pub(crate) fn builtin_groups(settings: &config::ToolsSettings) -> Vec<ToolGroup> {
    let active = |name: &str| match &settings.active_groups {
        Some(groups) => groups.iter().any(|group| group == name),
        None => true,
    };
    vec![
        ToolGroup::new(
            "files",
            "Read, write, and edit files in the workspace.",
            ["read", "write", "edit"],
            active("files"),
        ),
        ToolGroup::new(
            "search",
            "Find files and search file contents.",
            ["glob", "grep"],
            active("search"),
        ),
        ToolGroup::new(
            "shell",
            "Run shell commands in the workspace.",
            ["bash"],
            active("shell"),
        ),
        ToolGroup::new(
            "planning",
            "Enter or exit read-only planning mode.",
            ["enter_plan_mode", "exit_plan_mode"],
            active("planning"),
        ),
    ]
}

pub(crate) fn resolve_session_settings(
    config: &Config,
    workspace: &Path,
    services: &crate::session::SessionServices,
) -> Result<
    (
        Vec<loom_policy::PermissionRule>,
        PathBuf,
        loom_runtime::UserInputSlot,
    ),
    LoomError,
> {
    let _ = workspace;
    let permission_rules = config::permission_rules(config)?;
    config::validate_tool_groups(config)?;
    config::resource_filters(config)?;
    crate::builtin_policy::validate_builtin_policy(config)?;
    let user_config_path = services.user_config_path();
    Ok((
        permission_rules,
        user_config_path,
        Arc::new(Mutex::new(None)),
    ))
}

/// Final session tools with the provenance each registration carries and the
/// names still owned by the built-in layer.
#[cfg(test)]
pub(crate) struct AssembledTools {
    pub(crate) tools: Vec<Arc<dyn loom_core::Tool>>,
    pub(crate) builtin_tool_names: HashSet<String>,
}

#[cfg(test)]
struct CodingToolPolicy<'a> {
    disabled: &'a crate::builtin_policy::BuiltinDisableSet,
}

#[cfg(test)]
impl ToolOverlayPolicy for CodingToolPolicy<'_> {
    fn allow_external(&self, name: &str, origin: &loom_core::ToolOrigin) -> bool {
        let _ = origin;
        crate::builtin_policy::allows_external_registration(
            crate::builtin_policy::BuiltinKind::Tool,
            name,
        )
    }

    fn is_disabled(&self, name: &str) -> bool {
        self.disabled.is_tool(name)
    }
}

/// Assemble final session tools and the set of names still owned by the
/// built-in layer. Extension and MCP registrations are never reported as
/// built-in, including when they replace a stock tool name. Origins follow the
/// winning registration for every tool name.
#[cfg(test)]
pub(crate) fn assemble_tools(
    workspace: &Path,
    extension_tools: crate::extensions::ExtensionToolSet,
    config: &Config,
) -> AssembledTools {
    let disabled = config.disabled_builtins();
    let base = crate::tools::base_builtin_tools_with_image_limit(
        workspace.to_path_buf(),
        config.media.resolved_read_max_image_bytes(),
    );
    let crate::extensions::ExtensionToolSet {
        tools: extension_tools,
        non_builtin_names,
    } = extension_tools;
    let policy = CodingToolPolicy {
        disabled: &disabled,
    };
    let overlay = loom_runtime::overlay_tools(base, extension_tools, &policy);
    let mut tools = overlay.tools;
    let mut builtin_tool_names: HashSet<String> = tools
        .iter()
        .map(|tool| tool.name().to_string())
        .filter(|name| !non_builtin_names.contains(name))
        .collect();
    if builtin_tool_names.is_empty() {
        // Empty means every active tool is extension/MCP-owned; mark the set
        // so context derivation can distinguish it from legacy untracked
        // contexts where an absent set means all tools are built-in.
        builtin_tool_names.insert(BUILTIN_ORIGINS_TRACKED.to_string());
    }
    if config.tools.default_timeout_ms.is_some() || !config.tools.timeouts.is_empty() {
        tools = tools
            .into_iter()
            .map(|tool| {
                let timeout = config.tools.resolve_timeout(tool.name());
                Arc::new(crate::tools::TimeoutTool::new(tool, timeout)) as Arc<dyn loom_core::Tool>
            })
            .collect();
    }
    AssembledTools {
        tools,
        builtin_tool_names,
    }
}

pub(crate) fn tool_names_from_definitions(definitions: &[ToolDefinition]) -> Vec<String> {
    definitions
        .iter()
        .map(|definition| definition.name.clone())
        .collect()
}
