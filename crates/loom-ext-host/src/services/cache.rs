//! Scoped key-value cache services with reversible percent-encoding so
//! arbitrary extension IDs (including `@`, `/`, `:`, `.`) round-trip safely.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use async_trait::async_trait;
use loom_ext::abi::{AbiExecutionScope, CacheService, ServiceCall, ServiceError, ServiceHandler};
use serde_json::{Value, json};
use tokio::fs;

/// Losslessly encodes an arbitrary identifier or cache key into a
/// filesystem-safe path segment.
///
/// Only ASCII alphanumerics, `-`, and `_` remain unescaped; every other byte
/// (including `@`, `/`, `\`, `:`, `.`, and `%`) is encoded as `%XX`.
pub fn encode_cache_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(hex_upper(byte >> 4));
            out.push(hex_upper(byte & 0x0f));
        }
    }
    out
}

/// Decodes a segment produced by [`encode_cache_segment`].
pub fn decode_cache_segment(encoded: &str) -> Result<String, ServiceError> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return Err(ServiceError::InvalidParams(format!(
                    "truncated escape sequence in cache segment `{encoded}`"
                )));
            }
            let hi = from_hex(bytes[idx + 1]).ok_or_else(|| {
                ServiceError::InvalidParams(format!("invalid hex escape in `{encoded}`"))
            })?;
            let lo = from_hex(bytes[idx + 2]).ok_or_else(|| {
                ServiceError::InvalidParams(format!("invalid hex escape in `{encoded}`"))
            })?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).map_err(|err| {
        ServiceError::InvalidParams(format!("cache segment is not valid UTF-8: {err}"))
    })
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => unreachable!(),
    }
}

fn from_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn validate_non_empty(label: &str, value: &str) -> Result<(), ServiceError> {
    if value.is_empty() {
        return Err(ServiceError::InvalidParams(format!(
            "cache {label} must not be empty"
        )));
    }
    Ok(())
}

/// Pure in-memory [`CacheService`] keyed by `(session_id, extension_id, key)`.
pub struct MemoryCacheService {
    entries: RwLock<HashMap<(String, String, String), Value>>,
}

impl MemoryCacheService {
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
        }
    }

    fn entry_key(
        scope: &AbiExecutionScope,
        extension_id: &str,
        key: &str,
    ) -> Result<(String, String, String), ServiceError> {
        validate_non_empty("extension_id", extension_id)?;
        validate_non_empty("key", key)?;
        Ok((
            encode_cache_segment(&scope.session_id),
            encode_cache_segment(extension_id),
            encode_cache_segment(key),
        ))
    }
}

impl Default for MemoryCacheService {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl CacheService for MemoryCacheService {
    async fn get(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        key: &str,
    ) -> Result<Option<Value>, ServiceError> {
        let entry_key = Self::entry_key(scope, extension_id, key)?;
        Ok(self
            .entries
            .read()
            .expect("memory cache lock poisoned")
            .get(&entry_key)
            .cloned())
    }

    async fn set(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        key: &str,
        value: Value,
    ) -> Result<(), ServiceError> {
        let entry_key = Self::entry_key(scope, extension_id, key)?;
        self.entries
            .write()
            .expect("memory cache lock poisoned")
            .insert(entry_key, value);
        Ok(())
    }

    async fn delete(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        key: &str,
    ) -> Result<bool, ServiceError> {
        let entry_key = Self::entry_key(scope, extension_id, key)?;
        Ok(self
            .entries
            .write()
            .expect("memory cache lock poisoned")
            .remove(&entry_key)
            .is_some())
    }

