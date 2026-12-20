//! `mcp.json` loading/editing and the file-backed OAuth token store.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use loom_core::LoomError;
use loom_layout::WorkspaceLayout;
use loom_mcp::{OAuthToken, OAuthTokenStore};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const AUTH_FILE_NAME: &str = "mcp-auth.json";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn is_false(value: &bool) -> bool {
    !*value
}

pub(crate) fn config_error(message: impl Into<String>) -> LoomError {
    LoomError::config(message)
}

/// One server entry from `mcp.json`.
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

/// Effective MCP configuration after merging the user and project layers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpSettings {
    pub servers: BTreeMap<String, McpServerConfig>,
}

pub fn user_mcp_config_path(user_config_dir: &Path) -> PathBuf {
    user_config_dir.join("mcp.json")
}

/// Project MCP config under the host-chosen state directory. The state
/// directory name comes from the explicit layout, never an implicit default.
pub fn project_mcp_config_path(layout: &WorkspaceLayout) -> PathBuf {
    layout.state_dir().join("mcp.json")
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

/// Validate one server entry: exactly one of `command` or `url` must be set,
/// and `url` entries must use HTTPS or loopback HTTP.
pub fn validate_server_names(settings: &McpSettings) -> Result<(), LoomError> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for name in settings.servers.keys() {
        let namespace = loom_mcp::mcp_namespace(name);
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

/// Load one `mcp.json` file. Missing files return `Ok(None)`.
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

/// Load effective MCP settings from the explicit layout: the user file under
/// `layout.config_dir()` when one was supplied, and the project file under the
/// layout's state directory only when `project_trusted` is true. Project
/// entries replace user entries with the same name.
pub fn load_mcp_config(
    layout: &WorkspaceLayout,
    project_trusted: bool,
) -> Result<McpSettings, LoomError> {
    let mut settings = match layout.config_dir() {
        Some(dir) => load_mcp_file(&user_mcp_config_path(dir))?.unwrap_or_default(),
        None => McpSettings::default(),
    };
    if project_trusted && let Some(project) = load_mcp_file(&project_mcp_config_path(layout))? {
        for (name, config) in project.servers {
            settings.servers.insert(name, config);
        }
    }
    validate_server_names(&settings)?;
    Ok(settings)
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

#[cfg(unix)]
fn write_private_file(path: &Path, contents: &str, mode: u32) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    file.write_all(contents.as_bytes())?;
    file.flush()?;
    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn write_document_with_mode(
    path: &Path,
    document: &Map<String, Value>,
    mode: Option<u32>,
) -> Result<(), LoomError> {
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
        .unwrap_or("mcp.json");
    let sequence = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let temp = parent.join(format!(
        ".{file_name}.tmp-{}-{sequence}",
        std::process::id()
    ));
    let mut contents = serde_json::to_string_pretty(&Value::Object(document.clone()))
        .map_err(|error| config_error(format!("failed to serialize MCP config: {error}")))?;
    contents.push('\n');
    let write_result = match mode {
        #[cfg(unix)]
        Some(mode) => write_private_file(&temp, &contents, mode),
        _ => std::fs::write(&temp, contents),
    };
    write_result.map_err(|error| {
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

fn write_document(path: &Path, document: &Map<String, Value>) -> Result<(), LoomError> {
    write_document_with_mode(path, document, None)
}

/// Add or replace one server in the user `mcp.json`. Returns true when an
/// existing entry was replaced.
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

/// Remove one server from the user `mcp.json`. Returns true when it existed.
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

/// Set or clear `disabled` on a user `mcp.json` entry. When the server is not
/// yet in the user file, `fallback` (for example the effective project entry)
/// is copied into the user file so the toggle can take effect; returns true
/// when a new user entry was created.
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

/// File-backed OAuth token store at `<config_dir>/mcp-auth.json`.
pub struct FileOAuthTokenStore {
    path: PathBuf,
    lock: Mutex<()>,
}

/// Each stored entry keeps the token fields at the top level and, when saved
/// through `save_for_endpoint`, binds it to the server URL that issued it so a
/// same-named project override cannot reuse the token for another endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredToken {
    access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
}

impl StoredToken {
    fn new(token: &OAuthToken, endpoint: Option<String>) -> Self {
        Self {
            access_token: token.access_token.clone(),
            refresh_token: token.refresh_token.clone(),
            expires_at: token.expires_at,
            token_type: token.token_type.clone(),
            endpoint,
        }
    }

    fn into_token(self) -> OAuthToken {
        OAuthToken {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            expires_at: self.expires_at,
            token_type: self.token_type,
        }
    }
}

impl FileOAuthTokenStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn for_config_dir(config_dir: &Path) -> Self {
        Self::new(config_dir.join(AUTH_FILE_NAME))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_tokens(&self) -> Result<BTreeMap<String, StoredToken>, LoomError> {
        let document = load_document(&self.path)?;
        let mut tokens = BTreeMap::new();
        for (server, value) in document {
            let token: StoredToken = serde_json::from_value(value).map_err(|error| {
                config_error(format!(
                    "invalid MCP auth token for `{server}` in `{}`: {error}",
                    self.path.display()
                ))
            })?;
            tokens.insert(server, token);
        }
        Ok(tokens)
    }

    fn write_tokens(&self, tokens: &BTreeMap<String, StoredToken>) -> Result<(), LoomError> {
        let mut document = Map::new();
        for (server, token) in tokens {
            let value = serde_json::to_value(token)
                .map_err(|error| config_error(format!("failed to serialize MCP token: {error}")))?;
            document.insert(server.clone(), value);
        }
        write_document_with_mode(&self.path, &document, Some(0o600))
    }
}

impl OAuthTokenStore for FileOAuthTokenStore {
    fn load(&self, server: &str) -> Option<OAuthToken> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.read_tokens()
            .ok()?
            .remove(server)
            .map(StoredToken::into_token)
    }

    fn save(&self, server: &str, token: &OAuthToken) -> Result<(), LoomError> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut tokens = self.read_tokens()?;
        // Preserve an existing endpoint binding so a refresh that uses the
        // base `save` method keeps the token visible to `load_for_endpoint`.
        let endpoint = tokens
            .get(server)
            .and_then(|existing| existing.endpoint.clone());
        tokens.insert(server.to_string(), StoredToken::new(token, endpoint));
        self.write_tokens(&tokens)
    }

    fn load_for_endpoint(&self, server: &str, endpoint: &str) -> Option<OAuthToken> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let stored = self.read_tokens().ok()?.remove(server)?;
        if stored.endpoint.as_deref() != Some(endpoint) {
            return None;
        }
        Some(stored.into_token())
    }

    fn save_for_endpoint(
        &self,
        server: &str,
        endpoint: &str,
        token: &OAuthToken,
    ) -> Result<(), LoomError> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut tokens = self.read_tokens()?;
        tokens.insert(
            server.to_string(),
            StoredToken::new(token, Some(endpoint.to_string())),
        );
        self.write_tokens(&tokens)
    }

    fn clear(&self, server: &str) -> Result<(), LoomError> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut tokens = self.read_tokens()?;
        if tokens.remove(server).is_some() {
            self.write_tokens(&tokens)?;
        }
        Ok(())
    }
}
