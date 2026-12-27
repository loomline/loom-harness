//! Pluggable tool-call rendering.
//!
//! The frontend knows no concrete tool names. Hosts register renderers by
//! exact tool name or namespace in a [`ToolRendererRegistry`]; tools without a
//! registered renderer use [`GenericToolRenderer`], which shows the call name
//! with a compact JSON argument preview and a generic output summary.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

pub use ratatui::style::Style;
pub use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::theme::Theme;
use crate::width::{sanitize_text, wrap_line};

/// Maximum lines emitted in expanded mode.
const EXPANDED_LINE_CAP: usize = 400;
/// Truncation notice for outputs cut by [`EXPANDED_LINE_CAP`].
const EXPANDED_TRUNCATED_NOTICE: &str = "more lines (truncated)";
/// Collapsed line count for the generic renderer.
pub const GENERIC_COLLAPSED_LINES: usize = 4;

/// Execution status of a tool call in the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    /// The tool call is still in flight.
    Running,
    /// The tool call returned.
    Done,
}

/// Transcript-facing view of one tool call.
#[derive(Debug, Clone, Copy)]
pub struct ToolView<'a> {
    /// Tool name as reported by the model.
    pub name: &'a str,
    /// Raw JSON arguments.
    pub arguments: &'a Value,
    /// Whether the call is running or finished.
    pub status: ToolStatus,
    /// Captured output; `None` while no output is available.
    pub output: Option<&'a str>,
    /// Whether the tool failed.
    pub is_error: bool,
    /// Wall-clock duration when known.
    pub duration_ms: Option<u64>,
    /// Whether upstream output was already truncated.
    pub truncated: bool,
    /// Optional machine-readable output payload attached by the tool.
    pub structured_output: Option<&'a Value>,
}

/// Host-supplied rendering for one tool name or namespace.
pub trait ToolRenderer: Send + Sync {
    /// Render the call header, including any argument summary, wrapped to `width`.
    fn render_header(
        &self,
        name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>>;

    /// Render tool output with collapsed/expanded limits and error styling.
    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>>;

    /// Collapsed output line count used by the renderer's own view. This is
    /// informational for generic text output helpers.
    fn collapsed_lines(&self, _name: &str) -> usize {
        GENERIC_COLLAPSED_LINES
    }

    /// Optional child session id extracted from a finished tool's output.
    ///
    /// The transcript uses this hook to let a domain renderer expose
    /// child-session output without hardcoding tool names in the frontend.
    fn child_session_id(&self, _tool_name: &str, _output: &str) -> Option<String> {
        None
    }

    /// Optional host-formatted progress text for a running tool call.
    ///
    /// Returning `Some(text)` replaces the generic `progress: <raw>` line so
    /// hosts can summarize structured progress payloads without teaching
    /// `loom-tui` tool-specific schemas.
    fn format_progress(&self, _tool_name: &str, _progress: &str) -> Option<String> {
        None
    }
}

/// Convert arbitrary text to a single sanitized line.
pub fn single_line(text: &str) -> String {
    sanitize_text(text).replace('\n', " ")
}

/// Return the first string argument matching one of `keys`.
pub fn string_arg<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(value) = args.get(*key).and_then(Value::as_str) {
            return Some(value);
        }
    }
    None
}

/// Return an unsigned integer argument by key.
pub fn u64_arg(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

/// Style a span with the theme's tool style.
pub fn tool_span(text: impl Into<String>, theme: &Theme) -> Span<'static> {
    Span::styled(text.into(), theme.tool)
}

/// Style a span with the theme's base style.
pub fn base_span(text: impl Into<String>, theme: &Theme) -> Span<'static> {
    Span::styled(text.into(), theme.base)
}

/// Style a span with the theme's dim style.
pub fn dim_span(text: impl Into<String>, theme: &Theme) -> Span<'static> {
    Span::styled(text.into(), theme.dim)
}

/// Push a styled, wrapped line into `out`.
pub fn push_styled_wrapped(out: &mut Vec<Line<'static>>, text: &str, style: Style, width: usize) {
    let line = Line::from(vec![Span::styled(text.to_string(), style)]).style(style);
    out.extend(wrap_line(line, width));
}

/// Build the dim `error` / duration metadata line when either applies.
pub fn metadata_lines(
    is_error: bool,
    duration_ms: Option<u64>,
    theme: &Theme,
    width: usize,
) -> Option<Vec<Line<'static>>> {
    if !is_error && duration_ms.is_none() {
        return None;
    }
    let mut spans = Vec::new();
    if is_error {
        spans.push(Span::styled("error".to_string(), theme.error));
    }
    if let Some(duration) = duration_ms {
        if is_error {
            spans.push(Span::styled(" · ".to_string(), theme.dim));
        }
        spans.push(Span::styled(format!("{duration} ms"), theme.dim));
    }
    Some(wrap_line(Line::from(spans), width))
}