    async fn list(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
    ) -> Result<Vec<String>, ServiceError> {
        validate_non_empty("extension_id", extension_id)?;
        let session_seg = encode_cache_segment(&scope.session_id);
        let ext_seg = encode_cache_segment(extension_id);
        let mut keys = Vec::new();
        for (sess, ext, encoded_key) in self
            .entries
            .read()
            .expect("memory cache lock poisoned")
            .keys()
        {
            if sess == &session_seg && ext == &ext_seg {
                keys.push(decode_cache_segment(encoded_key)?);
            }
        }
        keys.sort();
        Ok(keys)
    }
}

#[async_trait]
impl ServiceHandler for MemoryCacheService {
    fn service_name(&self) -> &str {
        "cache"
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        cache_required_capability(method)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        dispatch_cache_call(self, call).await
    }
}

/// Filesystem-backed [`CacheService`] that creates directories lazily on write.
pub struct FsCacheService {
    root: PathBuf,
}

impl FsCacheService {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn entry_path(
        &self,
        _scope: &AbiExecutionScope,
        extension_id: &str,
        key: &str,
    ) -> Result<PathBuf, ServiceError> {
        validate_non_empty("extension_id", extension_id)?;
        validate_non_empty("key", key)?;
        Ok(self
            .root
            .join(encode_cache_segment(extension_id))
            .join(format!("{}.json", encode_cache_segment(key))))
    }
}

#[async_trait]
impl CacheService for FsCacheService {
    async fn get(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        key: &str,
    ) -> Result<Option<Value>, ServiceError> {
        let path = self.entry_path(scope, extension_id, key)?;
        let raw = match fs::read_to_string(&path).await {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(ServiceError::Internal(format!(
                    "failed to read cache entry `{}`: {err}",
                    path.display()
                )));
            }
        };
        let value = serde_json::from_str(&raw).map_err(|err| {
            ServiceError::Internal(format!(
                "failed to decode cache entry `{}`: {err}",
                path.display()
            ))
        })?;
        Ok(Some(value))
    }

    async fn set(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        key: &str,
        value: Value,
    ) -> Result<(), ServiceError> {
        let path = self.entry_path(scope, extension_id, key)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await.map_err(|err| {
                ServiceError::Internal(format!(
                    "failed to create cache directory `{}`: {err}",
                    parent.display()
                ))
            })?;
        }
        let encoded = serde_json::to_vec(&value).map_err(|err| {
            ServiceError::Internal(format!("failed to encode cache value: {err}"))
        })?;
        fs::write(&path, encoded).await.map_err(|err| {
            ServiceError::Internal(format!(
                "failed to write cache entry `{}`: {err}",
                path.display()
            ))
        })
    }

    async fn delete(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        key: &str,
    ) -> Result<bool, ServiceError> {
        let path = self.entry_path(scope, extension_id, key)?;
        match fs::remove_file(&path).await {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(ServiceError::Internal(format!(
                "failed to remove cache entry `{}`: {err}",
                path.display()
            ))),
        }
    }

    async fn list(
        &self,
        _scope: &AbiExecutionScope,
        extension_id: &str,
    ) -> Result<Vec<String>, ServiceError> {
        validate_non_empty("extension_id", extension_id)?;
        let dir = self.root.join(encode_cache_segment(extension_id));
        let mut entries = match fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(ServiceError::Internal(format!(
                    "failed to read cache directory `{}`: {err}",
                    dir.display()
                )));
            }
        };
        let mut keys = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(|err| {
            ServiceError::Internal(format!(
                "failed to read cache directory `{}`: {err}",
                dir.display()
            ))
        })? {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(encoded) = name.strip_suffix(".json") else {
                continue;
            };
            keys.push(decode_cache_segment(encoded)?);
        }
        keys.sort();
        Ok(keys)
    }
}

#[async_trait]
impl ServiceHandler for FsCacheService {
    fn service_name(&self) -> &str {
        "cache"
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        cache_required_capability(method)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        dispatch_cache_call(self, call).await
    }
}

fn cache_required_capability(method: &str) -> Option<&'static str> {
    match method {
        "get" | "list" => Some("cache:read"),
        "set" | "delete" => Some("cache:write"),
        _ => None,
    }
}

async fn dispatch_cache_call(
    service: &impl CacheService,
    call: ServiceCall,
) -> Result<Value, ServiceError> {
    if call.method == "list" {
        let keys = service.list(&call.scope, &call.extension_id).await?;
        return Ok(json!({ "keys": keys }));
    }
    let key = call
        .params
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ServiceError::InvalidParams(format!("cache.{} requires string `key`", call.method))
        })?;
    match call.method.as_str() {
        "get" => {
            let value = service.get(&call.scope, &call.extension_id, key).await?;
            Ok(json!({ "value": value }))
        }
        "set" => {
            let value = call.params.get("value").cloned().unwrap_or(Value::Null);
            service
                .set(&call.scope, &call.extension_id, key, value)
                .await?;
            Ok(json!({ "ok": true }))
        }
        "delete" => {
            let deleted = service.delete(&call.scope, &call.extension_id, key).await?;
            Ok(json!({ "deleted": deleted }))
        }
        other => Err(ServiceError::NotFound(format!(
            "unknown cache method `{other}`"
        ))),
    }
}
