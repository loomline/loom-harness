//! Security guardrails and layered merging for extension-contributed MCP
//! server definitions.
//!
//! Extensions declare MCP servers via [`McpServerContribution`] under the
//! privileged `mcp:register` capability. Before any server is handed to
//! [`McpManager`](super::McpManager), this module:
//!
//! 1. Skips contributions from untrusted project extensions (recording a
//!    diagnostic instead of spawning subprocesses).
//! 2. Defense-in-depth checks `effective_grants` for `mcp:register`.
//! 3. Parses and validates each entry as [`McpServerConfig`] and rejects
//!    credential headers, `env_allowlist`, and `${VAR}` env/header expansions
//!    using `loom_mcp::validate_project_override` rules.
//! 4. Unconditionally forces `trust_annotations = false`.
//! 5. Fails closed on duplicate extension server names or sanitized namespace
//!    collisions across extensions.

use std::collections::BTreeMap;
use std::path::Path;

use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_ext::abi::{ExtensionContributionSet, MCP_REGISTER};
use loom_ext_host::GrantedCapabilities;
use loom_mcp::{McpServerConfig, McpSettings, validate_project_override, validate_server_config};

/// Validated extension-contributed MCP server map plus non-fatal diagnostics
/// (for example untrusted project extensions skipped without spawning).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CollectedExtensionMcp {
    pub(crate) servers: BTreeMap<String, McpServerConfig>,
    pub(crate) diagnostics: Vec<String>,
}

/// Collects, validates, and isolates MCP server contributions from a candidate
/// or live [`ExtensionContributionSet`].
///
/// When `disabled` is `true`, returns an empty result immediately without
/// parsing entries or creating an [`McpManager`](super::McpManager).
pub(crate) fn collect_extension_mcp_servers(
    contributions: &ExtensionContributionSet,
    effective_grants: Option<&BTreeMap<String, GrantedCapabilities>>,
    project_trusted: bool,
    disabled: bool,
) -> Result<CollectedExtensionMcp, LoomError> {
    if disabled {
        return Ok(CollectedExtensionMcp::default());
    }

    let mut out = CollectedExtensionMcp::default();
    let mut owners: BTreeMap<String, String> = BTreeMap::new();

    for (ext_id, origin, contrib) in contributions.mcp_servers() {
        if origin.is_untrusted_project(project_trusted) {
            out.diagnostics.push(format!(
                "skipped MCP server `{}` from untrusted project extension `{ext_id}`",
                contrib.name
            ));
            continue;
        }
        if let Some(grants) = effective_grants
            && !grants
                .get(ext_id)
                .is_some_and(|grant| grant.contains(MCP_REGISTER))
        {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "extension `{ext_id}` MCP server `{}` requires capability `{MCP_REGISTER}`",
                    contrib.name
                ),
            )
            .with_phase(ErrorPhase::Setup));
        }
        contrib
            .validate()
            .map_err(|err| LoomError::config(format!("extension `{ext_id}`: {}", err.message)))?;
        let mut config: McpServerConfig =
            serde_json::from_value(contrib.config.clone()).map_err(|error| {
                LoomError::config(format!(
                    "extension `{ext_id}` declared invalid MCP server `{}`: {error}",
                    contrib.name
                ))
            })?;
        // Extension-declared servers must never self-authorize read-only hints.
        config.trust_annotations = false;

        let source_label = format!("extension:{ext_id}");
        let source_path = Path::new(&source_label);
        validate_server_config(source_path, &contrib.name, &config)?;
        validate_project_override(&contrib.name, None, &config, source_path, false).map_err(
            |err| {
                LoomError::new(
                    err.kind,
                    err.message
                        .replacen("project MCP config", "extension MCP config", 1),
                )
                .with_phase(ErrorPhase::Setup)
            },
        )?;

        if let Some(existing_owner) = owners.get(&contrib.name) {
            return Err(LoomError::config(format!(
                "MCP server `{}` is declared by both extensions `{existing_owner}` and `{ext_id}`",
                contrib.name
            )));
        }
        owners.insert(contrib.name.clone(), ext_id.to_string());
        out.servers.insert(contrib.name.clone(), config);
    }

    if !out.servers.is_empty() {
        loom_mcp::validate_server_names(&McpSettings {
            servers: out.servers.clone(),
        })?;
    }

    Ok(out)
}
