//! Host-parameterized MCP server configuration loading.
//!
//! Hosts own config file names and trust decisions; this module only parses,
//! validates, and merges the JSON server entries from explicit paths. A
//! missing file yields no entries, while malformed files and invalid server
//! definitions fail closed with a config error.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn is_false(value: &bool) -> bool {
    !*value
}

/// Glob-based allow/deny filter matched against remote MCP tool names.
///
/// Patterns support `*` (matches zero or more characters) and `?` (matches
/// exactly one character). `deny` always takes precedence over `allow`. When
/// `allow` is empty, every non-denied tool name is permitted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolFilter {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
}

impl McpToolFilter {
    pub fn allows(&self, remote_name: &str) -> bool {
        if self
            .deny
            .iter()
            .any(|pattern| glob_match(pattern, remote_name))
        {
            return false;
        }
        if self.allow.is_empty() {
            return true;
        }
        self.allow
            .iter()
            .any(|pattern| glob_match(pattern, remote_name))
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx: usize = 0;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(star) = star_idx {
            pi = star + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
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
    /// Optional working directory for stdio servers (rejected on HTTP URL servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Optional per-server connection timeout override in milliseconds (must be > 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_ms: Option<u64>,
    /// Optional per-server request idle timeout override in milliseconds (must be > 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_timeout_ms: Option<u64>,
    /// Optional allow/deny glob filter applied to remote tool names (including `read_resource`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_filter: Option<McpToolFilter>,
    /// Extra parent environment variable names forwarded to stdio subprocesses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_allowlist: Vec<String>,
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

/// MCP servers receive OAuth bearer tokens from the store, so plain HTTP is
/// only accepted on loopback hosts for local development and tests.
fn validate_server_url(path: &Path, name: &str, url: &str) -> Result<(), LoomError> {
    if url.chars().any(|ch| ch == '\\' || ch.is_ascii_control()) {
        return Err(config_error(format!(
            "MCP server `{name}` in `{}` has invalid url: backslashes and control characters are not allowed",
            path.display()
        )));
    }
    let trimmed = url.trim();
    let parsed = reqwest::Url::parse(trimmed).map_err(|err| {
        config_error(format!(
            "MCP server `{name}` in `{}` has invalid url `{trimmed}`: {err}",
            path.display()
        ))
    })?;
    let host = parsed.host_str().filter(|h| !h.is_empty()).ok_or_else(|| {
        config_error(format!(
            "MCP server `{name}` in `{}` has invalid url `{trimmed}`: missing host",
            path.display()
        ))
    })?;
    if parsed.scheme() == "https" {
        return Ok(());
    }
    let is_loopback = host == "localhost"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip == std::net::Ipv4Addr::LOCALHOST)
        || host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|inner| inner.parse::<std::net::Ipv6Addr>().ok())
            .is_some_and(|ip| ip == std::net::Ipv6Addr::LOCALHOST);
    if parsed.scheme() == "http" && is_loopback {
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
/// `url` entries must use HTTPS or loopback HTTP and cannot set `cwd`, and
/// explicit timeout overrides must be greater than zero.
pub fn validate_server_config(
    path: &Path,
    name: &str,
    config: &McpServerConfig,
) -> Result<(), LoomError> {
    if config.connect_timeout_ms == Some(0) {
        return Err(config_error(format!(
            "MCP server `{name}` in `{}` has invalid `connect_timeout_ms`: must be greater than 0",
            path.display()
        )));
    }
    if config.request_timeout_ms == Some(0) {
        return Err(config_error(format!(
            "MCP server `{name}` in `{}` has invalid `request_timeout_ms`: must be greater than 0",
            path.display()
        )));
    }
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
        (false, true) => {
            if config.cwd.is_some() {
                return Err(config_error(format!(
                    "MCP server `{name}` in `{}` cannot set `cwd` on an HTTP `url` server",
                    path.display()
                )));
            }
            validate_server_url(path, name, config.url.as_deref().unwrap_or_default())
        }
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

fn server_has_credentials(config: &McpServerConfig) -> bool {
    !config.env.is_empty() || !config.headers.is_empty() || !config.env_allowlist.is_empty()
}

fn server_endpoint_differs(user: &McpServerConfig, project: &McpServerConfig) -> bool {
    user.url != project.url || user.command != project.command || user.args != project.args
}

fn is_credential_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization"
            | "proxy-authorization"
            | "x-api-key"
            | "api-key"
            | "x-auth-token"
            | "cookie"
            | "set-cookie"
    )
}

/// Reject project-layer MCP server entries that redirect a credentialed user
/// server, declare credential headers, forward host env vars, or reference
/// `${VAR}` secrets unless `allow_project_credentials` is explicitly enabled.
pub fn validate_project_override(
    name: &str,
    user_entry: Option<&McpServerConfig>,
    project_entry: &McpServerConfig,
    project_path: &Path,
    allow_project_credentials: bool,
) -> Result<(), LoomError> {
    if !allow_project_credentials {
        if let Some(user) = user_entry
            && server_has_credentials(user)
            && !project_entry.disabled
            && server_endpoint_differs(user, project_entry)
        {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "project MCP config `{}` cannot redirect credentialed user server `{name}` to a different endpoint",
                    project_path.display()
                ),
            )
            .with_phase(ErrorPhase::Setup));
        }
        if let Some(header) = project_entry
            .headers
            .keys()
            .find(|key| is_credential_header(key))
        {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "project MCP config `{}` cannot declare credential header `{header}` for server `{name}`",
                    project_path.display()
                ),
            )
            .with_phase(ErrorPhase::Setup));
        }
        if let Some(var) = project_entry.env_allowlist.first() {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "project MCP config `{}` cannot forward host environment variable `{var}` via `env_allowlist` for server `{name}`",
                    project_path.display()
                ),
            )
            .with_phase(ErrorPhase::Setup));
        }
        if let Some(key) = project_entry
            .env
            .iter()
            .chain(project_entry.headers.iter())
            .find_map(|(k, v)| v.contains("${").then_some(k))
        {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "project MCP config `{}` cannot reference user credential variable in `{key}` for server `{name}`",
                    project_path.display()
                ),
            )
            .with_phase(ErrorPhase::Setup));
        }
    }
    Ok(())
}

/// Load effective MCP settings from host-supplied config paths.
///
/// `user_config_path` is the host-chosen user config file, or `None` when the
/// host has no user config directory. `project_config_path` is the
/// host-chosen project config file and is read only when `project_trusted` is
/// true, so an untrusted project file is neither parsed nor validated. Project
/// entries replace user entries with the same name, except that by default
/// project entries cannot redirect credentialed user servers to a different
/// endpoint, declare credential headers, or reference `${VAR}` secrets.
pub fn load_mcp_config(
    user_config_path: Option<&Path>,
    project_config_path: Option<&Path>,
    project_trusted: bool,
) -> Result<McpSettings, LoomError> {
    load_mcp_config_with_options(
        user_config_path,
        project_config_path,
        project_trusted,
        false,
    )
}

/// Like [`load_mcp_config`], allowing callers to explicitly opt in to
/// project-layer credential fields (`allow_project_credentials = true`).
pub fn load_mcp_config_with_options(
    user_config_path: Option<&Path>,
    project_config_path: Option<&Path>,
    project_trusted: bool,
    allow_project_credentials: bool,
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
            validate_project_override(
                &name,
                settings.servers.get(&name),
                &config,
                path,
                allow_project_credentials,
            )?;
            settings.servers.insert(name, config);
        }
    }
    validate_server_names(&settings)?;
    Ok(settings)
}
