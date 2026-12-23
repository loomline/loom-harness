use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, DEFAULT_TOOL_SEARCH_LIMIT, ErrorKind, ExecutionMode, MAX_TOOL_SEARCH_LIMIT,
    SearchOutcome, Tool, ToolAnnotations, ToolContext, ToolExposure, ToolGroup, ToolOrigin,
    ToolResult, Toolkit, parse_tool_args, tokenize_search_terms,
};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_DESCRIPTION_BYTES: usize = 2048;

/// Outcome of loading one or more lazy tool groups into a [`Toolkit`].
#[derive(Debug, Clone, Default)]
pub struct LazyGroupLoadOutcome {
    pub loaded_groups: Vec<String>,
    pub errors: Vec<(String, String)>,
}

/// Host-supplied hook for lazily registering tool groups on demand when
/// [`ToolSearchTool`] runs.
#[async_trait]
pub trait LazyGroupLoader: Send + Sync {
    /// Returns `(group_name, description)` pairs for groups that are not yet
    /// loaded into the toolkit.
    fn pending_groups(&self) -> Vec<(String, String)>;

    /// Load the requested groups, registering their tools via
    /// [`Toolkit::register_dynamic_group`].
    async fn load_groups(
        &self,
        group_names: &[String],
        toolkit: &Toolkit,
        cancel: CancellationToken,
    ) -> LazyGroupLoadOutcome;
}

/// Pluggable search and activation backend used by [`ToolSearchTool`].
///
/// The default implementation ([`DefaultBm25ToolSearchIndex`]) delegates to
/// [`Toolkit::search_and_activate_with_limit`]. Secondary hosts may swap in a
/// custom keyword, semantic, or vector search index via
/// [`ToolSearchTool::with_search_index`] or
/// [`crate::RuntimeHooks::with_tool_search_index`].
pub trait ToolSearchIndex: Send + Sync {
    fn search_and_activate(&self, toolkit: &Toolkit, query: &str, limit: usize) -> SearchOutcome;
}

/// Default deterministic BM25 tool search index backed by [`Toolkit`].
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultBm25ToolSearchIndex;

impl ToolSearchIndex for DefaultBm25ToolSearchIndex {
    fn search_and_activate(&self, toolkit: &Toolkit, query: &str, limit: usize) -> SearchOutcome {
        toolkit.search_and_activate_with_limit(query, limit)
    }
}

/// Tool that discovers and activates on-demand tools using a pluggable
/// [`ToolSearchIndex`] (defaulting to deterministic BM25 ranking) with optional
/// two-tier lazy group loading.
pub struct ToolSearchTool {
    description: String,
    toolkit: Toolkit,
    lazy_loader: Option<Arc<dyn LazyGroupLoader>>,
    search_index: Arc<dyn ToolSearchIndex>,
}

fn searchable_namespaces(toolkit: &Toolkit) -> Vec<String> {
    let mut namespaces: BTreeSet<String> = BTreeSet::new();
    for tool in toolkit.all_tools() {
        if tool.exposure() == ToolExposure::Hidden {
            continue;
        }
        if let Some(namespace) = tool.namespace() {
            namespaces.insert(namespace.to_string());
        }
    }
    namespaces.into_iter().collect()
}

fn deferred_tool_count(toolkit: &Toolkit) -> usize {
    toolkit
        .all_tools()
        .into_iter()
        .filter(|tool| tool.exposure() == ToolExposure::Deferred)
        .count()
}

fn has_searchable_deferred_tool(toolkit: &Toolkit) -> bool {
    deferred_tool_count(toolkit) > 0
}

