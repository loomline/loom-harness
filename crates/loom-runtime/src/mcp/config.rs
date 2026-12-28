//! Host-parameterized MCP configuration, file editing helpers, and the
//! file-backed OAuth token store.
//!
//! Server entry types, validation, and layered file loading delegate to
//! `loom_mcp`; the runtime adds explicit-path editing for `/mcp add|remove|
//! disable|enable` and a checked file token store wrapper.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use loom_core::LoomError;
use loom_mcp::{JsonFileOAuthTokenStore, OAuthToken, OAuthTokenStore};
use serde_json::{Map, Value};

pub use loom_mcp::{
    McpServerConfig, McpSettings, load_mcp_file, validate_server_config, validate_server_names,
};

/// Merges base (user/host) MCP settings with validated extension-contributed
/// servers. Base entries always take precedence on exact name or sanitized
/// namespace collision so extensions can never shadow or redirect user config.
pub(crate) fn merge_base_and_extension_servers(
    base: &McpSettings,
    extension_servers: &BTreeMap<String, McpServerConfig>,
) -> McpSettings {
    if extension_servers.is_empty() {
        return base.clone();
    }
    let mut servers = base.servers.clone();
    let base_namespaces: BTreeSet<String> = base
        .servers
        .keys()
        .map(|name| loom_mcp::mcp_namespace(name))
        .collect();
    for (name, config) in extension_servers {
        if base.servers.contains_key(name) {
            continue;
        }
        if base_namespaces.contains(&loom_mcp::mcp_namespace(name)) {
            continue;
        }
        servers.insert(name.clone(), config.clone());
    }
    McpSettings { servers }
}

const AUTH_FILE_NAME: &str = "mcp-auth.json";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn config_error(message: impl Into<String>) -> LoomError {
    LoomError::config(message)
}

/// Host-supplied MCP configuration for a runtime session or manager.
///
/// File-backed configs read the explicit host paths; injected settings bypass
/// files entirely. A manager is created only when the host supplies a config
/// with at least one source, so absence of MCP options means no MCP activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpConfig {
    /// Read optional user and project config files. The project file is read
    /// only when `project_trusted` is true.
    Paths {
        user_config_path: Option<PathBuf>,
        project_config_path: Option<PathBuf>,
        project_trusted: bool,
    },
    /// Use already-parsed server definitions without touching config files.
    Settings(McpSettings),
}

impl McpConfig {
    pub fn paths(
        user_config_path: Option<PathBuf>,
        project_config_path: Option<PathBuf>,
        project_trusted: bool,
    ) -> Self {
        Self::Paths {
            user_config_path,
            project_config_path,
            project_trusted,
        }
    }

    pub fn settings(settings: McpSettings) -> Self {
        Self::Settings(settings)
    }

    /// True when this config names at least one file source or injects
    /// settings; an empty path pair configures nothing.
    pub fn has_sources(&self) -> bool {
        match self {
            Self::Paths {
                user_config_path,
                project_config_path,
                ..
            } => user_config_path.is_some() || project_config_path.is_some(),
            Self::Settings(_) => true,
        }
    }

    pub fn user_config_path(&self) -> Option<&Path> {
        match self {
            Self::Paths {
                user_config_path, ..
            } => user_config_path.as_deref(),
            Self::Settings(_) => None,
        }
    }

    pub fn project_config_path(&self) -> Option<&Path> {
        match self {
            Self::Paths {
                project_config_path,
                ..
            } => project_config_path.as_deref(),
            Self::Settings(_) => None,
        }
    }

    pub fn project_trusted(&self) -> bool {
        match self {
            Self::Paths {
                project_trusted, ..
            } => *project_trusted,
            Self::Settings(_) => false,
        }
    }

    pub fn hint_path(&self) -> Option<&Path> {
        self.user_config_path()
            .or_else(|| self.project_config_path())
    }

    pub(crate) fn with_user_config_path(&self, path: Option<PathBuf>) -> Self {
        match self {
            Self::Paths {
                project_config_path,
                project_trusted,
                ..
            } => Self::Paths {
                user_config_path: path,
                project_config_path: project_config_path.clone(),
                project_trusted: *project_trusted,
            },
            Self::Settings(settings) => Self::Settings(settings.clone()),
        }
    }