/// Render plain output text with `collapsed_lines` as the collapsed limit.
///
/// Errors are styled with `theme.error` and the first line carries an
/// `error: ` marker. Expanded output caps at 400 lines. Empty output from a
/// successful call adds nothing; error status and duration add a dim metadata
/// line.
pub fn render_output_text(
    view: &ToolView<'_>,
    expanded: bool,
    collapsed_lines: usize,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    let output = view.output.unwrap_or("");
    let mut lines = Vec::new();
    let line_style = if view.is_error {
        theme.error
    } else {
        theme.base
    };
    let cleaned = sanitize_text(output);
    let body = cleaned.trim_end_matches('\n');
    let raw_lines: Vec<&str> = if body.is_empty() {
        Vec::new()
    } else {
        body.split('\n').collect()
    };
    let limit = if expanded {
        EXPANDED_LINE_CAP
    } else {
        collapsed_lines.max(1)
    };
    let shown = raw_lines.len().min(limit);
    for (index, line) in raw_lines.iter().take(shown).enumerate() {
        let spans = if view.is_error && index == 0 {
            vec![
                Span::styled("error: ", theme.error),
                Span::styled((*line).to_string(), theme.error),
            ]
        } else {
            vec![Span::styled((*line).to_string(), line_style)]
        };
        let styled = Line::from(spans).style(line_style);
        lines.extend(wrap_line(styled, width));
    }
    let remaining = raw_lines.len().saturating_sub(shown);
    if remaining > 0 {
        let notice = if expanded {
            format!("… {remaining} {EXPANDED_TRUNCATED_NOTICE}")
        } else {
            format!("… {remaining} more lines (Ctrl+O to expand)")
        };
        push_styled_wrapped(&mut lines, &notice, theme.dim, width);
    }
    if let Some(meta) = metadata_lines(view.is_error, view.duration_ms, theme, width) {
        lines.extend(meta);
    }
    lines
}

/// Render a complete tool entry with a registered renderer.
pub fn render_tool_with(
    renderer: &dyn ToolRenderer,
    view: &ToolView<'_>,
    expanded: bool,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = renderer.render_header(view.name, view.arguments, theme, width);
    if view.output.is_some() {
        lines.extend(renderer.render_output(view, expanded, theme, width));
    }
    if view.truncated {
        push_styled_wrapped(&mut lines, "… output truncated", theme.dim, width);
    }
    lines
}

/// Default renderer for tools without a registered renderer.
#[derive(Debug, Clone, Copy, Default)]
pub struct GenericToolRenderer;

impl ToolRenderer for GenericToolRenderer {
    fn render_header(
        &self,
        name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        let empty = arguments.is_null()
            || arguments
                .as_object()
                .is_some_and(|object| object.is_empty());
        let mut spans = vec![tool_span(single_line(name), theme)];
        if !empty {
            let preview = serde_json::to_string(arguments).unwrap_or_default();
            spans.push(Span::raw(" "));
            spans.push(dim_span(single_line(&preview), theme));
        }
        wrap_line(Line::from(spans), width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        render_output_text(view, expanded, GENERIC_COLLAPSED_LINES, theme, width)
    }
}

/// Registry of tool renderers keyed by exact tool name or namespace.
///
/// Exact-name registrations win over namespace registrations. A namespace
/// matches `<namespace>:<tool>` or `<namespace>/<tool>`; the longest matching
/// namespace wins. Unregistered tools use the generic renderer.
#[derive(Clone)]
pub struct ToolRendererRegistry {
    exact: HashMap<String, Arc<dyn ToolRenderer>>,
    namespaces: HashMap<String, Arc<dyn ToolRenderer>>,
    generic: Arc<dyn ToolRenderer>,
}

impl Default for ToolRendererRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ToolRendererRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut exact: Vec<_> = self.exact.keys().collect();
        exact.sort();
        let mut namespaces: Vec<_> = self.namespaces.keys().collect();
        namespaces.sort();
        formatter
            .debug_struct("ToolRendererRegistry")
            .field("exact", &exact)
            .field("namespaces", &namespaces)
            .finish()
    }
}