fn available_group_names(
    toolkit: &Toolkit,
    lazy_loader: Option<&Arc<dyn LazyGroupLoader>>,
) -> Vec<String> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for group in toolkit.groups() {
        names.insert(group.name);
    }
    if let Some(loader) = lazy_loader {
        for (name, _) in loader.pending_groups() {
            names.insert(name);
        }
    }
    names.into_iter().collect()
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let suffix = "...";
    let target = max_bytes.saturating_sub(suffix.len());
    let mut end = 0;
    for (idx, ch) in text.char_indices() {
        if idx + ch.len_utf8() > target {
            break;
        }
        end = idx + ch.len_utf8();
    }
    let mut out = text[..end].to_string();
    out.push_str(suffix);
    out
}

fn build_description(toolkit: &Toolkit, lazy_loader: Option<&Arc<dyn LazyGroupLoader>>) -> String {
    let mut parts = vec![format!(
        "Search and activate on-demand tools by keyword (BM25 ranked). Matched tools become available on the next turn. Use query and optional limit (default {DEFAULT_TOOL_SEARCH_LIMIT}, max {MAX_TOOL_SEARCH_LIMIT})."
    )];
    let groups = available_group_names(toolkit, lazy_loader);
    if !groups.is_empty() {
        parts.push(format!("Available groups: {}.", groups.join(", ")));
    }
    let namespaces = searchable_namespaces(toolkit);
    if !namespaces.is_empty() {
        parts.push(format!("Namespaces: {}.", namespaces.join(", ")));
    }
    let deferred = deferred_tool_count(toolkit);
    if deferred > 0 {
        parts.push(format!("Deferred tools: {deferred}."));
    }
    truncate_utf8(&parts.join(" "), MAX_DESCRIPTION_BYTES)
}

impl ToolSearchTool {
    pub fn new(toolkit: Toolkit) -> Self {
        let description = build_description(&toolkit, None);
        Self {
            description,
            toolkit,
            lazy_loader: None,
            search_index: Arc::new(DefaultBm25ToolSearchIndex),
        }
    }

    pub fn with_lazy_loader(mut self, loader: Option<Arc<dyn LazyGroupLoader>>) -> Self {
        self.description = build_description(&self.toolkit, loader.as_ref());
        self.lazy_loader = loader;
        self
    }

    /// Replace the tool search index backend (default:
    /// [`DefaultBm25ToolSearchIndex`]).
    pub fn with_search_index(mut self, index: Arc<dyn ToolSearchIndex>) -> Self {
        self.search_index = index;
        self
    }
}

/// Build a toolkit and, when it has groups or Deferred tools and no existing
/// `tool_search` tool, inject the runtime tool search implementation.
pub fn toolkit_with_tool_search(tools: Vec<Arc<dyn Tool>>, groups: Vec<ToolGroup>) -> Toolkit {
    let tools_with_origins = tools
        .into_iter()
        .map(|tool| (tool, ToolOrigin::Builtin))
        .collect();
    toolkit_with_tool_search_with_origins(tools_with_origins, groups)
}

/// [`toolkit_with_tool_search`] preserving host-stamped tool origins.
pub fn toolkit_with_tool_search_with_origins(
    tools: Vec<(Arc<dyn Tool>, ToolOrigin)>,
    groups: Vec<ToolGroup>,
) -> Toolkit {
    toolkit_with_tool_search_with_origins_policy(tools, groups, true)
}

/// [`toolkit_with_tool_search_with_origins`] with an explicit switch for the
/// host-injected `tool_search` tool so `[builtins] disabled` can remove it
/// without removing the tool groups themselves.
pub fn toolkit_with_tool_search_with_origins_policy(
    tools: Vec<(Arc<dyn Tool>, ToolOrigin)>,
    groups: Vec<ToolGroup>,
    inject_search: bool,
) -> Toolkit {
    toolkit_with_tool_search_and_loader(tools, groups, inject_search, None)
}

/// [`toolkit_with_tool_search_with_origins_policy`] with an optional
/// [`LazyGroupLoader`]. When the loader reports pending groups, `tool_search`
/// is injected even if no groups or deferred tools are currently registered.
pub fn toolkit_with_tool_search_and_loader(
    tools: Vec<(Arc<dyn Tool>, ToolOrigin)>,
    groups: Vec<ToolGroup>,
    inject_search: bool,
    lazy_loader: Option<Arc<dyn LazyGroupLoader>>,
) -> Toolkit {
    toolkit_with_tool_search_and_loader_and_index(tools, groups, inject_search, lazy_loader, None)
}

