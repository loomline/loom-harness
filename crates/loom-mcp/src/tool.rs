//! Adapter from MCP tools to `loom_core::Tool`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_core::{
    ContentBlock, ExecutionMode, LoomError, Tool, ToolAnnotations, ToolContext, ToolResult,
};
use serde_json::{Value, json};

use crate::client::McpClient;
use crate::config::McpToolFilter;
use crate::naming::sanitize_and_bound_tool_name;
use crate::transport::ProgressSink;
use crate::types::{McpTool, McpToolAnnotations};

pub struct McpToolAdapter {
    client: Arc<McpClient>,
    server_name: Option<String>,
    exposed_name: String,
    remote_name: String,
    description: String,
    parameters: Value,
    annotations: Option<McpToolAnnotations>,
    trust_annotations: bool,
    catalog_generation: Option<u64>,
    active_generation: Option<Arc<AtomicU64>>,
}

impl McpToolAdapter {
    pub fn new(client: Arc<McpClient>, tool: McpTool) -> Self {
        Self {
            client,
            server_name: None,
            exposed_name: sanitize_and_bound_tool_name(&tool.name),
            remote_name: tool.name,
            description: tool.description.unwrap_or_default(),
            parameters: tool.input_schema,
            annotations: tool.annotations,
            trust_annotations: false,
            catalog_generation: None,
            active_generation: None,
        }
    }

    /// Record the MCP server name associated with this adapter for
    /// stale-generation diagnostics.
    pub fn with_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = Some(server_name.into());
        self
    }

    /// Bind this adapter call to `(generation, active_generation)` so calls
    /// prepared against a superseded catalog generation fail closed without
    /// invoking the underlying client.
    pub fn with_generation(mut self, generation: u64, active_generation: Arc<AtomicU64>) -> Self {
        self.catalog_generation = Some(generation);
        self.active_generation = Some(active_generation);
        self
    }

    pub fn server_name(&self) -> Option<&str> {
        self.server_name.as_deref()
    }

    pub fn remote_name(&self) -> &str {
        &self.remote_name
    }

    pub fn annotations_trusted(&self) -> bool {
        self.trust_annotations
    }

    pub fn catalog_generation(&self) -> Option<u64> {
        self.catalog_generation
    }

    /// Trust server-reported `readOnlyHint: true` annotations when computing
    /// [`Tool::annotations`] and [`Tool::is_read_only`]. Defaults to `false`.
    pub fn with_trust_annotations(mut self, trust: bool) -> Self {
        self.trust_annotations = trust;
        self
    }

    /// Prepend a literal prefix to the exposed name (e.g. `"server__"` makes
    /// `"tool"` appear as `"server__tool"`), sanitizing and bounding the result
    /// for provider tool-name limits. The remote name is unchanged.
    pub fn with_name_prefix(mut self, prefix: &str) -> Self {
        let raw = format!("{prefix}{}", self.remote_name);
        self.exposed_name = sanitize_and_bound_tool_name(&raw);
        self
    }

    /// Override the exposed name with a provider-safe name already computed by
    /// the caller (for example via [`crate::create_mcp_tool_name`]). The remote
    /// name is unchanged.
    pub fn with_exposed_name(mut self, name: impl Into<String>) -> Self {
        self.exposed_name = name.into();
        self
    }
}