    pub(crate) fn with_project_trusted(&self, project_trusted: bool) -> Self {
        match self {
            Self::Paths {
                user_config_path,
                project_config_path,
                ..
            } => Self::Paths {
                user_config_path: user_config_path.clone(),
                project_config_path: project_config_path.clone(),
                project_trusted,
            },
            Self::Settings(settings) => Self::Settings(settings.clone()),
        }
    }

    /// Load and validate effective settings. Missing files yield empty
    /// settings; malformed files, invalid entries, namespace collisions, and
    /// invalid injected settings fail closed.
    pub fn load(&self) -> Result<McpSettings, LoomError> {
        match self {
            Self::Paths {
                user_config_path,
                project_config_path,
                project_trusted,
            } => load_mcp_config(
                user_config_path.as_deref(),
                project_config_path.as_deref(),
                *project_trusted,
            ),
            Self::Settings(settings) => {
                let path = Path::new("<injected MCP settings>");
                for (name, config) in &settings.servers {
                    validate_server_config(path, name, config)?;
                }
                validate_server_names(settings)?;
                Ok(settings.clone())
            }
        }
    }
}

/// Load effective MCP settings from explicit host-chosen config paths.
pub fn load_mcp_config(
    user_config_path: Option<&Path>,
    project_config_path: Option<&Path>,
    project_trusted: bool,
) -> Result<McpSettings, LoomError> {
    loom_mcp::load_mcp_config(user_config_path, project_config_path, project_trusted)
}

/// Like [`load_mcp_config`], letting callers explicitly opt in to
/// project-layer credential fields (`allow_project_credentials = true`).
pub fn load_mcp_config_with_options(
    user_config_path: Option<&Path>,
    project_config_path: Option<&Path>,
    project_trusted: bool,
    allow_project_credentials: bool,
) -> Result<McpSettings, LoomError> {
    loom_mcp::load_mcp_config_with_options(
        user_config_path,
        project_config_path,
        project_trusted,
        allow_project_credentials,
    )
}

fn load_document(path: &Path) -> Result<Map<String, Value>, LoomError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => {
            return Err(config_error(format!(
                "failed to read MCP config `{}`: {error}",
                path.display()
            )));
        }
    };
    let value: Value = serde_json::from_str(&contents).map_err(|error| {
        config_error(format!(
            "failed to parse MCP config `{}`: {error}",
            path.display()
        ))
    })?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(config_error(format!(
            "invalid MCP config `{}`: expected a JSON object",
            path.display()
        ))),
    }
}

fn servers_object_mut<'a>(
    document: &'a mut Map<String, Value>,
    path: &Path,
) -> Result<&'a mut Map<String, Value>, LoomError> {
    let entry = document
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if entry.is_null() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().ok_or_else(|| {
        config_error(format!(
            "invalid MCP config `{}`: `mcpServers` must be an object",
            path.display()
        ))
    })
}

fn write_document(path: &Path, document: &Map<String, Value>) -> Result<(), LoomError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| {
        config_error(format!(
            "failed to create MCP config directory `{}`: {error}",
            parent.display()
        ))
    })?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("mcp-config.json");
    let sequence = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let temp = parent.join(format!(
        ".{file_name}.tmp-{}-{sequence}",
        std::process::id()
    ));
    let mut contents = serde_json::to_string_pretty(&Value::Object(document.clone()))
        .map_err(|error| config_error(format!("failed to serialize MCP config: {error}")))?;
    contents.push('\n');
    std::fs::write(&temp, contents).map_err(|error| {
        config_error(format!(
            "failed to write MCP config temp file `{}`: {error}",
            temp.display()
        ))
    })?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(config_error(format!(
            "failed to write MCP config `{}`: {error}",
            path.display()
        )));
    }
    Ok(())
}

/// Add or replace one server in a host-chosen user config file. Returns true
/// when an existing entry was replaced.
pub fn add_user_server(
    path: &Path,
    name: &str,
    config: &McpServerConfig,
) -> Result<bool, LoomError> {
    if name.trim().is_empty() {
        return Err(config_error("MCP server name must not be empty"));
    }
    validate_server_config(path, name, config)?;
    let mut document = load_document(path)?;
    let replaced = {
        let servers = servers_object_mut(&mut document, path)?;
        let replaced = servers.contains_key(name);
        let namespace = loom_mcp::mcp_namespace(name);
        for existing in servers.keys() {
            if existing != name && loom_mcp::mcp_namespace(existing) == namespace {
                return Err(config_error(format!(
                    "MCP server `{name}` collides with `{existing}` in tool namespace `{namespace}`"
                )));
            }
        }
        let value = serde_json::to_value(config)
            .map_err(|error| config_error(format!("failed to serialize MCP server: {error}")))?;
        servers.insert(name.to_string(), value);
        replaced
    };
    write_document(path, &document)?;
    Ok(replaced)
}