/// [`toolkit_with_tool_search_and_loader`] with an optional custom
/// [`ToolSearchIndex`].
pub fn toolkit_with_tool_search_and_loader_and_index(
    tools: Vec<(Arc<dyn Tool>, ToolOrigin)>,
    groups: Vec<ToolGroup>,
    inject_search: bool,
    lazy_loader: Option<Arc<dyn LazyGroupLoader>>,
    search_index: Option<Arc<dyn ToolSearchIndex>>,
) -> Toolkit {
    let toolkit = Toolkit::new_with_origins(tools, groups);
    if !inject_search {
        return toolkit;
    }
    let has_search = toolkit
        .all_tools()
        .iter()
        .any(|tool| tool.name() == "tool_search");
    let has_pending = lazy_loader
        .as_ref()
        .is_some_and(|loader| !loader.pending_groups().is_empty());
    if has_search
        || (toolkit.groups().is_empty() && !has_searchable_deferred_tool(&toolkit) && !has_pending)
    {
        return toolkit;
    }
    let mut search = ToolSearchTool::new(toolkit.clone()).with_lazy_loader(lazy_loader);
    if let Some(index) = search_index {
        search = search.with_search_index(index);
    }
    toolkit.with_tool_origin(Arc::new(search), ToolOrigin::Builtin)
}

#[derive(Debug, Deserialize)]
struct ToolSearchArgs {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}

fn display_matches(matches: &[String]) -> String {
    if matches.is_empty() {
        "none".to_string()
    } else {
        matches.join(", ")
    }
}