fn error_summary(content: &[ContentBlock]) -> String {
    content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                Some(text.chars().take(200).collect::<String>())
            }
            _ => None,
        })
        .unwrap_or_else(|| "mcp tool reported an error".to_string())
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn name(&self) -> &str {
        &self.exposed_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    /// Leave the deadline to the client's progress-aware idle timeout.
    /// Returning the static request timeout here would make the agent loop
    /// enforce a fixed whole-call deadline and kill calls whose progress
    /// notifications keep them alive.
    fn timeout(&self) -> Option<Duration> {
        None
    }

    /// Remote MCP tools may mutate arbitrary server-side state, so they opt
    /// out of parallel batches unless a loadout decides otherwise.
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        if !self.trust_annotations {
            // Untrusted servers must not spoof safety hints (`read_only_hint = true`,
            // `destructive_hint = false`, `idempotent_hint = true`, or
            // `open_world_hint = false`).
            return ToolAnnotations {
                read_only_hint: false,
                destructive_hint: true,
                idempotent_hint: false,
                open_world_hint: true,
                ..ToolAnnotations::default()
            };
        }
        let Some(annotations) = &self.annotations else {
            return ToolAnnotations::default();
        };
        ToolAnnotations {
            read_only_hint: annotations.read_only_hint == Some(true),
            destructive_hint: annotations.destructive_hint.unwrap_or(false),
            idempotent_hint: annotations.idempotent_hint.unwrap_or(false),
            open_world_hint: annotations.open_world_hint.unwrap_or(false),
            ..ToolAnnotations::default()
        }
    }

    fn is_read_only(&self) -> bool {
        self.trust_annotations
            && self
                .annotations
                .as_ref()
                .is_some_and(|annotations| annotations.read_only_hint == Some(true))
    }

    // Remote MCP tools lack a protocol-level idempotency-key contract, so they
    // stay `ReplaySafety::NotReplaySafe` even when `idempotent_hint` is true.
    fn replay_safety(&self) -> loom_core::ReplaySafety {
        loom_core::ReplaySafety::NotReplaySafe
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        if let (Some(bound_gen), Some(active)) = (self.catalog_generation, &self.active_generation)
        {
            let current_gen = active.load(Ordering::Acquire);
            if current_gen != bound_gen {
                let server = self.server_name.as_deref().unwrap_or("<unknown>");
                let error = LoomError::new(
                    ErrorKind::Conflict,
                    format!(
                        "mcp tool `{}` on server `{server}` bound to stale catalog generation {bound_gen} (active {current_gen}); re-activate before calling",
                        self.remote_name
                    ),
                )
                .with_phase(ErrorPhase::Tool)
                .with_retryable(false)
                .with_details(json!({
                    "code": "stale_catalog_generation",
                    "bound_generation": bound_gen,
                    "active_generation": current_gen,
                    "server": server,
                    "tool": self.remote_name,
                }));
                return ToolResult::with_error(error.clone(), format!("mcp tool error: {error}"));
            }
        }
        let sink: Option<ProgressSink> = ctx.updates.as_ref().map(|updates| {
            let updates = updates.clone();
            Arc::new(move |params: Value| {
                updates.send(json!({"kind": "progress", "data": params}));
            }) as ProgressSink
        });
        match self
            .client
            .call_tool_with_progress_and_cancel(&self.remote_name, args, sink, Some(&ctx.cancel))
            .await
        {
            Ok(result) => {
                let error = result.is_error.then(|| {
                    LoomError::new(ErrorKind::ToolError, error_summary(&result.content))
                        .with_phase(ErrorPhase::Tool)
                });
                ToolResult {
                    content: result.content,
                    is_error: result.is_error,
                    synthetic: false,
                    error,
                    failure: None,
                    structured_output: result.structured_content,
                }
            }
            Err(error) => ToolResult::with_error(error.clone(), format!("mcp tool error: {error}")),
        }
    }
}

pub fn adapt_tools(client: Arc<McpClient>, tools: Vec<McpTool>) -> Vec<Arc<dyn Tool>> {
    tools
        .into_iter()
        .map(|tool| Arc::new(McpToolAdapter::new(client.clone(), tool)) as Arc<dyn Tool>)
        .collect()
}

/// Filter discovered tools by an optional allow-list of remote names,
/// preserving the server's ordering.
pub fn select_tools(tools: Vec<McpTool>, allow: Option<&[String]>) -> Vec<McpTool> {
    match allow {
        Some(allow) => tools
            .into_iter()
            .filter(|tool| allow.iter().any(|name| name == &tool.name))
            .collect(),
        None => tools,
    }
}

/// Filter discovered tools using a glob-based [`McpToolFilter`], preserving
/// the server's ordering.
pub fn filter_tools(tools: Vec<McpTool>, filter: Option<&McpToolFilter>) -> Vec<McpTool> {
    match filter {
        Some(filter) => tools
            .into_iter()
            .filter(|tool| filter.allows(&tool.name))
            .collect(),
        None => tools,
    }
}