impl PartialEq for ToolRendererRegistry {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.generic, &other.generic)
            && self.exact.len() == other.exact.len()
            && self.exact.iter().all(|(name, renderer)| {
                other
                    .exact
                    .get(name)
                    .is_some_and(|other| Arc::ptr_eq(renderer, other))
            })
            && self.namespaces.len() == other.namespaces.len()
            && self.namespaces.iter().all(|(namespace, renderer)| {
                other
                    .namespaces
                    .get(namespace)
                    .is_some_and(|other| Arc::ptr_eq(renderer, other))
            })
    }
}

impl Eq for ToolRendererRegistry {}

impl ToolRendererRegistry {
    /// Create an empty registry using [`GenericToolRenderer`] as fallback.
    pub fn new() -> Self {
        Self {
            exact: HashMap::new(),
            namespaces: HashMap::new(),
            generic: Arc::new(GenericToolRenderer),
        }
    }

    /// Register a renderer for an exact tool name.
    pub fn register(
        &mut self,
        name: impl Into<String>,
        renderer: Arc<dyn ToolRenderer>,
    ) -> &mut Self {
        self.exact.insert(name.into(), renderer);
        self
    }

    /// Register a renderer for a namespace prefix (`name` or `name/tool`).
    pub fn register_namespace(
        &mut self,
        namespace: impl Into<String>,
        renderer: Arc<dyn ToolRenderer>,
    ) -> &mut Self {
        self.namespaces.insert(namespace.into(), renderer);
        self
    }

    /// Builder form of [`Self::register`].
    pub fn with_renderer(
        mut self,
        name: impl Into<String>,
        renderer: Arc<dyn ToolRenderer>,
    ) -> Self {
        self.register(name, renderer);
        self
    }

    /// Builder form of [`Self::register_namespace`].
    pub fn with_namespace(
        mut self,
        namespace: impl Into<String>,
        renderer: Arc<dyn ToolRenderer>,
    ) -> Self {
        self.register_namespace(namespace, renderer);
        self
    }

    /// Replace the fallback renderer used for unregistered tools.
    pub fn set_generic(&mut self, renderer: Arc<dyn ToolRenderer>) {
        self.generic = renderer;
    }

    /// Resolve the renderer for a tool name.
    pub fn resolve(&self, name: &str) -> &dyn ToolRenderer {
        if let Some(renderer) = self.exact.get(name) {
            return renderer.as_ref();
        }
        let mut best: Option<(&str, &Arc<dyn ToolRenderer>)> = None;
        for (namespace, renderer) in &self.namespaces {
            let Some(rest) = name.strip_prefix(namespace.as_str()) else {
                continue;
            };
            if !(rest.starts_with(':') || rest.starts_with('/')) || rest.len() < 2 {
                continue;
            }
            if best.is_none_or(|(current, _)| namespace.len() > current.len()) {
                best = Some((namespace.as_str(), renderer));
            }
        }
        match best {
            Some((_, renderer)) => renderer.as_ref(),
            None => self.generic.as_ref(),
        }
    }

    /// Extract a child session id from a tool output using the resolved
    /// renderer's metadata hook.
    pub fn child_session_id(&self, tool_name: &str, output: &str) -> Option<String> {
        self.resolve(tool_name).child_session_id(tool_name, output)
    }
}

/// Render a generic tool call header wrapped to `width`.
///
/// Unknown tools show `name {json}` with a compact JSON preview in the dim
/// style. Hosts register domain renderers in [`ToolRendererRegistry`].
pub fn render_tool_call(
    name: &str,
    arguments: &Value,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    GenericToolRenderer.render_header(name, arguments, theme, width)
}

/// Render generic tool output with collapsed/expanded line limits and error
/// styling. The generic renderer collapses to four lines; expanded output caps
/// at 400 lines.
// Public API mirrors `ToolView` fields and config; each argument is distinct.
#[allow(clippy::too_many_arguments)]
pub fn render_tool_output(
    name: &str,
    arguments: &Value,
    output: &str,
    is_error: bool,
    duration_ms: Option<u64>,
    expanded: bool,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    let view = ToolView {
        name,
        arguments,
        status: ToolStatus::Done,
        output: Some(output),
        is_error,
        duration_ms,
        truncated: false,
        structured_output: None,
    };
    GenericToolRenderer.render_output(&view, expanded, theme, width)
}

/// Render a complete tool entry with the generic renderer: call header, then
/// output when present.
///
/// A `None` output renders only the call header. `Some("")` adds no output
/// lines beyond any metadata. `view.truncated` appends a dim truncation
/// notice after the output.
pub fn render_tool(
    view: &ToolView<'_>,
    expanded: bool,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    render_tool_with(&GenericToolRenderer, view, expanded, theme, width)
}
