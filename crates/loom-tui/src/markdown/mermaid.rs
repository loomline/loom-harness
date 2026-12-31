//! Pure-Rust Mermaid diagram renderer and display-only Markdown transform.
//!
//! Renders `flowchart`/`graph` (`TD`, `TB`, `LR`), `sequenceDiagram`, and
//! `stateDiagram`/`stateDiagram-v2` into Unicode box-drawing diagrams that fit
//! within a target column width. Unsupported, malformed, or overflowing diagrams
//! degrade cleanly to a dim fallback notice followed by the original Mermaid
//! source fence for normal syntax highlighting.

use std::collections::HashMap;

#[path = "mermaid_sequence.rs"]
mod sequence;

use crate::markdown::transform::MarkdownTransform;
use crate::width::display_width;
use sequence::render_sequence_diagram;

/// Default column budget when [`BuiltinMermaidTransform`] runs without an
/// explicit terminal width.
pub const DEFAULT_MERMAID_WIDTH: usize = 80;

/// Internal fenced code language emitted for pre-rendered Mermaid diagrams so
/// `blocks.rs` skips syntax highlighting and preserves box-drawing alignment.
pub(crate) const MERMAID_DIAGRAM_LANG: &str = "mermaid-diagram";

const MAX_NODES: usize = 64;
const MAX_EDGES: usize = 128;

/// Controls whether and when the built-in Mermaid renderer transforms fences.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum MermaidRenderMode {
    /// Leave Mermaid fenced code blocks as raw syntax-highlighted source.
    Off,
    /// Render completed Mermaid fenced code blocks into Unicode diagrams.
    #[default]
    On,
    /// Render both completed and still-streaming (unclosed) Mermaid fences.
    Streaming,
}

impl MermaidRenderMode {
    /// Parse a mode name case-insensitively.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "0" | "none" => Some(Self::Off),
            "on" | "true" | "1" => Some(Self::On),
            "streaming" | "stream" => Some(Self::Streaming),
            _ => None,
        }
    }

    /// Canonical lowercase name of this mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Streaming => "streaming",
        }
    }
}

/// Format the one-line fallback notice shown before raw Mermaid source.
pub(crate) fn fallback_notice(reason: &str) -> String {
    format!("[mermaid: {reason}; showing source]")
}

/// Return whether `line` is a fallback notice emitted by this module.
pub(crate) fn is_fallback_notice(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("[mermaid: ") && trimmed.ends_with("; showing source]")
}

/// Built-in pure-Rust Mermaid transform registered via [`MarkdownTransformPipeline`].
///
/// Hosts can configure its [`MermaidRenderMode`], replace it with a custom
/// [`MarkdownTransform`], or disable it entirely with [`MermaidRenderMode::Off`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinMermaidTransform {
    mode: MermaidRenderMode,
    max_width: usize,
}

impl BuiltinMermaidTransform {
    /// Create a transform with the given mode and [`DEFAULT_MERMAID_WIDTH`].
    pub const fn new(mode: MermaidRenderMode) -> Self {
        Self {
            mode,
            max_width: DEFAULT_MERMAID_WIDTH,
        }
    }

    /// Configure the maximum column width for rendered diagrams.
    pub const fn with_max_width(mut self, max_width: usize) -> Self {
        self.max_width = max_width;
        self
    }

    /// Configured render mode.
    pub const fn mode(&self) -> MermaidRenderMode {
        self.mode
    }
}

impl Default for BuiltinMermaidTransform {
    fn default() -> Self {
        Self::new(MermaidRenderMode::default())
    }
}

impl MarkdownTransform for BuiltinMermaidTransform {
    fn transform(&self, markdown: &str) -> String {
        if self.mode == MermaidRenderMode::Off {
            return markdown.to_string();
        }
        if !contains_mermaid_fence(markdown) {
            return markdown.to_string();
        }
        transform_mermaid_fences(markdown, self.mode, self.max_width)
    }
}

