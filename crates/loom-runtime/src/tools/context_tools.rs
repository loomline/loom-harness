//! Model-callable context recovery tools (`context_read` and `context_search`).
//!
//! Both tools are storage-agnostic and domain-agnostic: they operate solely on
//! injected [`SessionStore`] and optional [`BlobStore`] instances with no local
//! filesystem assumptions. Hosts opt in explicitly via [`ContextToolsConfig`]
//! and may attach a [`HandleAccessPolicy`] allowlist (used for scoped child
//! handle isolation) or replace either tool through the standard tool overlay.

use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
pub use loom_artifacts::ContextHandleRef;
use loom_artifacts::{
    BlobStore, DEFAULT_CONTEXT_READ_PAGE_BYTES, parse_context_handle_ref, read_artifact_page,
};
use loom_compaction::CHARS_PER_TOKEN_ESTIMATE;
use loom_core::{
    ErrorKind, ResultCompactability, Role, Tool, ToolAnnotations, ToolContext, ToolExposure,
    ToolResult, parse_tool_args,
};
use loom_session::{
    DEFAULT_HISTORY_SEARCH_MAX_RESULTS, DEFAULT_HISTORY_SEARCH_MAX_TOKENS, HistorySearchHit,
    HistorySearchOptions, SessionStore, read_session_entry_page, search_session_history,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// Optional allowlist predicate governing which [`ContextHandleRef`] handles
/// [`ContextReadTool`] is permitted to read.
///
/// Returning `false` fails closed with an [`ErrorKind::Permission`] tool error.
pub type HandleAccessPolicy = Arc<dyn Fn(&ContextHandleRef) -> bool + Send + Sync>;

/// Opt-in runtime configuration for built-in context recovery tools.
///
/// Defaults to disabled in `loom-runtime` so secondary hosts opt in explicitly
/// and existing tool-list expectations are never altered unexpectedly.
#[derive(Clone)]
pub struct ContextToolsConfig {
    pub enable_context_read: bool,
    pub enable_context_search: bool,
    pub handle_access_policy: Option<HandleAccessPolicy>,
    pub default_read_limit: usize,
    pub max_search_tokens: usize,
}

impl fmt::Debug for ContextToolsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContextToolsConfig")
            .field("enable_context_read", &self.enable_context_read)
            .field("enable_context_search", &self.enable_context_search)
            .field(
                "has_handle_access_policy",
                &self.handle_access_policy.is_some(),
            )
            .field("default_read_limit", &self.default_read_limit)
            .field("max_search_tokens", &self.max_search_tokens)
            .finish()
    }
}

impl Default for ContextToolsConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

impl ContextToolsConfig {
    /// Default disabled configuration (neither `context_read` nor
    /// `context_search` is registered).
    pub fn disabled() -> Self {
        Self {
            enable_context_read: false,
            enable_context_search: false,
            handle_access_policy: None,
            default_read_limit: DEFAULT_CONTEXT_READ_PAGE_BYTES,
            max_search_tokens: DEFAULT_HISTORY_SEARCH_MAX_TOKENS,
        }
    }

    /// Enable both direct `context_read` and deferred `context_search`.
    pub fn enabled() -> Self {
        Self {
            enable_context_read: true,
            enable_context_search: true,
            ..Self::disabled()
        }
    }

    pub fn with_context_read(mut self, enabled: bool) -> Self {
        self.enable_context_read = enabled;
        self
    }

    pub fn with_context_search(mut self, enabled: bool) -> Self {
        self.enable_context_search = enabled;
        self
    }

    pub fn with_handle_access_policy(mut self, policy: HandleAccessPolicy) -> Self {
        self.handle_access_policy = Some(policy);
        self
    }

    pub fn with_default_read_limit(mut self, limit: usize) -> Self {
        self.default_read_limit = limit;
        self
    }

    pub fn with_max_search_tokens(mut self, max_tokens: usize) -> Self {
        self.max_search_tokens = max_tokens;
        self
    }
}

/// Unified paginated reader for `blob:<sha256>` artifacts and `entry:<id>`
/// canonical session entries (including pre-compaction history).
pub struct ContextReadTool {
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    blob_store: Option<Arc<dyn BlobStore>>,
    access_policy: Option<HandleAccessPolicy>,
    default_limit: usize,
}

impl ContextReadTool {
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: Arc<Mutex<String>>,
        blob_store: Option<Arc<dyn BlobStore>>,
    ) -> Self {
        Self {
            store,
            session_id,
            blob_store,
            access_policy: None,
            default_limit: DEFAULT_CONTEXT_READ_PAGE_BYTES,
        }
    }

    pub fn with_access_policy(mut self, policy: HandleAccessPolicy) -> Self {
        self.access_policy = Some(policy);
        self
    }

    pub fn with_default_limit(mut self, limit: usize) -> Self {
        self.default_limit = if limit == 0 {
            DEFAULT_CONTEXT_READ_PAGE_BYTES
        } else {
            limit
        };
        self
    }
}