/// Remove one server from a host-chosen user config file. Returns true when
/// it existed.
pub fn remove_user_server(path: &Path, name: &str) -> Result<bool, LoomError> {
    if !path.exists() {
        return Ok(false);
    }
    let mut document = load_document(path)?;
    let existed = {
        let servers = servers_object_mut(&mut document, path)?;
        servers.remove(name).is_some()
    };
    if existed {
        write_document(path, &document)?;
    }
    Ok(existed)
}

/// Set or clear `disabled` on a user config entry. When the server is not yet
/// in the user file, `fallback` (for example the effective project entry) is
/// copied into the user file so the toggle can take effect; returns true when
/// a new user entry was created.
pub fn set_user_server_disabled(
    path: &Path,
    name: &str,
    disabled: bool,
    fallback: Option<&McpServerConfig>,
) -> Result<bool, LoomError> {
    let mut document = load_document(path)?;
    let created = {
        let servers = servers_object_mut(&mut document, path)?;
        if let Some(entry) = servers.get_mut(name) {
            let object = entry.as_object_mut().ok_or_else(|| {
                config_error(format!(
                    "invalid MCP server `{name}` in `{}`: expected an object",
                    path.display()
                ))
            })?;
            if disabled {
                object.insert("disabled".to_string(), Value::Bool(true));
            } else {
                object.remove("disabled");
            }
            false
        } else {
            let Some(fallback) = fallback else {
                return Err(config_error(format!("unknown MCP server: {name}")));
            };
            let mut config = fallback.clone();
            config.disabled = disabled;
            validate_server_config(path, name, &config)?;
            let value = serde_json::to_value(&config).map_err(|error| {
                config_error(format!("failed to serialize MCP server: {error}"))
            })?;
            servers.insert(name.to_string(), value);
            true
        }
    };
    write_document(path, &document)?;
    Ok(created)
}

/// Checked file-backed OAuth token store wrapper over
/// [`loom_mcp::JsonFileOAuthTokenStore`].
///
/// `load_checked` and `load_for_endpoint_checked` forward to the underlying
/// store so corrupt or unreadable token files surface as config errors instead
/// of looking like an absent token.
pub struct FileOAuthTokenStore {
    inner: JsonFileOAuthTokenStore,
}

impl FileOAuthTokenStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            inner: JsonFileOAuthTokenStore::new(path),
        }
    }

    pub fn for_config_dir(config_dir: &Path) -> Self {
        Self::new(config_dir.join(AUTH_FILE_NAME))
    }

    pub fn path(&self) -> &Path {
        self.inner.path()
    }
}

impl OAuthTokenStore for FileOAuthTokenStore {
    fn load(&self, server: &str) -> Option<OAuthToken> {
        self.inner.load(server)
    }

    fn load_checked(&self, server: &str) -> Result<Option<OAuthToken>, LoomError> {
        self.inner.load_checked(server)
    }

    fn save(&self, server: &str, token: &OAuthToken) -> Result<(), LoomError> {
        self.inner.save(server, token)
    }

    fn clear(&self, server: &str) -> Result<(), LoomError> {
        self.inner.clear(server)
    }

    fn load_for_endpoint(&self, server: &str, endpoint: &str) -> Option<OAuthToken> {
        self.inner.load_for_endpoint(server, endpoint)
    }

    fn load_for_endpoint_checked(
        &self,
        server: &str,
        endpoint: &str,
    ) -> Result<Option<OAuthToken>, LoomError> {
        self.inner.load_for_endpoint_checked(server, endpoint)
    }

    fn save_for_endpoint(
        &self,
        server: &str,
        endpoint: &str,
        token: &OAuthToken,
    ) -> Result<(), LoomError> {
        self.inner.save_for_endpoint(server, endpoint, token)
    }
}