fn format_load_errors(errors: &[(String, String)]) -> String {
    errors
        .iter()
        .map(|(group, err)| format!("{group}: {err}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn match_pending_groups(query: &str, pending: &[(String, String)]) -> Vec<String> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let query_tokens: HashSet<String> = tokenize_search_terms(&needle).into_iter().collect();
    if query_tokens.is_empty() {
        return Vec::new();
    }
    pending
        .iter()
        .filter(|(name, desc)| {
            if name.to_lowercase() == needle {
                return true;
            }
            tokenize_search_terms(name)
                .into_iter()
                .any(|token| query_tokens.contains(&token))
                || tokenize_search_terms(desc)
                    .into_iter()
                    .any(|token| query_tokens.contains(&token))
        })
        .map(|(name, _)| name.clone())
        .collect()
}

#[async_trait]
impl Tool for ToolSearchTool {
    fn name(&self) -> &str {
        "tool_search"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keywords naming a tool, group, or capability to activate"
                },
                "limit": {
                    "type": "integer",
                    "description": format!("Maximum tools to activate (default {DEFAULT_TOOL_SEARCH_LIMIT}, max {MAX_TOOL_SEARCH_LIMIT})"),
                    "minimum": 1,
                    "maximum": MAX_TOOL_SEARCH_LIMIT
                }
            },
            "required": ["query"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        // Activation mutates shared toolkit state, so serialize any batch
        // that contains a search.
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn is_read_only(&self) -> bool {
        // Activation only changes what is visible to the model, not workspace
        // or external state, so it should not require approval.
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        let args: ToolSearchArgs = match parse_tool_args(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if ctx.cancel.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "tool search cancelled");
        }
        let limit = args.limit.unwrap_or(DEFAULT_TOOL_SEARCH_LIMIT);
        let mut attempted: HashSet<String> = HashSet::new();
        let mut load_errors: Vec<(String, String)> = Vec::new();

        // Tier 1: match pending lazy groups directly against query tokens so
        // targeted queries load only the matching group(s).
        if let Some(loader) = &self.lazy_loader {
            let pending = loader.pending_groups();
            let targeted = match_pending_groups(&args.query, &pending);
            if !targeted.is_empty() {
                attempted.extend(targeted.iter().cloned());
                let loaded = loader
                    .load_groups(&targeted, &self.toolkit, ctx.cancel.clone())
                    .await;
                load_errors.extend(loaded.errors);
                if ctx.cancel.is_cancelled() {
                    return ToolResult::error_kind(ErrorKind::Cancelled, "tool search cancelled");
                }
            }
        }

        let mut outcome = self
            .search_index
            .search_and_activate(&self.toolkit, &args.query, limit);

        // Tier 2: if no inactive/deferred tool was newly activated (either 0
        // matches or only already-active built-ins matched a common verb like
        // "inspect"/"search"), lazily load remaining unloaded groups and
        // re-run the search so generic capability queries still discover MCP tools.
        if outcome.newly_active_tools.is_empty()
            && !ctx.cancel.is_cancelled()
            && let Some(loader) = &self.lazy_loader
        {
            let remaining: Vec<String> = loader
                .pending_groups()
                .into_iter()
                .map(|(name, _)| name)
                .filter(|name| !attempted.contains(name))
                .collect();
            if !remaining.is_empty() {
                let loaded = loader
                    .load_groups(&remaining, &self.toolkit, ctx.cancel.clone())
                    .await;
                load_errors.extend(loaded.errors);
                if ctx.cancel.is_cancelled() {
                    return ToolResult::error_kind(ErrorKind::Cancelled, "tool search cancelled");
                }
                outcome = self
                    .search_index
                    .search_and_activate(&self.toolkit, &args.query, limit);
            }
        }

        if outcome.matched_tools.is_empty() {
            let groups = available_group_names(&self.toolkit, self.lazy_loader.as_ref());
            let available = if groups.is_empty() {
                "(none)".to_string()
            } else {
                groups.join(", ")
            };
            let mut message = format!("no tools matched; available groups: {available}");
            let namespaces = searchable_namespaces(&self.toolkit);
            if !namespaces.is_empty() {
                message.push_str(&format!(
                    "\navailable namespaces: {}",
                    namespaces.join(", ")
                ));
            }
            let deferred = deferred_tool_count(&self.toolkit);
            if deferred > 0 {
                message.push_str(&format!("\navailable deferred tools: {deferred}"));
            }
            if !load_errors.is_empty() {
                message.push_str(&format!(
                    "\nlazy load errors: {}",
                    format_load_errors(&load_errors)
                ));
            }
            return ToolResult::text(message);
        }

        let newly_set: HashSet<&str> = outcome
            .newly_active_tools
            .iter()
            .map(String::as_str)
            .collect();
        let already_active: Vec<String> = outcome
            .matched_tools
            .iter()
            .filter(|name| !newly_set.contains(name.as_str()) && self.toolkit.is_tool_active(name))
            .cloned()
            .collect();

        let mut message = format!(
            "matched groups: {}\nmatched namespaces: {}\nmatched tools: {}\nnewly activated tools: {}",
            display_matches(&outcome.matched_groups),
            display_matches(&outcome.matched_namespaces),
            display_matches(&outcome.matched_tools),
            display_matches(&outcome.newly_active_tools),
        );
        if !already_active.is_empty() {
            message.push_str(&format!(
                "\nalready active tools: {}",
                already_active.join(", ")
            ));
        }
        if outcome.total_matches > outcome.matched_tools.len() {
            message.push_str(&format!(
                "\ntotal matches: {} (showing top {}; pass a larger limit up to {MAX_TOOL_SEARCH_LIMIT} to see more)",
                outcome.total_matches,
                outcome.matched_tools.len()
            ));
        }
        if !load_errors.is_empty() {
            message.push_str(&format!(
                "\nlazy load errors: {}",
                format_load_errors(&load_errors)
            ));
        }
        ToolResult::text(message)
    }
}