#[derive(Debug, Deserialize)]
struct ContextReadArgs {
    handle: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for ContextReadTool {
    fn name(&self) -> &str {
        "context_read"
    }

    fn description(&self) -> &str {
        "Read a UTF-8 byte-paginated slice of an externalized artifact (`blob:<sha256>`) or canonical session entry (`entry:<entry_id>`), including pre-compaction entries."
    }

    fn parameters(&self) -> Value {
        let max_page_bytes = if self.default_limit == 0 {
            DEFAULT_CONTEXT_READ_PAGE_BYTES
        } else {
            self.default_limit
        };
        json!({
            "type": "object",
            "properties": {
                "handle": {
                    "type": "string",
                    "description": "Canonical context handle (`blob:<sha256>` or `entry:<entry_id>`)"
                },
                "offset": {
                    "type": "integer",
                    "description": "Starting UTF-8 byte offset (default 0)",
                    "minimum": 0
                },
                "limit": {
                    "type": "integer",
                    "description": format!("Maximum bytes to return per page (default and max {max_page_bytes})"),
                    "minimum": 1,
                    "maximum": max_page_bytes
                }
            },
            "required": ["handle"]
        })
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            idempotent_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn result_compactability(&self) -> ResultCompactability {
        ResultCompactability::Compactable
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        let args: ContextReadArgs = match parse_tool_args(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if ctx.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "context_read cancelled");
        }
        let handle_ref = match parse_context_handle_ref(&args.handle) {
            Ok(parsed) => parsed,
            Err(err) => return ToolResult::error_kind(err.kind, err.message),
        };
        if let Some(policy) = &self.access_policy
            && !policy(&handle_ref)
        {
            return ToolResult::error_kind(
                ErrorKind::Permission,
                format!("access denied for handle {}", handle_ref.canonical()),
            );
        }

        let offset = args.offset.unwrap_or(0);
        let max_page_bytes = if self.default_limit == 0 {
            DEFAULT_CONTEXT_READ_PAGE_BYTES
        } else {
            self.default_limit
        };
        let limit = match args.limit {
            Some(0) | None => max_page_bytes,
            Some(limit) => limit.min(max_page_bytes),
        };

        match handle_ref {
            ContextHandleRef::Blob(id) => {
                let Some(blob_store) = &self.blob_store else {
                    return ToolResult::error_kind(
                        ErrorKind::NotFound,
                        "blob store is not configured; cannot read blob handles",
                    );
                };
                match read_artifact_page(blob_store.as_ref(), &id, offset, limit).await {
                    Ok(page) => {
                        let payload = json!({
                            "handle": page.handle,
                            "offset": page.offset,
                            "next_offset": page.next_offset,
                            "total_bytes": page.total_bytes,
                            "has_more": page.has_more,
                            "verified_sha256": page.verified_sha256,
                            "content": page.content,
                        });
                        let text = serde_json::to_string_pretty(&payload)
                            .unwrap_or_else(|_| payload.to_string());
                        ToolResult::text(text)
                    }
                    Err(err) => ToolResult::error_kind(err.kind, err.message),
                }
            }
            ContextHandleRef::SessionEntry(entry_id) => {
                let session_id = self
                    .session_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let session = match self.store.load(&session_id) {
                    Ok(session) => session,
                    Err(err) => return ToolResult::error_kind(err.kind, err.message),
                };
                match read_session_entry_page(&session, &entry_id, offset, limit) {
                    Ok(page) => {
                        let payload = json!({
                            "handle": page.handle,
                            "entry_id": page.entry_id,
                            "role": page.role,
                            "provenance": page.provenance,
                            "offset": page.offset,
                            "next_offset": page.next_offset,
                            "total_bytes": page.total_bytes,
                            "has_more": page.has_more,
                            "content": page.content,
                        });
                        let text = serde_json::to_string_pretty(&payload)
                            .unwrap_or_else(|_| payload.to_string());
                        ToolResult::text(text)
                    }
                    Err(err) => ToolResult::error_kind(err.kind, err.message),
                }
            }
        }
    }
}

/// Deferred session history search tool returning bounded `entry:<id>` matches
/// (including entries before compaction boundaries).
pub struct ContextSearchTool {
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    max_tokens: usize,
}

impl ContextSearchTool {
    pub fn new(store: Arc<dyn SessionStore>, session_id: Arc<Mutex<String>>) -> Self {
        Self {
            store,
            session_id,
            max_tokens: DEFAULT_HISTORY_SEARCH_MAX_TOKENS,
        }
    }

    pub fn with_max_tokens(mut self, max_tokens: usize) -> Self {
        self.max_tokens = if max_tokens == 0 {
            DEFAULT_HISTORY_SEARCH_MAX_TOKENS
        } else {
            max_tokens
        };
        self
    }
}

#[derive(Debug, Deserialize)]
struct ContextSearchArgs {
    query: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    before_entry_id: Option<String>,
    #[serde(default)]
    after_entry_id: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

fn parse_role_filter(raw: Option<&str>) -> Result<Option<Role>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "user" => Ok(Some(Role::User)),
        "assistant" => Ok(Some(Role::Assistant)),
        "tool" => Ok(Some(Role::Tool)),
        other => Err(format!(
            "invalid role filter {other:?}: expected \"user\", \"assistant\", or \"tool\""
        )),
    }
}