/// Cheap pre-scan so documents without Mermaid fences skip rewriting entirely.
pub(crate) fn contains_mermaid_fence(markdown: &str) -> bool {
    markdown.lines().any(|line| {
        let trimmed = line.trim_start_matches(' ');
        if trimmed.len() == line.len() && line.starts_with('\t') {
            return false;
        }
        fence_info(trimmed).is_some_and(|(_, _, lang)| lang.eq_ignore_ascii_case("mermaid"))
    })
}

fn fence_info(trimmed: &str) -> Option<(char, usize, &str)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let run = trimmed.chars().take_while(|ch| *ch == first).count();
    if run < 3 {
        return None;
    }
    let info = trimmed[run..].trim();
    if first == '`' && info.contains('`') {
        return None;
    }
    let lang = info
        .split(|ch: char| ch.is_whitespace() || ch == ',')
        .next()
        .unwrap_or("");
    Some((first, run, lang))
}

fn closes_fence(trimmed: &str, ch: char, len: usize) -> bool {
    let run = trimmed.chars().take_while(|c| *c == ch).count();
    run >= len && trimmed[run..].trim().is_empty()
}

fn transform_mermaid_fences(markdown: &str, mode: MermaidRenderMode, max_width: usize) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut lines = markdown.split_inclusive('\n').peekable();

    while let Some(raw_line) = lines.next() {
        let line_no_nl = raw_line.trim_end_matches(['\r', '\n']);
        let spaces = line_no_nl.bytes().take_while(|b| *b == b' ').count();
        let trimmed = &line_no_nl[spaces..];
        let Some((ch, fence_len, lang)) = (if spaces <= 3 {
            fence_info(trimmed)
        } else {
            None
        }) else {
            out.push_str(raw_line);
            continue;
        };

        if !lang.eq_ignore_ascii_case("mermaid") {
            // Pass non-Mermaid fences verbatim so nested ```mermaid text stays raw.
            out.push_str(raw_line);
            for inner in lines.by_ref() {
                out.push_str(inner);
                let inner_no_nl = inner.trim_end_matches(['\r', '\n']);
                let inner_spaces = inner_no_nl.bytes().take_while(|b| *b == b' ').count();
                if inner_spaces <= 3 && closes_fence(&inner_no_nl[inner_spaces..], ch, fence_len) {
                    break;
                }
            }
            continue;
        }

        let mut body = String::new();
        let mut closed = false;
        let mut closing_line = String::new();
        for inner in lines.by_ref() {
            let inner_no_nl = inner.trim_end_matches(['\r', '\n']);
            let inner_spaces = inner_no_nl.bytes().take_while(|b| *b == b' ').count();
            if inner_spaces <= 3 && closes_fence(&inner_no_nl[inner_spaces..], ch, fence_len) {
                closed = true;
                closing_line.push_str(inner);
                break;
            }
            body.push_str(inner);
        }

        if !closed && mode != MermaidRenderMode::Streaming {
            out.push_str(raw_line);
            out.push_str(&body);
            continue;
        }

        match render_mermaid(&body, max_width) {
            MermaidRender::Diagram(diagram_lines) => {
                let indent = &line_no_nl[..spaces];
                let fence: String = std::iter::repeat_n(ch, fence_len).collect();
                out.push_str(indent);
                out.push_str(&fence);
                out.push_str(MERMAID_DIAGRAM_LANG);
                out.push('\n');
                for dline in diagram_lines {
                    out.push_str(indent);
                    out.push_str(&dline);
                    out.push('\n');
                }
                out.push_str(indent);
                out.push_str(&fence);
                if closed && closing_line.ends_with('\n') {
                    out.push('\n');
                }
            }
            MermaidRender::Fallback(reason) => {
                let indent = &line_no_nl[..spaces];
                out.push_str(indent);
                out.push_str(&fallback_notice(reason));
                out.push_str("\n\n");
                out.push_str(raw_line);
                out.push_str(&body);
                if closed {
                    out.push_str(&closing_line);
                }
            }
        }
    }

    out
}

/// Output of rendering one Mermaid diagram body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MermaidRender {
    Diagram(Vec<String>),
    Fallback(&'static str),
}

