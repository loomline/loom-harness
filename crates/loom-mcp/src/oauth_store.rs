//! Reusable MCP OAuth token stores: an in-memory store for tests and a
//! path-based JSON file store with atomic private writes.
//!
//! Both stores bind tokens saved with [`OAuthTokenStore::save_for_endpoint`] to
//! the endpoint that issued them so a same-named server pointing at a
//! different URL cannot reuse the token. Base `save` keeps an existing
//! endpoint binding for refresh flows.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use loom_core::LoomError;
use serde::{Deserialize, Serialize};

use crate::http::{OAuthToken, OAuthTokenStore};

#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
struct StoredEntry {
    token: OAuthToken,
    endpoint: Option<String>,
}

#[derive(Default)]
pub struct MemoryOAuthTokenStore {
    entries: Mutex<BTreeMap<String, StoredEntry>>,
}

impl MemoryOAuthTokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, StoredEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn insert(&self, server: impl Into<String>, token: OAuthToken) {
        let mut entries = self.lock();
        let server = server.into();
        let endpoint = entries
            .get(&server)
            .and_then(|existing| existing.endpoint.clone());
        entries.insert(server, StoredEntry { token, endpoint });
    }

    pub fn insert_for_endpoint(
        &self,
        server: impl Into<String>,
        endpoint: impl Into<String>,
        token: OAuthToken,
    ) {
        self.lock().insert(
            server.into(),
            StoredEntry {
                token,
                endpoint: Some(endpoint.into()),
            },
        );
    }

    pub fn snapshot(&self, server: &str) -> Option<OAuthToken> {
        self.lock().get(server).map(|entry| entry.token.clone())
    }
}

impl OAuthTokenStore for MemoryOAuthTokenStore {
    fn load(&self, server: &str) -> Option<OAuthToken> {
        self.snapshot(server)
    }

    fn save(&self, server: &str, token: &OAuthToken) -> Result<(), LoomError> {
        let mut entries = self.lock();
        let endpoint = entries.get(server).and_then(|entry| entry.endpoint.clone());
        entries.insert(
            server.to_string(),
            StoredEntry {
                token: token.clone(),
                endpoint,
            },
        );
        Ok(())
    }

    fn clear(&self, server: &str) -> Result<(), LoomError> {
        self.lock().remove(server);
        Ok(())
    }

    fn load_for_endpoint(&self, server: &str, endpoint: &str) -> Option<OAuthToken> {
        let entries = self.lock();
        let entry = entries.get(server)?;
        if entry.endpoint.as_deref() != Some(endpoint) {
            return None;
        }
        Some(entry.token.clone())
    }

    fn save_for_endpoint(
        &self,
        server: &str,
        endpoint: &str,
        token: &OAuthToken,
    ) -> Result<(), LoomError> {
        self.insert_for_endpoint(server, endpoint, token.clone());
        Ok(())
    }
}

/// File-backed OAuth token store. The document is a JSON object keyed by
/// server name; each entry keeps token fields plus an optional endpoint.
pub struct JsonFileOAuthTokenStore {
    path: PathBuf,
    lock: Mutex<()>,
}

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

impl JsonFileOAuthTokenStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn read_tokens(&self) -> Result<BTreeMap<String, StoredToken>, LoomError> {
        let contents = match std::fs::read_to_string(&self.path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BTreeMap::new());
            }
            Err(error) => {
                return Err(config_error(format!(
                    "failed to read MCP OAuth token file `{}`: {error}",
                    self.path.display()
                )));
            }
        };
        serde_json::from_str(&contents).map_err(|error| {
            config_error(format!(
                "invalid MCP OAuth token file `{}`: {error}",
                self.path.display()
            ))
        })
    }

    fn write_tokens(&self, tokens: &BTreeMap<String, StoredToken>) -> Result<(), LoomError> {
        let parent = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|error| {
            config_error(format!(
                "failed to create MCP OAuth token directory `{}`: {error}",
                parent.display()
            ))
        })?;
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("mcp-auth.json");
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let temp = parent.join(format!(
            ".{file_name}.tmp-{}-{sequence}",
            std::process::id()
        ));
        let mut contents = serde_json::to_string_pretty(tokens).map_err(|error| {
            config_error(format!("failed to serialize MCP OAuth tokens: {error}"))
        })?;
        contents.push('\n');
        let write_result = write_private_file(&temp, &contents);
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&temp);
            return Err(config_error(format!(
                "failed to write MCP OAuth token temp file `{}`: {error}",
                temp.display()
            )));
        }
        if let Err(error) = std::fs::rename(&temp, &self.path) {
            let _ = std::fs::remove_file(&temp);
            return Err(config_error(format!(
                "failed to write MCP OAuth token file `{}`: {error}",
                self.path.display()
            )));
        }
        Ok(())
    }
}

impl OAuthTokenStore for JsonFileOAuthTokenStore {
    fn load(&self, server: &str) -> Option<OAuthToken> {
        self.load_checked(server).ok().flatten()
    }

    fn load_checked(&self, server: &str) -> Result<Option<OAuthToken>, LoomError> {
        let _guard = self.lock();
        Ok(self
            .read_tokens()?
            .remove(server)
            .map(StoredToken::into_token))
    }

    fn save(&self, server: &str, token: &OAuthToken) -> Result<(), LoomError> {
        let _guard = self.lock();
        let mut tokens = self.read_tokens()?;
        let endpoint = tokens
            .get(server)
            .and_then(|existing| existing.endpoint.clone());
        tokens.insert(server.to_string(), StoredToken::new(token, endpoint));
        self.write_tokens(&tokens)
    }

    fn clear(&self, server: &str) -> Result<(), LoomError> {
        let _guard = self.lock();
        let mut tokens = self.read_tokens()?;
        if tokens.remove(server).is_some() {
            self.write_tokens(&tokens)?;
        }
        Ok(())
    }

    fn load_for_endpoint(&self, server: &str, endpoint: &str) -> Option<OAuthToken> {
        self.load_for_endpoint_checked(server, endpoint)
            .ok()
            .flatten()
    }

    fn load_for_endpoint_checked(
        &self,
        server: &str,
        endpoint: &str,
    ) -> Result<Option<OAuthToken>, LoomError> {
        let _guard = self.lock();
        let Some(stored) = self.read_tokens()?.remove(server) else {
            return Ok(None);
        };
        if stored.endpoint.as_deref() != Some(endpoint) {
            return Ok(None);
        }
        Ok(Some(stored.into_token()))
    }

    fn save_for_endpoint(
        &self,
        server: &str,
        endpoint: &str,
        token: &OAuthToken,
    ) -> Result<(), LoomError> {
        let _guard = self.lock();
        let mut tokens = self.read_tokens()?;
        tokens.insert(
            server.to_string(),
            StoredToken::new(token, Some(endpoint.to_string())),
        );
        self.write_tokens(&tokens)
    }
}

fn write_private_file(path: &Path, contents: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(PRIVATE_FILE_MODE)
            .open(path)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)
    }
}

fn config_error(message: impl Into<String>) -> LoomError {
    LoomError::config(message)
}
