//! Resolved MCP server entries, transport fingerprints, and config diffing.
//!
//! Credentials referenced with `${VAR}` are resolved into memory-only copies
//! and included in [`TransportFingerprint`] so secret rotations trigger a
//! targeted reconnect without ever persisting resolved secrets back to disk.

use std::path::{Path, PathBuf};
use std::time::Duration;

use loom_mcp::{
    DEFAULT_REQUEST_TIMEOUT_MS, McpServerConfig, McpToolFilter, resolve_server_credentials,
};
use ring::digest::{SHA256, digest};

/// SHA-256 hash over every transport-affecting resolved field of one server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TransportFingerprint([u8; 32]);

/// Non-transport config fields that only affect tool wrapping/filtering.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WrapperConfig {
    pub(crate) trust_annotations: bool,
    pub(crate) tool_filter: Option<McpToolFilter>,
}

/// Memory-only resolved configuration for one enabled server entry.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedServerEntry {
    pub(crate) effective_config: McpServerConfig,
    pub(crate) fingerprint: TransportFingerprint,
    pub(crate) wrapper: WrapperConfig,
    pub(crate) connect_timeout: Duration,
}

fn push_opt_str(buf: &mut Vec<u8>, value: Option<&str>) {
    match value {
        Some(text) => {
            buf.push(1);
            push_bytes(buf, text.as_bytes());
        }
        None => buf.push(0),
    }
}

fn push_opt_u64(buf: &mut Vec<u8>, value: Option<u64>) {
    match value {
        Some(n) => {
            buf.push(1);
            buf.extend_from_slice(&n.to_le_bytes());
        }
        None => buf.push(0),
    }
}

fn push_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(bytes);
}

fn compute_fingerprint(config: &McpServerConfig) -> TransportFingerprint {
    let mut buf = Vec::with_capacity(256);
    push_opt_str(&mut buf, config.command.as_deref());
    push_bytes(&mut buf, &(config.args.len() as u64).to_le_bytes());
    for arg in &config.args {
        push_bytes(&mut buf, arg.as_bytes());
    }
    push_opt_str(
        &mut buf,
        config.cwd.as_ref().map(|p| p.to_string_lossy()).as_deref(),
    );
    // BTreeMap iterates in sorted key order, so hashing is deterministic.
    push_bytes(&mut buf, &(config.env.len() as u64).to_le_bytes());
    for (k, v) in &config.env {
        push_bytes(&mut buf, k.as_bytes());
        push_bytes(&mut buf, v.as_bytes());
    }
    let mut allowlist = config.env_allowlist.clone();
    allowlist.sort();
    push_bytes(&mut buf, &(allowlist.len() as u64).to_le_bytes());
    for key in &allowlist {
        push_bytes(&mut buf, key.as_bytes());
    }
    push_opt_str(&mut buf, config.url.as_deref());
    push_bytes(&mut buf, &(config.headers.len() as u64).to_le_bytes());
    for (k, v) in &config.headers {
        push_bytes(&mut buf, k.as_bytes());
        push_bytes(&mut buf, v.as_bytes());
    }
    push_opt_u64(&mut buf, config.connect_timeout_ms);
    push_opt_u64(&mut buf, config.request_timeout_ms);
    buf.push(u8::from(config.disabled));
    let hash = digest(&SHA256, &buf);
    let mut out = [0u8; 32];
    out.copy_from_slice(hash.as_ref());
    TransportFingerprint(out)
}

pub(crate) fn resolve_cwd(cwd: Option<&Path>, workspace_root: Option<&Path>) -> Option<PathBuf> {
    let cwd = cwd?;
    if cwd.is_absolute() {
        return Some(cwd.to_path_buf());
    }
    match workspace_root {
        Some(root) => Some(root.join(cwd)),
        None => Some(cwd.to_path_buf()),
    }
}

/// Resolve `${VAR}` credential references and relative `cwd` for one enabled
/// server entry. Never mutates `raw` or includes resolved secret values in
/// returned error strings.
pub(crate) fn resolve_server_entry(
    raw: &McpServerConfig,
    default_connect_timeout: Duration,
    workspace_root: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedServerEntry, String> {
    let creds = resolve_server_credentials(raw, lookup)?;
    let mut effective_config = raw.clone();
    effective_config.env = creds.env;
    effective_config.headers = creds.headers;
    effective_config.cwd = resolve_cwd(raw.cwd.as_deref(), workspace_root);
    let connect_timeout = raw
        .connect_timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(default_connect_timeout);
    if effective_config.request_timeout_ms.is_none() {
        let _ = DEFAULT_REQUEST_TIMEOUT_MS;
    }
    let fingerprint = compute_fingerprint(&effective_config);
    let wrapper = WrapperConfig {
        trust_annotations: raw.trust_annotations,
        tool_filter: raw.tool_filter.clone(),
    };
    Ok(ResolvedServerEntry {
        effective_config,
        fingerprint,
        wrapper,
        connect_timeout,
    })
}

/// Action chosen by config diffing for one previously-known server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffAction {
    /// Transport and wrapper unchanged; keep existing connection/state.
    Keep,
    /// Transport unchanged, only `trust_annotations` or `tool_filter` changed;
    /// re-wrap cached raw tools without reconnecting.
    RewrapOnly,
    /// New server or transport fingerprint changed; tear down old connection
    /// (if any) and reinitialize per connect policy.
    Reconnect,
}

pub(crate) fn classify_existing(
    previous: Option<&ResolvedServerEntry>,
    next: &ResolvedServerEntry,
    is_connected: bool,
    has_raw_cache: bool,
) -> DiffAction {
    let Some(previous) = previous else {
        return DiffAction::Reconnect;
    };
    if previous.fingerprint != next.fingerprint {
        return DiffAction::Reconnect;
    }
    if previous.wrapper == next.wrapper {
        return DiffAction::Keep;
    }
    if is_connected && has_raw_cache {
        DiffAction::RewrapOnly
    } else {
        DiffAction::Keep
    }
}