/// Render a Mermaid diagram body into Unicode lines fitting within `max_width`.
pub(crate) fn render_mermaid(source: &str, max_width: usize) -> MermaidRender {
    let max_width = max_width.max(1);
    let first_line = source
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("%%"));
    let Some(header) = first_line else {
        return MermaidRender::Fallback("malformed diagram");
    };
    let mut parts = header.split_whitespace();
    let kind = parts.next().unwrap_or("");
    match kind {
        "flowchart" | "graph" => {
            let dir = match parts.next().unwrap_or("TD") {
                "TD" | "TB" => FlowDir::TopDown,
                "LR" => FlowDir::LeftRight,
                _ => return MermaidRender::Fallback("unsupported diagram type"),
            };
            render_flowchart(source, dir, max_width)
        }
        "sequenceDiagram" => render_sequence_diagram(source, max_width),
        "stateDiagram" | "stateDiagram-v2" => render_state_diagram(source, max_width),
        _ => MermaidRender::Fallback("unsupported diagram type"),
    }
}

// ---------------------------------------------------------------------------
// Flowchart / State graph shared model and renderer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlowDir {
    TopDown,
    LeftRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeShape {
    Rect,
    Rounded,
    Decision,
    Circle,
    Start,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeStyle {
    Solid,
    Dotted,
    Thick,
    Line,
}

#[derive(Debug, Clone)]
struct GraphNode {
    label: String,
    shape: NodeShape,
}

#[derive(Debug, Clone)]
struct GraphEdge {
    from: usize,
    to: usize,
    label: Option<String>,
    style: EdgeStyle,
}

#[derive(Default)]
struct Graph {
    nodes: Vec<GraphNode>,
    index: HashMap<String, usize>,
    edges: Vec<GraphEdge>,
}

impl Graph {
    fn upsert_node(
        &mut self,
        id: &str,
        label: Option<String>,
        shape: Option<NodeShape>,
    ) -> Option<usize> {
        if let Some(&idx) = self.index.get(id) {
            if let Some(lbl) = label
                && !lbl.is_empty()
            {
                self.nodes[idx].label = lbl;
            }
            if let Some(sh) = shape {
                self.nodes[idx].shape = sh;
            }
            return Some(idx);
        }
        if self.nodes.len() >= MAX_NODES {
            return None;
        }
        let idx = self.nodes.len();
        self.nodes.push(GraphNode {
            label: label.unwrap_or_else(|| id.to_string()),
            shape: shape.unwrap_or(NodeShape::Rect),
        });
        self.index.insert(id.to_string(), idx);
        Some(idx)
    }

    fn add_edge(
        &mut self,
        from: usize,
        to: usize,
        label: Option<String>,
        style: EdgeStyle,
    ) -> bool {
        if self.edges.len() >= MAX_EDGES {
            return false;
        }
        self.edges.push(GraphEdge {
            from,
            to,
            label: label.filter(|s| !s.trim().is_empty()),
            style,
        });
        true
    }
}

fn strip_quotes(s: &str) -> String {
    let t = s.trim();
    if let Some(inner) = t.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        inner.to_string()
    } else {
        t.to_string()
    }
}

