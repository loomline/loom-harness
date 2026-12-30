//! Single-source-of-truth permission mode descriptors, alias resolution, and
//! project-scoped persistent grant storage for `loom-coding-agent`.

use std::path::Path;
use std::sync::Arc;

use loom_core::PermissionMode;
use loom_protocol::{PermissionModeDescriptor, PermissionModeRisk};
use loom_runtime::{FileGrantStore, GrantStore};

/// Authoritative 5-mode descriptor table shared by app-server capabilities,
/// TUI picker/footer, and the `/mode` command handler.
pub(crate) fn coding_permission_mode_descriptors(
    configured_mode: Option<&str>,
) -> Vec<PermissionModeDescriptor> {
    let configured = configured_mode
        .map(str::trim)
        .filter(|mode| !mode.is_empty());
    let badge_for = |id: &str| (configured == Some(id)).then(|| "From settings".to_string());
    vec![
        PermissionModeDescriptor {
            id: PermissionMode::DEFAULT.to_string(),
            label: Some("Default (Ask)".to_string()),
            description: Some(
                "Auto-allows read-only tools & safe read-only shell; asks for edits & other commands (no OS sandbox)."
                    .to_string(),
            ),
            risk: Some(PermissionModeRisk::Low),
            badge: badge_for(PermissionMode::DEFAULT),
            disabled_reason: None,
            aliases: vec!["review".to_string(), "request-review".to_string()],
            cycle_eligible: true,
        },
        PermissionModeDescriptor {
            id: PermissionMode::ACCEPT_EDITS.to_string(),
            label: Some("Accept Edits".to_string()),
            description: Some(
                "Auto-allows workspace edits & safe read-only shell; asks for mutating commands."
                    .to_string(),
            ),
            risk: Some(PermissionModeRisk::Low),
            badge: badge_for(PermissionMode::ACCEPT_EDITS),
            disabled_reason: None,
            aliases: vec!["auto".to_string(), "edits".to_string()],
            cycle_eligible: true,
        },
        PermissionModeDescriptor {
            id: PermissionMode::GUARDED.to_string(),
            label: Some("Guarded".to_string()),
            description: Some(
                "Auto-allows workspace edits & normal commands; forces single-use approval on dangerous commands & outside-workspace actions."
                    .to_string(),
            ),
            risk: Some(PermissionModeRisk::Medium),
            badge: badge_for(PermissionMode::GUARDED),
            disabled_reason: None,
            aliases: vec!["safe-auto".to_string()],
            cycle_eligible: true,
        },
        PermissionModeDescriptor {
            id: PermissionMode::DONT_ASK.to_string(),
            label: Some("Don't Ask (Deny)".to_string()),
            description: Some(
                "Auto-allows read-only & explicit Allow rules; denies everything else without prompting."
                    .to_string(),
            ),
            risk: Some(PermissionModeRisk::Medium),
            badge: badge_for(PermissionMode::DONT_ASK),
            disabled_reason: None,
            aliases: vec!["ci".to_string(), "headless".to_string()],
            cycle_eligible: false,
        },
        PermissionModeDescriptor {
            id: PermissionMode::BYPASS.to_string(),
            label: Some("Bypass All (Turbo)".to_string()),
            description: Some(
                "Allows everything except explicit Deny rules (requires confirmation modal)."
                    .to_string(),
            ),
            risk: Some(PermissionModeRisk::High),
            badge: badge_for(PermissionMode::BYPASS),
            disabled_reason: None,
            aliases: vec!["turbo".to_string(), "yolo".to_string()],
            cycle_eligible: false,
        },
    ]
}

/// Resolve a canonical permission mode id or alias (case-insensitive) against
/// the single-source-of-truth 5-mode table.
pub(crate) fn resolve_coding_permission_mode(input: &str) -> Option<PermissionModeDescriptor> {
    let needle = input.trim();
    if needle.is_empty() {
        return None;
    }
    coding_permission_mode_descriptors(None)
        .into_iter()
        .find(|desc| desc.matches_input(needle))
}

/// Human-readable description for `/mode` command output.
pub(crate) fn describe_coding_permission_mode(mode: &PermissionMode) -> String {
    if let Some(desc) = resolve_coding_permission_mode(mode.as_str()) {
        let label = desc.label.unwrap_or_else(|| desc.id.clone());
        let summary = desc.description.unwrap_or_default();
        return format!("{label} — {summary}");
    }
    "custom permission mode".to_string()
}

/// Project-scoped persistent grant store keyed by canonical workspace root,
/// falling back to the user config directory when no workspace root is set.
pub(crate) fn project_grant_store(workspace: &Path, config_dir: &Path) -> Arc<dyn GrantStore> {
    if !workspace.as_os_str().is_empty() {
        let root = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let layout = crate::config::workspace_layout_with_config_dir(&root, config_dir);
        let path = layout.state_dir().join("grants.json");
        return Arc::new(FileGrantStore::new(path));
    }
    Arc::new(FileGrantStore::new(config_dir.join("grants.json")))
}
