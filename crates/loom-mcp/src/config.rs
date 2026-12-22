//! Host-parameterized MCP server configuration loading.
//!
//! Hosts own config file names and trust decisions; this module only parses,
//! validates, and merges the JSON server entries from explicit paths. A
//! missing file yields no entries, while malformed files and invalid server
//! definitions fail closed with a config error.

use std::collections::BTreeMap;
use std::path::Path;

use loom_core::LoomError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn is_false(value: &bool) -> bool {
    !*value
}

pub(crate) fn config_error(message: impl Into<String>) -> LoomError {
    LoomError::config(message)
}

/// One server entry from a host's MCP config file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub disabled: bool,
    /// Whether this server's `readOnlyHint: true` tool annotations may be
    /// trusted for policy decisions such as plan mode and default approval.
    /// Defaults to `false` so servers cannot self-authorize read-only access.
    #[serde(default, skip_serializing_if = "is_false")]
    pub trust_annotations: bool,
}

impl McpServerConfig {
    pub fn command(
        command: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            command: Some(command.into()),
            args: args.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    pub fn url(url: impl Into<String>) -> Self {
        Self {
            url: Some(url.into()),
            ..Self::default()
        }
    }
}

/// Effective MCP configuration after merging the host-supplied layers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpSettings {
    pub servers: BTreeMap<String, McpServerConfig>,
}

fn has_non_empty(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|text| !text.trim().is_empty())
}

fn url_host(authority: &str) -> Option<String> {
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = hostport.strip_prefix('[') {
        let end = rest.find(']')?;
        return Some(format!("[{}]", rest[..end].to_ascii_lowercase()));
    }
    let host = hostport.split(':').next().unwrap_or("");
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// MCP servers receive OAuth bearer tokens from the store, so plain HTTP is
/// only accepted on loopback hosts for local development and tests.
fn validate_server_url(path: &Path, name: &str, url: &str) -> Result<(), LoomError> {
    let trimmed = url.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(config_error(format!(
            "MCP server `{name}` in `{}` has invalid url `{trimmed}`: expected https or loopback http",
            path.display()
        )));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = url_host(authority).ok_or_else(|| {
        config_error(format!(
            "MCP server `{name}` in `{}` has invalid url `{trimmed}`: missing host",
            path.display()
        ))
    })?;
    if scheme.eq_ignore_ascii_case("https") {
        return Ok(());
    }
    if scheme.eq_ignore_ascii_case("http")
        && matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]" | "::1")
    {
        return Ok(());
    }
    Err(config_error(format!(
        "MCP server `{name}` in `{}` url `{trimmed}` must use https, or http only on localhost, 127.0.0.1, or [::1]",
        path.display()
    )))
}

/// Validate that sanitized server names do not contain the namespace separator
/// `__` and that sanitized server namespaces do not collide.
pub fn validate_server_names(settings: &McpSettings) -> Result<(), LoomError> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for name in settings.servers.keys() {
        let sanitized = crate::sanitize_tool_name(name);
        if sanitized.contains("__") {
            return Err(config_error(format!(
                "MCP server name `{name}` contains `__` after sanitization (`{sanitized}`), which is reserved as the tool namespace separator"
            )));
        }
        let namespace = crate::mcp_namespace(name);
        if let Some(existing) = seen.insert(namespace.clone(), name.as_str())
            && existing != name.as_str()
        {
            return Err(config_error(format!(
                "MCP servers `{existing}` and `{name}` collide in tool namespace `{namespace}`"
            )));
        }
    }
    Ok(())
}

/// Validate one server entry: exactly one of `command` or `url` must be set,
/// and `url` entries must use HTTPS or loopback HTTP.
pub fn validate_server_config(
    path: &Path,
    name: &str,
    config: &McpServerConfig,
) -> Result<(), LoomError> {
    match (has_non_empty(&config.command), has_non_empty(&config.url)) {
        (false, false) => Err(config_error(format!(
            "MCP server `{name}` in `{}` must define either `command` or `url`",
            path.display()
        ))),
        (true, true) => Err(config_error(format!(
            "MCP server `{name}` in `{}` must define only one of `command` or `url`",
            path.display()
        ))),
        (true, false) => Ok(()),
        (false, true) => validate_server_url(path, name, config.url.as_deref().unwrap_or_default()),
    }
}

/// Load one MCP config file. Missing files return `Ok(None)`.
pub fn load_mcp_file(path: &Path) -> Result<Option<McpSettings>, LoomError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(config_error(format!(
                "failed to read MCP config `{}`: {error}",
                path.display()
            )));
        }
    };
    let root: Value = serde_json::from_str(&contents).map_err(|error| {
        config_error(format!(
            "failed to parse MCP config `{}`: {error}",
            path.display()
        ))
    })?;
    let object = root.as_object().ok_or_else(|| {
        config_error(format!(
            "invalid MCP config `{}`: expected a JSON object",
            path.display()
        ))
    })?;
    let servers_value = match object.get("mcpServers") {
        None | Some(Value::Null) => return Ok(Some(McpSettings::default())),
        Some(value) => value,
    };
    let servers_object = servers_value.as_object().ok_or_else(|| {
        config_error(format!(
            "invalid MCP config `{}`: `mcpServers` must be an object",
            path.display()
        ))
    })?;
    let mut servers = BTreeMap::new();
    for (name, value) in servers_object {
        let config: McpServerConfig = serde_json::from_value(value.clone()).map_err(|error| {
            config_error(format!(
                "invalid MCP server `{name}` in `{}`: {error}",
                path.display()
            ))
        })?;
        validate_server_config(path, name, &config)?;
        servers.insert(name.clone(), config);
    }
    let settings = McpSettings { servers };
    validate_server_names(&settings)?;
    Ok(Some(settings))
}

/// Load effective MCP settings from host-supplied config paths.
///
/// `user_config_path` is the host-chosen user config file, or `None` when the
/// host has no user config directory. `project_config_path` is the
/// host-chosen project config file and is read only when `project_trusted` is
/// true, so an untrusted project file is neither parsed nor validated. Project
/// entries replace user entries with the same name. Missing files yield no
/// entries; malformed files, invalid entries, and namespace collisions fail
/// closed.
pub fn load_mcp_config(
    user_config_path: Option<&Path>,
    project_config_path: Option<&Path>,
    project_trusted: bool,
) -> Result<McpSettings, LoomError> {
    let mut settings = match user_config_path {
        Some(path) => load_mcp_file(path)?.unwrap_or_default(),
        None => McpSettings::default(),
    };
    if project_trusted
        && let Some(path) = project_config_path
        && let Some(project) = load_mcp_file(path)?
    {
        for (name, config) in project.servers {
            settings.servers.insert(name, config);
        }
    }
    validate_server_names(&settings)?;
    Ok(settings)
}