#[async_trait]
impl Tool for ContextSearchTool {
    fn name(&self) -> &str {
        "context_search"
    }

    fn description(&self) -> &str {
        "Search canonical session history (including pre-compaction entries) by keyword, optional role, and entry range; returns bounded `entry:<id>` snippets."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keywords to search for in canonical session history"
                },
                "role": {
                    "type": "string",
                    "enum": ["user", "assistant", "tool"],
                    "description": "Optional role filter"
                },
                "before_entry_id": {
                    "type": "string",
                    "description": "Only search entries strictly before this entry id"
                },
                "after_entry_id": {
                    "type": "string",
                    "description": "Only search entries strictly after this entry id"
                },
                "limit": {
                    "type": "integer",
                    "description": format!("Maximum hits to return (default {DEFAULT_HISTORY_SEARCH_MAX_RESULTS})"),
                    "minimum": 1
                }
            },
            "required": ["query"]
        })
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Deferred
    }

    fn default_active(&self) -> bool {
        false
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            idempotent_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn result_compactability(&self) -> ResultCompactability {
        ResultCompactability::Compactable
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        let args: ContextSearchArgs = match parse_tool_args(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if ctx.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "context_search cancelled");
        }
        let role_filter = match parse_role_filter(args.role.as_deref()) {
            Ok(role) => role,
            Err(msg) => return ToolResult::error_kind(ErrorKind::InvalidRequest, msg),
        };
        let session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let session = match self.store.load(&session_id) {
            Ok(session) => session,
            Err(err) => return ToolResult::error_kind(err.kind, err.message),
        };
        let max_tokens = if self.max_tokens == 0 {
            DEFAULT_HISTORY_SEARCH_MAX_TOKENS
        } else {
            self.max_tokens
        };
        let options = HistorySearchOptions {
            query: args.query,
            role_filter,
            before_entry_id: args.before_entry_id,
            after_entry_id: args.after_entry_id,
            max_results: args
                .limit
                .filter(|&limit| limit > 0)
                .unwrap_or(DEFAULT_HISTORY_SEARCH_MAX_RESULTS),
            max_tokens,
        };
        match search_session_history(&session, &options) {
            Ok(hits) => ToolResult::text(fit_search_response_json(hits, max_tokens)),
            Err(err) => ToolResult::error_kind(err.kind, err.message),
        }
    }
}

fn estimated_json_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(CHARS_PER_TOKEN_ESTIMATE)
}

fn render_search_payload(hits: &[HistorySearchHit], max_tokens: usize, pretty: bool) -> String {
    let payload = json!({
        "count": hits.len(),
        "max_tokens": max_tokens,
        "hits": hits,
    });
    if pretty {
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
    } else {
        serde_json::to_string(&payload).unwrap_or_else(|_| payload.to_string())
    }
}

/// Serialize `context_search` hits while strictly capping the **actual
/// serialized JSON** (including keys, indentation, and JSON escape expansion)
/// to `<= max_tokens` estimated tokens.
fn fit_search_response_json(mut hits: Vec<HistorySearchHit>, max_tokens: usize) -> String {
    // Drop lowest-relevance trailing hits until the serialized JSON fits (or
    // only one hit remains to try snippet trimming).
    while hits.len() > 1
        && estimated_json_tokens(&render_search_payload(&hits, max_tokens, true)) > max_tokens
    {
        hits.pop();
    }

    if hits.len() == 1
        && estimated_json_tokens(&render_search_payload(&hits, max_tokens, true)) > max_tokens
    {
        let original_snippet = hits[0].snippet.clone();
        let total_chars = original_snippet.chars().count();
        let mut lo = 0usize;
        let mut hi = total_chars;
        let mut best: Option<String> = None;

        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let candidate = if mid < total_chars && mid >= 3 {
                let mut prefix: String = original_snippet.chars().take(mid - 3).collect();
                prefix.push_str("...");
                prefix
            } else {
                original_snippet.chars().take(mid).collect()
            };
            hits[0].snippet = candidate;
            if estimated_json_tokens(&render_search_payload(&hits, max_tokens, true)) <= max_tokens
            {
                best = Some(hits[0].snippet.clone());
                lo = mid + 1;
            } else if mid == 0 {
                break;
            } else {
                hi = mid - 1;
            }
        }

        match best {
            Some(snippet) => hits[0].snippet = snippet,
            None => hits.clear(),
        }
    }

    let rendered = render_search_payload(&hits, max_tokens, true);
    if estimated_json_tokens(&rendered) <= max_tokens {
        rendered
    } else {
        render_search_payload(&hits, max_tokens, false)
    }
}
