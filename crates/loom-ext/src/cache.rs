//! Extension data lifetimes: generation-scoped ephemeral state and host-backed
//! package cache access.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use loom_core::{ErrorKind, LoomError};
use serde_json::Value;

use crate::capability::{CACHE_READ, CACHE_WRITE, SESSION_READ, STATE_WRITE};
use crate::context::ExtensionContext;

/// In-memory ephemeral extension values keyed by
/// `(generation, extension id, key)`. The host shares one store across all
/// contexts in a generation and prunes older generations on reload.
pub type EphemeralStore = Arc<Mutex<HashMap<(u64, String, String), Value>>>;

/// Host-backed extension package cache. Keys are scoped by extension id by the
/// sink implementation; values persist across generations until the host
/// evicts or clears them.
pub trait CacheSink: Send + Sync {
    fn cache_get(&self, extension: &str, key: &str) -> Result<Option<Value>, LoomError>;
    fn cache_set(&self, extension: &str, key: &str, value: &Value) -> Result<(), LoomError>;
    fn cache_delete(&self, extension: &str, key: &str) -> Result<bool, LoomError>;
    fn cache_list(&self, extension: &str) -> Result<Vec<String>, LoomError>;
}

fn lock_ephemeral(store: &EphemeralStore) -> MutexGuard<'_, HashMap<(u64, String, String), Value>> {
    store.lock().unwrap_or_else(|error| error.into_inner())
}

fn validate_ephemeral_key(key: &str) -> Result<(), LoomError> {
    if key.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "ephemeral key must not be empty",
        ));
    }
    Ok(())
}

fn validate_cache_key(key: &str) -> Result<(), LoomError> {
    if key.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "cache key must not be empty",
        ));
    }
    if key.contains('\0') {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "cache key must not contain NUL",
        ));
    }
    Ok(())
}

impl ExtensionContext {
    fn require_ephemeral_store(&self) -> Result<EphemeralStore, LoomError> {
        self.ephemeral_store().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!("extension `{}` has no ephemeral store", self.extension_id()),
            )
        })
    }

    fn require_cache_sink(&self) -> Result<Arc<dyn CacheSink>, LoomError> {
        self.cache_sink().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!("extension `{}` has no cache sink", self.extension_id()),
            )
        })
    }

    fn ephemeral_key(&self, key: &str) -> (u64, String, String) {
        (
            self.generation().get(),
            self.extension_id().as_str().to_string(),
            key.to_string(),
        )
    }

    pub fn ephemeral_set(&self, key: &str, value: Value) -> Result<(), LoomError> {
        self.capabilities().require(STATE_WRITE)?;
        self.ensure_current()?;
        validate_ephemeral_key(key)?;
        let store = self.require_ephemeral_store()?;
        let key = self.ephemeral_key(key);
        lock_ephemeral(&store).insert(key, value);
        Ok(())
    }

    pub fn ephemeral_get(&self, key: &str) -> Result<Option<Value>, LoomError> {
        self.capabilities().require(SESSION_READ)?;
        self.ensure_current()?;
        validate_ephemeral_key(key)?;
        let store = self.require_ephemeral_store()?;
        let key = self.ephemeral_key(key);
        Ok(lock_ephemeral(&store).get(&key).cloned())
    }

    pub fn ephemeral_delete(&self, key: &str) -> Result<bool, LoomError> {
        self.capabilities().require(STATE_WRITE)?;
        self.ensure_current()?;
        validate_ephemeral_key(key)?;
        let store = self.require_ephemeral_store()?;
        let key = self.ephemeral_key(key);
        Ok(lock_ephemeral(&store).remove(&key).is_some())
    }

    pub fn ephemeral_clear(&self) -> Result<(), LoomError> {
        self.capabilities().require(STATE_WRITE)?;
        self.ensure_current()?;
        let store = self.require_ephemeral_store()?;
        let generation = self.generation().get();
        let extension = self.extension_id().as_str();
        lock_ephemeral(&store).retain(|(entry_generation, entry_extension, _), _| {
            *entry_generation != generation || entry_extension != extension
        });
        Ok(())
    }

    pub fn cache_get(&self, key: &str) -> Result<Option<Value>, LoomError> {
        self.capabilities().require(CACHE_READ)?;
        self.ensure_current()?;
        validate_cache_key(key)?;
        let sink = self.require_cache_sink()?;
        sink.cache_get(self.extension_id().as_str(), key)
    }

    pub fn cache_set(&self, key: &str, value: Value) -> Result<(), LoomError> {
        self.capabilities().require(CACHE_WRITE)?;
        self.ensure_current()?;
        validate_cache_key(key)?;
        let sink = self.require_cache_sink()?;
        sink.cache_set(self.extension_id().as_str(), key, &value)
    }

    pub fn cache_delete(&self, key: &str) -> Result<bool, LoomError> {
        self.capabilities().require(CACHE_WRITE)?;
        self.ensure_current()?;
        validate_cache_key(key)?;
        let sink = self.require_cache_sink()?;
        sink.cache_delete(self.extension_id().as_str(), key)
    }

    pub fn cache_list(&self) -> Result<Vec<String>, LoomError> {
        self.capabilities().require(CACHE_READ)?;
        self.ensure_current()?;
        let sink = self.require_cache_sink()?;
        sink.cache_list(self.extension_id().as_str())
    }
}