fn split_statements(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut bracket_depth = 0usize;
    let mut in_quote = false;
    for (i, ch) in line.char_indices() {
        match ch {
            '"' => in_quote = !in_quote,
            '[' | '(' | '{' if !in_quote => bracket_depth += 1,
            ']' | ')' | '}' if !in_quote => bracket_depth = bracket_depth.saturating_sub(1),
            ';' if !in_quote && bracket_depth == 0 => {
                let seg = line[start..i].trim();
                if !seg.is_empty() {
                    out.push(seg);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = line[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

/// Parse one node token like `A[Start]`, `B{Ok?}`, `C((End))`, `D(Step)`, or bare `A`.
fn parse_node_token(input: &str) -> Option<(String, Option<String>, Option<NodeShape>, usize)> {
    let trimmed = input.trim_start();
    let lead = input.len() - trimmed.len();
    let id_len = trimmed
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'-' | b'.'))
        .count();
    if id_len == 0 {
        return None;
    }
    let id = trimmed[..id_len].to_string();
    let rest = &trimmed[id_len..];

    let shape_delim = [
        ("((", "))", NodeShape::Circle),
        ("([", "])", NodeShape::Rounded),
        ("[", "]", NodeShape::Rect),
        ("{", "}", NodeShape::Decision),
        ("(", ")", NodeShape::Rounded),
    ];
    for (open, close, shape) in shape_delim {
        if let Some(after_open) = rest.strip_prefix(open)
            && let Some(end) = after_open.find(close)
        {
            let label = strip_quotes(&after_open[..end]);
            let consumed = lead + id_len + open.len() + end + close.len();
            return Some((id, Some(label), Some(shape), consumed));
        }
    }
    Some((id, None, None, lead + id_len))
}

/// Parse an edge operator at the start of `input`.
fn parse_edge_op(input: &str) -> Option<(EdgeStyle, Option<String>, usize)> {
    let trimmed = input.trim_start();
    let lead = input.len() - trimmed.len();

    // Pipe-labeled operators: `-.->|label|`, `==>|label|`, `-->|label|`, `---|label|`.
    let ops = [
        ("-.->", EdgeStyle::Dotted),
        ("==>", EdgeStyle::Thick),
        ("-->", EdgeStyle::Solid),
        ("---", EdgeStyle::Line),
    ];
    for (sym, style) in ops {
        if let Some(after) = trimmed.strip_prefix(sym) {
            let after_ws = after.trim_start();
            let ws_len = after.len() - after_ws.len();
            if let Some(lbl_rest) = after_ws.strip_prefix('|')
                && let Some(end_pipe) = lbl_rest.find('|')
            {
                let label = lbl_rest[..end_pipe].trim().to_string();
                let consumed = lead + sym.len() + ws_len + 1 + end_pipe + 1;
                return Some((style, Some(label), consumed));
            }
            return Some((style, None, lead + sym.len()));
        }
    }

    // Inline labeled operators: `-- label -->`, `-. label .->`, `== label ==>`.
    let inline_ops = [
        ("-- ", " -->", EdgeStyle::Solid),
        ("-. ", " .->", EdgeStyle::Dotted),
        ("== ", " ==>", EdgeStyle::Thick),
    ];
    for (open, close, style) in inline_ops {
        if let Some(after_open) = trimmed.strip_prefix(open)
            && let Some(end) = after_open.find(close)
        {
            let label = after_open[..end].trim().to_string();
            let consumed = lead + open.len() + end + close.len();
            return Some((style, Some(label), consumed));
        }
    }

    None
}

fn render_flowchart(source: &str, dir: FlowDir, max_width: usize) -> MermaidRender {
    let mut graph = Graph::default();
    let mut skipped_header = false;

    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if !skipped_header {
            skipped_header = true;
            continue;
        }
        for stmt in split_statements(line) {
            let first_word = stmt.split_whitespace().next().unwrap_or("");
            if matches!(
                first_word,
                "subgraph" | "end" | "classDef" | "class" | "style" | "linkStyle" | "click"
            ) {
                continue;
            }
            let mut cursor = stmt;
            let Some((id, label, shape, consumed)) = parse_node_token(cursor) else {
                continue;
            };
            let Some(mut prev_idx) = graph.upsert_node(&id, label, shape) else {
                return MermaidRender::Fallback("too wide");
            };
            cursor = &cursor[consumed..];
            while let Some((style, edge_label, op_len)) = parse_edge_op(cursor) {
                cursor = &cursor[op_len..];
                let Some((next_id, next_label, next_shape, next_len)) = parse_node_token(cursor)
                else {
                    break;
                };
                let Some(next_idx) = graph.upsert_node(&next_id, next_label, next_shape) else {
                    return MermaidRender::Fallback("too wide");
                };
                if !graph.add_edge(prev_idx, next_idx, edge_label, style) {
                    return MermaidRender::Fallback("malformed diagram");
                }
                prev_idx = next_idx;
                cursor = &cursor[next_len..];
            }
        }
    }

    if graph.nodes.is_empty() {
        return MermaidRender::Fallback("malformed diagram");
    }
    render_graph(&graph, dir, max_width)
}

fn render_state_diagram(source: &str, max_width: usize) -> MermaidRender {
    let mut graph = Graph::default();
    let mut skipped_header = false;

    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if !skipped_header {
            skipped_header = true;
            continue;
        }
        if line.starts_with("note ") || line == "end note" {
            continue;
        }
        if let Some(rest) = line.strip_prefix("state ")
            && let Some((label_part, alias)) = rest.split_once(" as ")
        {
            let id = alias.trim();
            let label = strip_quotes(label_part);
            if !id.is_empty() {
                graph.upsert_node(id, Some(label), Some(NodeShape::Rounded));
            }
            continue;
        }
        if let Some((lhs, rhs)) = line.split_once("-->") {
            let from_raw = lhs.trim();
            let (to_raw, edge_label) = match rhs.split_once(':') {
                Some((target, lbl)) => (target.trim(), Some(lbl.trim().to_string())),
                None => (rhs.trim(), None),
            };
            if from_raw.is_empty() || to_raw.is_empty() {
                continue;
            }
            let from_idx = if from_raw == "[*]" {
                graph.upsert_node("__start__", Some("●".to_string()), Some(NodeShape::Start))
            } else {
                graph.upsert_node(from_raw, None, Some(NodeShape::Rounded))
            };
            let to_idx = if to_raw == "[*]" {
                graph.upsert_node("__end__", Some("◉".to_string()), Some(NodeShape::End))
            } else {
                graph.upsert_node(to_raw, None, Some(NodeShape::Rounded))
            };
            let (Some(from), Some(to)) = (from_idx, to_idx) else {
                return MermaidRender::Fallback("too wide");
            };
            graph.add_edge(from, to, edge_label, EdgeStyle::Solid);
        } else if !line.contains(' ') {
            graph.upsert_node(line, None, Some(NodeShape::Rounded));
        }
    }

    if graph.nodes.is_empty() {
        return MermaidRender::Fallback("malformed diagram");
    }
    render_graph(&graph, FlowDir::TopDown, max_width)
}

fn assign_layers(graph: &Graph) -> Vec<Vec<usize>> {
    let n = graph.nodes.len();
    let mut in_degree = vec![0usize; n];
    for edge in &graph.edges {
        if edge.from != edge.to {
            in_degree[edge.to] += 1;
        }
    }
    let mut layer = vec![0usize; n];
    // Relax edges up to n-1 times (cycle-safe Bellman-Ford longest path).
    let max_layer = n.saturating_sub(1);
    for _ in 0..n {
        let mut changed = false;
        for edge in &graph.edges {
            if edge.from == edge.to {
                continue;
            }
            let cand = (layer[edge.from] + 1).min(max_layer);
            if cand > layer[edge.to] {
                layer[edge.to] = cand;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let num_layers = layer.iter().copied().max().unwrap_or(0) + 1;
    let mut layers = vec![Vec::new(); num_layers];
    for (idx, &l) in layer.iter().enumerate() {
        layers[l].push(idx);
    }
    layers.retain(|row| !row.is_empty());
    layers
}

fn render_node_box(node: &GraphNode) -> [String; 3] {
    match node.shape {
        NodeShape::Start => ["   ".to_string(), " ● ".to_string(), "   ".to_string()],
        NodeShape::End => ["   ".to_string(), " ◉ ".to_string(), "   ".to_string()],
        _ => {
            let text_w = display_width(&node.label);
            let inner_w = text_w + 2;
            let (tl, tr, bl, br, lch, rch) = match node.shape {
                NodeShape::Rounded => ('╭', '╮', '╰', '╯', '│', '│'),
                NodeShape::Circle => ('╭', '╮', '╰', '╯', '(', ')'),
                NodeShape::Decision => ('┌', '┐', '└', '┘', '◇', '◇'),
                _ => ('┌', '┐', '└', '┘', '│', '│'),
            };
            let bar = "─".repeat(inner_w);
            [
                format!("{tl}{bar}{tr}"),
                format!("{lch} {} {rch}", node.label),
                format!("{bl}{bar}{br}"),
            ]
        }
    }
}

fn set_char(canvas: &mut [char], col: usize, ch: char) {
    if let Some(cell) = canvas.get_mut(col) {
        *cell = ch;
    }
}

fn write_str(canvas: &mut [char], col: usize, text: &str) {
    let mut pos = col;
    for ch in text.chars() {
        let cw = display_width(&ch.to_string()).max(1);
        if pos + cw > canvas.len() {
            break;
        }
        canvas[pos] = ch;
        for extra in 1..cw {
            canvas[pos + extra] = '\0';
        }
        pos += cw;
    }
}

fn chars_to_string(row: &[char]) -> String {
    row.iter()
        .copied()
        .filter(|ch| *ch != '\0')
        .collect::<String>()
        .trim_end()
        .to_string()
}

fn render_graph(graph: &Graph, dir: FlowDir, max_width: usize) -> MermaidRender {
    let layers = assign_layers(graph);
    match dir {
        FlowDir::TopDown => render_top_down(graph, &layers, max_width),
        FlowDir::LeftRight => render_left_right(graph, &layers, max_width),
    }
}

fn render_top_down(graph: &Graph, layers: &[Vec<usize>], max_width: usize) -> MermaidRender {
    let boxes: Vec<[String; 3]> = graph.nodes.iter().map(render_node_box).collect();
    let box_widths: Vec<usize> = boxes.iter().map(|b| display_width(&b[0])).collect();
    let gap = 3usize;

    let layer_widths: Vec<usize> = layers
        .iter()
        .map(|row| {
            let sum: usize = row.iter().map(|&idx| box_widths[idx]).sum();
            sum + gap * row.len().saturating_sub(1)
        })
        .collect();
    let total_width = layer_widths.iter().copied().max().unwrap_or(1);
    if total_width > max_width {
        return MermaidRender::Fallback("too wide");
    }

    let mut centers = vec![0usize; graph.nodes.len()];
    let mut out = Vec::new();

    for (l_idx, row) in layers.iter().enumerate() {
        let lw = layer_widths[l_idx];
        let mut x = (total_width - lw) / 2;
        let mut top = String::new();
        let mut mid = String::new();
        let mut bot = String::new();
        top.push_str(&" ".repeat(x));
        mid.push_str(&" ".repeat(x));
        bot.push_str(&" ".repeat(x));
        for (pos, &node_idx) in row.iter().enumerate() {
            if pos > 0 {
                top.push_str(&" ".repeat(gap));
                mid.push_str(&" ".repeat(gap));
                bot.push_str(&" ".repeat(gap));
                x += gap;
            }
            let b = &boxes[node_idx];
            top.push_str(&b[0]);
            mid.push_str(&b[1]);
            bot.push_str(&b[2]);
            centers[node_idx] = x + box_widths[node_idx] / 2;
            x += box_widths[node_idx];
        }
        // Trim empty padding rows on start/end symbols (`●`, `◉`).
        if !top.trim().is_empty() {
            out.push(top.trim_end().to_string());
        }
        out.push(mid.trim_end().to_string());
        if !bot.trim().is_empty() {
            out.push(bot.trim_end().to_string());
        }

        if l_idx + 1 >= layers.len() {
            continue;
        }
        let next_set: &[usize] = &layers[l_idx + 1];
        let step_edges: Vec<&GraphEdge> = graph
            .edges
            .iter()
            .filter(|e| row.contains(&e.from) && next_set.contains(&e.to))
            .collect();
        if step_edges.is_empty() {
            out.push(String::new());
            continue;
        }

        // Precompute next layer centers so connectors aim accurately at boxes.
        let next_lw = layer_widths[l_idx + 1];
        let mut nx = (total_width - next_lw) / 2;
        for (pos, &node_idx) in next_set.iter().enumerate() {
            if pos > 0 {
                nx += gap;
            }
            centers[node_idx] = nx + box_widths[node_idx] / 2;
            nx += box_widths[node_idx];
        }

        if step_edges.len() == 1 && centers[step_edges[0].from] == centers[step_edges[0].to] {
            let e = step_edges[0];
            let cx = centers[e.from];
            let mut stem = vec![' '; total_width];
            set_char(&mut stem, cx, '│');
            if let Some(lbl) = &e.label {
                let candidate = cx + 2;
                if candidate + display_width(lbl) <= max_width {
                    stem.resize(candidate + display_width(lbl), ' ');
                    write_str(&mut stem, candidate, lbl);
                }
            }
            out.push(chars_to_string(&stem));
            let mut tip = vec![' '; total_width];
            set_char(&mut tip, cx, '▼');
            out.push(chars_to_string(&tip));
        } else {
            let mut drops = vec![' '; total_width];
            let mut bus = vec![' '; total_width];
            let mut tips = vec![' '; total_width];
            let mut min_x = usize::MAX;
            let mut max_x = 0usize;
            let mut up = vec![false; total_width];
            let mut down = vec![false; total_width];
            for e in &step_edges {
                let sx = centers[e.from];
                let dx = centers[e.to];
                set_char(&mut drops, sx, '│');
                set_char(&mut tips, dx, '▼');
                if sx < total_width {
                    up[sx] = true;
                }
                if dx < total_width {
                    down[dx] = true;
                }
                min_x = min_x.min(sx).min(dx);
                max_x = max_x.max(sx).max(dx);
            }
            if min_x <= max_x && max_x < total_width {
                for x in min_x..=max_x {
                    let left = x > min_x;
                    let right = x < max_x;
                    let u = up[x];
                    let d = down[x];
                    let glyph = match (left, right, u, d) {
                        (true, true, true, true) => '┼',
                        (true, true, true, false) => '┴',
                        (true, true, false, true) => '┬',
                        (false, true, true, true) => '├',
                        (true, false, true, true) => '┤',
                        (false, true, true, false) => '└',
                        (true, false, true, false) => '┘',
                        (false, true, false, true) => '┌',
                        (true, false, false, true) => '┐',
                        (false, false, true, true) => '│',
                        (true, true, false, false) => '─',
                        _ => ' ',
                    };
                    bus[x] = glyph;
                }
            }
            out.push(chars_to_string(&drops));
            out.push(chars_to_string(&bus));
            // Optional compact label line when space allows.
            let labels: Vec<String> = step_edges.iter().filter_map(|e| e.label.clone()).collect();
            if !labels.is_empty() {
                let joined = labels.join(" / ");
                if display_width(&joined) <= max_width {
                    out.push(joined);
                }
            }
            out.push(chars_to_string(&tips));
        }
    }

    if out.iter().any(|l| display_width(l) > max_width) {
        return MermaidRender::Fallback("too wide");
    }
    MermaidRender::Diagram(out)
}

fn edge_arrow_lr(style: EdgeStyle, label: Option<&str>, width: usize) -> String {
    let width = width.max(2);
    let (fill, tip) = match style {
        EdgeStyle::Solid => ('─', '▶'),
        EdgeStyle::Dotted => ('┄', '▶'),
        EdgeStyle::Thick => ('═', '▶'),
        EdgeStyle::Line => ('─', '─'),
    };
    if let Some(lbl) = label
        && !lbl.is_empty()
    {
        let lw = display_width(lbl);
        if lw + 3 <= width {
            let left = (width - lw - 1) / 2;
            let right = width - lw - 1 - left;
            return format!(
                "{}{}{}{}",
                std::iter::repeat_n(fill, left).collect::<String>(),
                lbl,
                std::iter::repeat_n(fill, right).collect::<String>(),
                tip
            );
        }
    }
    let mut s: String = std::iter::repeat_n(fill, width.saturating_sub(1)).collect();
    s.push(tip);
    s
}

fn render_left_right(graph: &Graph, layers: &[Vec<usize>], max_width: usize) -> MermaidRender {
    let boxes: Vec<[String; 3]> = graph.nodes.iter().map(render_node_box).collect();
    let box_widths: Vec<usize> = boxes.iter().map(|b| display_width(&b[0])).collect();
    let col_widths: Vec<usize> = layers
        .iter()
        .map(|col| col.iter().map(|&idx| box_widths[idx]).max().unwrap_or(1))
        .collect();

    let mut conn_widths = Vec::with_capacity(layers.len().saturating_sub(1));
    for l_idx in 0..layers.len().saturating_sub(1) {
        let max_lbl = graph
            .edges
            .iter()
            .filter(|e| layers[l_idx].contains(&e.from) && layers[l_idx + 1].contains(&e.to))
            .filter_map(|e| e.label.as_deref())
            .map(display_width)
            .max()
            .unwrap_or(0);
        let cw = if max_lbl > 0 { max_lbl + 3 } else { 4 };
        conn_widths.push(cw);
    }

    let total_width: usize = col_widths.iter().sum::<usize>() + conn_widths.iter().sum::<usize>();
    if total_width > max_width {
        return MermaidRender::Fallback("too wide");
    }

    let max_rows = layers.iter().map(Vec::len).max().unwrap_or(1);
    let height = max_rows * 3 + max_rows.saturating_sub(1);
    let mut grid = vec![vec![' '; total_width]; height];

    let mut col_x = vec![0usize; layers.len()];
    let mut x = 0usize;
    for (l_idx, cw) in col_widths.iter().enumerate() {
        col_x[l_idx] = x;
        x += cw + conn_widths.get(l_idx).copied().unwrap_or(0);
    }

    for (l_idx, col) in layers.iter().enumerate() {
        for (r_idx, &node_idx) in col.iter().enumerate() {
            let y = r_idx * 4;
            let b = &boxes[node_idx];
            for (dy, line) in b.iter().enumerate() {
                write_str(&mut grid[y + dy], col_x[l_idx], line);
            }
        }
    }

    // Draw horizontal connectors between adjacent layers.
    for l_idx in 0..layers.len().saturating_sub(1) {
        let cw = conn_widths[l_idx];
        let start_x = col_x[l_idx] + col_widths[l_idx];
        let mid_x = start_x + cw / 2;
        let step_edges: Vec<&GraphEdge> = graph
            .edges
            .iter()
            .filter(|e| layers[l_idx].contains(&e.from) && layers[l_idx + 1].contains(&e.to))
            .collect();
        for e in step_edges {
            let Some(sr) = layers[l_idx].iter().position(|&id| id == e.from) else {
                continue;
            };
            let Some(dr) = layers[l_idx + 1].iter().position(|&id| id == e.to) else {
                continue;
            };
            let sy = sr * 4 + 1;
            let dy = dr * 4 + 1;
            if sy == dy {
                let arrow = edge_arrow_lr(e.style, e.label.as_deref(), cw);
                write_str(&mut grid[sy], start_x, &arrow);
            } else {
                let (top_y, bot_y) = if sy < dy { (sy, dy) } else { (dy, sy) };
                for cx in start_x..mid_x {
                    set_char(&mut grid[sy], cx, '─');
                }
                for row_buf in grid.iter_mut().take(bot_y + 1).skip(top_y) {
                    set_char(row_buf, mid_x, '│');
                }
                set_char(&mut grid[sy], mid_x, if sy < dy { '┐' } else { '┘' });
                set_char(&mut grid[dy], mid_x, if sy < dy { '└' } else { '┌' });
                let rem = (start_x + cw).saturating_sub(mid_x + 1);
                if rem > 0 {
                    let arrow = edge_arrow_lr(e.style, e.label.as_deref(), rem);
                    write_str(&mut grid[dy], mid_x + 1, &arrow);
                }
            }
        }
    }

    let out: Vec<String> = grid.iter().map(|r| chars_to_string(r)).collect();
    MermaidRender::Diagram(out)
}

#[cfg(test)]
#[path = "mermaid_tests.rs"]
mod tests;
