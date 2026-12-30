//! Read-only capability health snapshot and S3 contributor.
//!
//! Emits at most one bounded, sanitized line per unavailable capability (MCP
//! servers, extensions) while keeping internal protocol/auth details hidden and
//! never draining `CompositeExtensionHost::take_runtime_errors()`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::observability::redact_text;
use loom_core::{
    ContentBlock, ContextItem, ContextTrust, Hook, LoomError, MessageProvenance, RequestContext,
};

/// S3 priority assigned to passive capability health hints (below active
/// goals, error evidence, plan items, and loop-guard nudges).
pub const PRIORITY_CAPABILITY_HEALTH: u8 = 60;
/// Provenance `source` for capability-health S3 items.
pub const CAPABILITY_HEALTH_SOURCE: &str = "runtime:capability_health";
/// Provenance `kind` for capability-health S3 items.
pub const CAPABILITY_HEALTH_KIND: &str = "capability_health";

const MAX_LINE_CHARS: usize = 160;
const DEFAULT_MAX_CAPABILITY_LINES: usize = 4;

/// Process- and session-scoped snapshot of unavailable capabilities.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilityHealthSnapshot {
    process_entries: BTreeMap<String, String>,
    session_entries: BTreeMap<String, String>,
}

impl CapabilityHealthSnapshot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_process_unavailable(&mut self, capability: impl Into<String>, raw_reason: &str) {
        let key = capability.into();
        let line = format_capability_line(&key, raw_reason);
        self.process_entries.insert(key, line);
    }

    pub fn clear_process_prefix(&mut self, prefix: &str) {
        self.process_entries.retain(|k, _| !k.starts_with(prefix));
    }

    pub fn set_session_unavailable(&mut self, capability: impl Into<String>, raw_reason: &str) {
        let key = capability.into();
        let line = format_capability_line(&key, raw_reason);
        self.session_entries.insert(key, line);
    }

    /// Purge session-bound capability health snippets on Tier 4 security
    /// erasure while retaining process-level availability state.
    pub fn purge_session_bound(&mut self) {
        self.session_entries.clear();
    }

    /// Replace all `"mcp:<server>"` process entries from current server statuses.
    #[cfg(feature = "mcp")]
    pub fn sync_mcp_statuses(&mut self, statuses: &[crate::mcp::McpServerStatus]) {
        self.clear_process_prefix("mcp:");
        for status in statuses {
            if status.disabled {
                continue;
            }
            if let crate::mcp::McpServerState::Failed { error } = &status.state {
                self.set_process_unavailable(format!("mcp:{}", status.name), error);
            }
        }
    }

    /// Replace all `"ext:<id>"` process entries using the non-destructive
    /// [`loom_ext_host::CompositeExtensionHost::runtime_error_summary`].
    #[cfg(feature = "extensions")]
    pub fn sync_extension_host(&mut self, host: &loom_ext_host::CompositeExtensionHost) {
        self.clear_process_prefix("ext:");
        for err in host.runtime_error_summary() {
            self.set_process_unavailable(format!("ext:{}", err.extension_id), &err.message);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.process_entries.is_empty() && self.session_entries.is_empty()
    }

    pub fn render_lines(&self, max_items: usize) -> Vec<String> {
        let mut merged = BTreeMap::new();
        for (k, v) in &self.process_entries {
            merged.insert(k.as_str(), v.as_str());
        }
        for (k, v) in &self.session_entries {
            merged.insert(k.as_str(), v.as_str());
        }
        merged
            .into_values()
            .take(max_items)
            .map(ToOwned::to_owned)
            .collect()
    }

    pub fn to_context_item(&self, max_items: usize) -> Option<ContextItem> {
        let lines = self.render_lines(max_items);
        if lines.is_empty() {
            return None;
        }
        Some(
            ContextItem::new(
                vec![ContentBlock::text(lines.join("\n"))],
                MessageProvenance {
                    source: CAPABILITY_HEALTH_SOURCE.to_string(),
                    trust: ContextTrust::Untrusted,
                    kind: CAPABILITY_HEALTH_KIND.to_string(),
                },
            )
            .with_priority(PRIORITY_CAPABILITY_HEALTH)
            .with_dedupe_key(CAPABILITY_HEALTH_SOURCE),
        )
    }
}

/// Read-only S3 [`Hook`] surfacing unavailable capabilities from a shared
/// [`CapabilityHealthSnapshot`].
pub struct CapabilityHealthHook {
    snapshot: Arc<Mutex<CapabilityHealthSnapshot>>,
    max_items: usize,
}

impl CapabilityHealthHook {
    pub fn new(snapshot: Arc<Mutex<CapabilityHealthSnapshot>>) -> Self {
        Self {
            snapshot,
            max_items: DEFAULT_MAX_CAPABILITY_LINES,
        }
    }

    pub fn with_max_items(mut self, max_items: usize) -> Self {
        self.max_items = max_items;
        self
    }
}

#[async_trait]
impl Hook for CapabilityHealthHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        let snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(snapshot
            .to_context_item(self.max_items)
            .into_iter()
            .collect())
    }
}

/// Strip internal authentication, protocol, and transport details so S3
/// capability-health hints never expose secrets or internal endpoints.
fn sanitize_capability_reason(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("oauth")
        || lower.contains("token")
        || lower.contains("bearer")
        || lower.contains("api key")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("credential")
        || lower.contains("authentication")
        || lower.contains("password")
        || lower.contains("secret")
        || lower.contains("cookie")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("401")
        || lower.contains("403")
    {
        return "authentication required".to_string();
    }
    if lower.contains("json-rpc")
        || lower.contains("jsonrpc")
        || lower.contains("protocol")
        || lower.contains("handshake")
        || lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("ws://")
        || lower.contains("wss://")
        || lower.contains("grpc://")
        || lower.contains("://")
    {
        return "connection or protocol error".to_string();
    }
    let redacted = redact_text(raw);
    let single_line = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.is_empty() {
        return "unavailable".to_string();
    }
    if single_line.chars().count() <= 80 {
        single_line
    } else {
        let truncated: String = single_line.chars().take(77).collect();
        format!("{truncated}...")
    }
}

fn sanitize_capability_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.' | '/') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

fn format_capability_line(capability: &str, raw_reason: &str) -> String {
    let capability = sanitize_capability_id(capability);
    let reason = sanitize_capability_reason(raw_reason);
    let line = format!("capability unavailable `{capability}`: {reason}");
    if line.chars().count() <= MAX_LINE_CHARS {
        line
    } else {
        let truncated: String = line.chars().take(MAX_LINE_CHARS - 3).collect();
        format!("{truncated}...")
    }
}
