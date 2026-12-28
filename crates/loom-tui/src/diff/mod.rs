//! Enhanced unified and split diff rendering with syntax highlighting,
//! intra-line word diff, line-number gutters, and copy-paste chrome metadata.
//!
//! Legacy [`render_unified_diff`] and [`render_file_diff`] preserve compact
//! gutter-free output; [`render_unified_diff_with_options`] and
//! [`render_file_diff_with_options`] enable dual line-number gutters, whole-hunk
//! syntax highlighting, intra-line word diff emphasis, and responsive 50/50
//! split layout.

mod split;
mod unified;
mod word;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::highlight::LineHighlighter;
use crate::term::ColorDepth;
use crate::theme::{Theme, adapt_color};
use crate::width::{sanitize_text, wrap_line};

/// Maximum number of diff lines rendered before a truncation notice is shown.
pub const MAX_DIFF_LINES: usize = 2000;

/// Truncation notice appended when a diff exceeds [`MAX_DIFF_LINES`].
pub const DIFF_TRUNCATED_NOTICE: &str = "… diff truncated";

/// Minimum viewport width where [`DiffLayout::Auto`] selects split mode.
pub const SPLIT_AUTO_MIN_WIDTH: usize = 120;

/// Minimum viewport width where [`DiffLayout::Split`] renders side-by-side.
pub const SPLIT_FORCE_MIN_WIDTH: usize = 80;

/// Layout mode for diff rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffLayout {
    /// Side-by-side split view at wide viewports (`>= 120` cols), unified otherwise.
    #[default]
    Auto,
    /// Always render unified single-column diffs.
    Unified,
    /// Side-by-side split view when viewport is at least 80 columns, unified below.
    Split,
}

impl DiffLayout {
    /// Parse a layout name case-insensitively, ignoring surrounding whitespace.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "unified" => Some(Self::Unified),
            "split" => Some(Self::Split),
            _ => None,
        }
    }

    /// Canonical lowercase name for configuration and display.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Unified => "unified",
            Self::Split => "split",
        }
    }
}

/// Options controlling enhanced diff rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffRenderOptions<'a> {
    /// Layout mode (`Auto`, `Unified`, or `Split`).
    pub layout: DiffLayout,
    /// Optional file path used to select syntax highlighting by extension.
    pub file_path: Option<&'a str>,
    /// Show right-aligned line-number gutters derived from hunk headers.
    pub line_numbers: bool,
    /// Apply whole-hunk syntax highlighting when `file_path` resolves a syntax.
    pub syntax_highlight: bool,
    /// Highlight changed tokens within small paired `-`/`+` line blocks.
    pub word_diff: bool,
}

impl Default for DiffRenderOptions<'_> {
    fn default() -> Self {
        Self {
            layout: DiffLayout::Auto,
            file_path: None,
            line_numbers: true,
            syntax_highlight: true,
            word_diff: true,
        }
    }
}

/// Which column of a split diff a selection belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SplitSide {
    Left,
    Right,
}

/// Non-copyable chrome metadata detected on one rendered diff line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineChrome {
    /// Unified diff line whose gutter ends at `content_start` (char offset).
    Unified { content_start: usize },
    /// Split diff row with left/right gutters and a center divider.
    Split {
        left_start: usize,
        left_end: usize,
        right_start: usize,
        left_empty: bool,
        right_empty: bool,
    },
}

/// Resolved color-depth-adaptive styles for enhanced diff rendering.
#[derive(Debug, Clone, Copy)]
pub(super) struct DiffStyles {
    pub(super) gutter: Style,
    pub(super) gutter_add: Style,
    pub(super) gutter_del: Style,
    pub(super) divider: Style,
    pub(super) context_line: Style,
    pub(super) add_line: Style,
    pub(super) del_line: Style,
    pub(super) add_marker: Style,
    pub(super) del_marker: Style,
    pub(super) add_emphasis: Style,
    pub(super) del_emphasis: Style,
}

pub(super) fn diff_styles(theme: &Theme) -> DiffStyles {
    match theme.color_depth {
        ColorDepth::None => {
            let gutter = theme.dim.add_modifier(Modifier::DIM);
            let divider = theme.border.add_modifier(Modifier::DIM);
            let emphasis = Style::default().add_modifier(Modifier::REVERSED);
            DiffStyles {
                gutter,
                gutter_add: gutter,
                gutter_del: gutter,
                divider,
                context_line: theme.base,
                add_line: theme.base,
                del_line: theme.base,
                add_marker: theme.base,
                del_marker: theme.base,
                add_emphasis: emphasis,
                del_emphasis: emphasis,
            }
        }
        ColorDepth::Ansi16 => {
            let add_fg = theme
                .tool_diff_add
                .fg
                .map(|c| adapt_color(c, ColorDepth::Ansi16));
            let del_fg = theme
                .tool_diff_del
                .fg
                .map(|c| adapt_color(c, ColorDepth::Ansi16));
            let add_line = Style::default().fg(add_fg.unwrap_or(Color::Green));
            let del_line = Style::default().fg(del_fg.unwrap_or(Color::Red));
            DiffStyles {
                gutter: theme.dim,
                gutter_add: theme.dim,
                gutter_del: theme.dim,
                divider: theme.border,
                context_line: theme.base,
                add_line,
                del_line,
                add_marker: add_line,
                del_marker: del_line,
                add_emphasis: add_line.add_modifier(Modifier::REVERSED),
                del_emphasis: del_line.add_modifier(Modifier::REVERSED),
            }
        }
        ColorDepth::TrueColor | ColorDepth::Ansi256 => {
            let is_light = theme.is_light();
            let depth = theme.color_depth;
            let add_tint = adapt_color(
                if is_light {
                    Color::Rgb(222, 242, 226)
                } else {
                    Color::Rgb(22, 48, 32)
                },
                depth,
            );
            let del_tint = adapt_color(
                if is_light {
                    Color::Rgb(250, 226, 228)
                } else {
                    Color::Rgb(56, 24, 32)
                },
                depth,
            );
            let add_emph_bg = adapt_color(
                if is_light {
                    Color::Rgb(170, 226, 182)
                } else {
                    Color::Rgb(36, 86, 52)
                },
                depth,
            );
            let del_emph_bg = adapt_color(
                if is_light {
                    Color::Rgb(242, 178, 188)
                } else {
                    Color::Rgb(96, 36, 48)
                },
                depth,
            );
            let add_bg = theme.tool_diff_add.bg.unwrap_or(add_tint);
            let del_bg = theme.tool_diff_del.bg.unwrap_or(del_tint);
            let add_line = Style::default()
                .fg(theme.tool_diff_add.fg.unwrap_or(Color::Green))
                .bg(add_bg);
            let del_line = Style::default()
                .fg(theme.tool_diff_del.fg.unwrap_or(Color::Red))
                .bg(del_bg);
            DiffStyles {
                gutter: theme.dim,
                gutter_add: theme.dim.bg(add_bg),
                gutter_del: theme.dim.bg(del_bg),
                divider: theme.border,
                context_line: theme.base,
                add_line,
                del_line,
                add_marker: add_line,
                del_marker: del_line,
                add_emphasis: add_line.bg(add_emph_bg).add_modifier(Modifier::BOLD),
                del_emphasis: del_line.bg(del_emph_bg).add_modifier(Modifier::BOLD),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DiffLineKind {
    Header,
    Hunk,
    Context,
    Del,
    Add,
}

#[derive(Debug, Clone)]
pub(super) struct ParsedDiffLine {
    pub(super) kind: DiffLineKind,
    pub(super) raw: String,
    pub(super) content: String,
    pub(super) old_line: Option<usize>,
    pub(super) new_line: Option<usize>,
}

pub(super) fn single_line(text: &str) -> String {
    sanitize_text(text).replace('\n', " ")
}

pub(super) fn style_for_line(line: &str, theme: &Theme) -> Style {
    if line.starts_with("@@") {
        theme.accent
    } else if is_metadata_header(line) {
        theme.dim
    } else if line.starts_with('+') {
        theme.tool_diff_add
    } else if line.starts_with('-') {
        theme.tool_diff_del
    } else {
        theme.base
    }
}

pub(super) fn is_metadata_header(line: &str) -> bool {
    line.starts_with("diff --git")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
        || line.starts_with("index ")
        || line.starts_with("new file mode")
        || line.starts_with("deleted file mode")
        || line.starts_with("old mode")
        || line.starts_with("new mode")
        || line.starts_with("rename ")
        || line.starts_with("similarity index")
        || line.starts_with("\\ ")
}

pub(super) fn styled_wrapped(text: &str, style: Style, width: usize) -> Vec<Line<'static>> {
    let line = Line::from(vec![Span::styled(text.to_string(), style)]).style(style);
    wrap_line(line, width)
}

/// Parse `@@ -old[,count] +new[,count] @@` hunk headers, returning `(old_start, new_start)`.
pub(super) fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@")?;
    let end = rest.find("@@")?;
    let header = rest[..end].trim();
    let mut parts = header.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let old_start = old_part.split(',').next()?.parse::<usize>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<usize>().ok()?;
    Some((old_start, new_start))
}

pub(super) fn parse_diff_lines(body: &str) -> (Vec<ParsedDiffLine>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut old_cur: Option<usize> = None;
    let mut new_cur: Option<usize> = None;

    for (index, line) in body.split('\n').enumerate() {
        if index >= MAX_DIFF_LINES {
            truncated = true;
            break;
        }
        if line.starts_with("@@") {
            if let Some((old_start, new_start)) = parse_hunk_header(line) {
                old_cur = Some(old_start);
                new_cur = Some(new_start);
            }
            out.push(ParsedDiffLine {
                kind: DiffLineKind::Hunk,
                raw: line.to_string(),
                content: line.to_string(),
                old_line: None,
                new_line: None,
            });
        } else if is_metadata_header(line) {
            out.push(ParsedDiffLine {
                kind: DiffLineKind::Header,
                raw: line.to_string(),
                content: line.to_string(),
                old_line: None,
                new_line: None,
            });
        } else if let Some(rest) = line.strip_prefix('+') {
            let new_num = new_cur.inspect(|n| {
                new_cur = Some(n.saturating_add(1));
            });
            out.push(ParsedDiffLine {
                kind: DiffLineKind::Add,
                raw: line.to_string(),
                content: rest.to_string(),
                old_line: None,
                new_line: new_num,
            });
        } else if let Some(rest) = line.strip_prefix('-') {
            let old_num = old_cur.inspect(|n| {
                old_cur = Some(n.saturating_add(1));
            });
            out.push(ParsedDiffLine {
                kind: DiffLineKind::Del,
                raw: line.to_string(),
                content: rest.to_string(),
                old_line: old_num,
                new_line: None,
            });
        } else {
            let content = line.strip_prefix(' ').unwrap_or(line);
            let old_num = old_cur.inspect(|n| {
                old_cur = Some(n.saturating_add(1));
            });
            let new_num = new_cur.inspect(|n| {
                new_cur = Some(n.saturating_add(1));
            });
            out.push(ParsedDiffLine {
                kind: DiffLineKind::Context,
                raw: line.to_string(),
                content: content.to_string(),
                old_line: old_num,
                new_line: new_num,
            });
        }
    }
    (out, truncated)
}

/// Derive a syntax lookup hint from an optional file path.
pub(super) fn syntax_hint_for_path(path: Option<&str>) -> Option<&str> {
    let raw = path?.trim();
    if raw.is_empty() {
        return None;
    }
    let basename = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    if let Some((_, ext)) = basename.rsplit_once('.') {
        if !ext.is_empty() && !basename.starts_with('.') {
            return Some(ext);
        }
        if basename.starts_with('.') && basename[1..].contains('.') && !ext.is_empty() {
            return Some(ext);
        }
        return None;
    }
    match basename {
        "Makefile" | "Dockerfile" | "Rakefile" | "Gemfile" => Some(basename),
        _ => None,
    }
}

/// Compute dual per-line syntax highlight tokens (separate old/new multiline
/// parser states per hunk so an unterminated literal on a deleted line cannot
/// corrupt the following added lines).
pub(super) fn highlight_parsed_lines(
    lines: &[ParsedDiffLine],
    options: &DiffRenderOptions<'_>,
    theme: &Theme,
) -> Vec<Vec<crate::highlight::HighlightToken>> {
    let mut out = vec![Vec::new(); lines.len()];
    if !options.syntax_highlight || theme.color_depth == ColorDepth::None {
        return out;
    }
    let hint = syntax_hint_for_path(options.file_path);
    if hint.is_none() {
        return out;
    }
    let mut old_hl = LineHighlighter::new(hint, theme);
    let mut new_hl = LineHighlighter::new(hint, theme);
    if old_hl.is_none() && new_hl.is_none() {
        return out;
    }

    for (index, line) in lines.iter().enumerate() {
        match line.kind {
            DiffLineKind::Hunk | DiffLineKind::Header => {
                old_hl = LineHighlighter::new(hint, theme);
                new_hl = LineHighlighter::new(hint, theme);
            }
            DiffLineKind::Context => {
                if let Some(hl) = old_hl.as_mut() {
                    let _ = hl.highlight_line(&line.content);
                }
                if let Some(hl) = new_hl.as_mut() {
                    out[index] = hl.highlight_line(&line.content);
                }
            }
            DiffLineKind::Del => {
                if let Some(hl) = old_hl.as_mut() {
                    out[index] = hl.highlight_line(&line.content);
                }
            }
            DiffLineKind::Add => {
                if let Some(hl) = new_hl.as_mut() {
                    out[index] = hl.highlight_line(&line.content);
                }
            }
        }
    }
    out
}

pub(super) fn should_use_split(layout: DiffLayout, width: usize) -> bool {
    match layout {
        DiffLayout::Auto => width >= SPLIT_AUTO_MIN_WIDTH,
        DiffLayout::Split => width >= SPLIT_FORCE_MIN_WIDTH,
        DiffLayout::Unified => false,
    }
}

/// Render unified diff text with legacy compact styling (no line-number gutters).
///
/// Input is sanitized first. Lines longer than `width` wrap with the diff
/// style preserved. At most [`MAX_DIFF_LINES`] input lines are rendered; a
/// dim [`DIFF_TRUNCATED_NOTICE`] line is appended when input is cut. Empty
/// input returns an empty vector.
pub fn render_unified_diff(diff: &str, theme: &Theme, width: usize) -> Vec<Line<'static>> {
    unified::render_unified_plain(diff, theme, width)
}

/// Render a diff between two file contents with legacy compact styling.
///
/// When `path` is provided, a dim header line with that path is prepended.
/// Identical inputs produce an empty vector. Empty old content renders as all
/// additions and empty new content as all deletions.
pub fn render_file_diff(
    old: &str,
    new: &str,
    path: Option<&str>,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    if old == new {
        return Vec::new();
    }
    let patch = diffy::create_patch(old, new).to_string();
    let mut out = Vec::new();
    if let Some(path) = path {
        out.extend(styled_wrapped(&single_line(path), theme.dim, width));
    }
    let body = strip_diffy_headers(&patch);
    out.extend(render_unified_diff(&body, theme, width));
    out
}

/// Render unified diff text using enhanced options (gutters, syntax, word diff,
/// and responsive split/unified layout).
pub fn render_unified_diff_with_options(
    diff: &str,
    theme: &Theme,
    width: usize,
    options: &DiffRenderOptions<'_>,
) -> Vec<Line<'static>> {
    if diff.is_empty() {
        return Vec::new();
    }
    let cleaned = sanitize_text(diff);
    let body = cleaned.trim_end_matches('\n');
    if body.is_empty() {
        return Vec::new();
    }
    let (parsed, truncated) = parse_diff_lines(body);
    let width = width.max(1);
    if should_use_split(options.layout, width)
        && let Some(lines) = split::render_split_enhanced(&parsed, truncated, theme, width, options)
    {
        return lines;
    }
    unified::render_unified_enhanced(&parsed, truncated, theme, width, options)
}

/// Render a diff between two file contents using enhanced options.
///
/// `options.file_path` overrides `path` for syntax highlighting when set; if
/// unset, `path` is used for both the dim header and syntax selection.
pub fn render_file_diff_with_options(
    old: &str,
    new: &str,
    path: Option<&str>,
    theme: &Theme,
    width: usize,
    options: &DiffRenderOptions<'_>,
) -> Vec<Line<'static>> {
    if old == new {
        return Vec::new();
    }
    let patch = diffy::create_patch(old, new).to_string();
    let mut out = Vec::new();
    if let Some(path) = path {
        out.extend(styled_wrapped(&single_line(path), theme.dim, width));
    }
    let body = strip_diffy_headers(&patch);
    let effective = DiffRenderOptions {
        file_path: options.file_path.or(path),
        ..*options
    };
    out.extend(render_unified_diff_with_options(
        &body, theme, width, &effective,
    ));
    out
}

fn strip_diffy_headers(patch: &str) -> String {
    let lines: Vec<&str> = patch.lines().collect();
    let skip = if lines.len() >= 2
        && lines.first().is_some_and(|line| line.starts_with("--- "))
        && lines.get(1).is_some_and(|line| line.starts_with("+++ "))
    {
        2
    } else {
        0
    };
    lines[skip..].join("\n")
}

/// Detect non-copyable diff chrome (line-number gutters and split dividers)
/// across a tool cell's rendered lines.
///
/// Returns `None` when no diff chrome is present so plain/non-diff cells avoid
/// any extra allocation and keep exact copy extraction behavior.
pub(crate) fn detect_diff_chrome(
    lines: &[Line<'static>],
    theme: &Theme,
) -> Option<Vec<Option<LineChrome>>> {
    let mut result: Vec<Option<LineChrome>> = Vec::with_capacity(lines.len());
    let mut found = false;
    let mut prev_unified = false;
    let mut prev_split = false;

    for line in lines {
        if let Some(split_chrome) = detect_split_chrome(line, theme, prev_split) {
            found = true;
            prev_split = true;
            prev_unified = false;
            result.push(Some(split_chrome));
            continue;
        }
        if let Some(unified_chrome) = detect_unified_chrome(line, theme, prev_unified) {
            found = true;
            prev_unified = true;
            prev_split = false;
            result.push(Some(unified_chrome));
            continue;
        }
        prev_unified = false;
        prev_split = false;
        result.push(None);
    }
    found.then_some(result)
}

fn is_gutter_style(style: Style, theme: &Theme) -> bool {
    if theme.color_depth == ColorDepth::None {
        style.add_modifier.contains(Modifier::DIM)
    } else {
        style.fg == theme.dim.fg || style.add_modifier.contains(Modifier::DIM)
    }
}

fn is_divider_style(style: Style, theme: &Theme) -> bool {
    if theme.color_depth == ColorDepth::None {
        style.add_modifier.contains(Modifier::DIM)
    } else {
        style.fg == theme.border.fg
            || style.fg == theme.dim.fg
            || style.add_modifier.contains(Modifier::DIM)
    }
}

/// Returns `Some(has_digit)` when `text` matches a line-number gutter ending in `" │ "`.
fn parse_gutter_span(text: &str) -> Option<bool> {
    let prefix = text.strip_suffix(" │ ")?;
    if prefix.is_empty() {
        return None;
    }
    let mut has_digit = false;
    for ch in prefix.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        } else if ch != ' ' {
            return None;
        }
    }
    Some(has_digit)
}

/// Skip leading tool-cell indent spans (`"  "`, up to 4 spaces) before a gutter.
fn skip_leading_indent(spans: &[Span<'_>]) -> (usize, usize) {
    let mut idx = 0usize;
    let mut char_offset = 0usize;
    while idx < spans.len() && char_offset < 4 {
        let content = spans[idx].content.as_ref();
        if !content.is_empty() && content.chars().all(|c| c == ' ') && content.len() <= 4 {
            char_offset += content.chars().count();
            idx += 1;
        } else {
            break;
        }
    }
    (idx, char_offset)
}

fn detect_unified_chrome(
    line: &Line<'_>,
    theme: &Theme,
    allow_blank_continuation: bool,
) -> Option<LineChrome> {
    let (idx, char_offset) = skip_leading_indent(&line.spans);
    let gutter = line.spans.get(idx)?;
    if !is_gutter_style(gutter.style, theme) {
        return None;
    }
    let has_digit = parse_gutter_span(gutter.content.as_ref())?;
    if !has_digit && !allow_blank_continuation {
        return None;
    }
    let content_start = char_offset + gutter.content.chars().count();
    Some(LineChrome::Unified { content_start })
}

fn detect_split_chrome(
    line: &Line<'_>,
    theme: &Theme,
    allow_blank_continuation: bool,
) -> Option<LineChrome> {
    let (start_idx, start_chars) = skip_leading_indent(&line.spans);
    let left_gutter = line.spans.get(start_idx)?;
    if !is_gutter_style(left_gutter.style, theme) {
        return None;
    }
    let left_has_digit = parse_gutter_span(left_gutter.content.as_ref())?;
    let left_start = start_chars + left_gutter.content.chars().count();

    let mut cursor = left_start;
    let mut left_blank = true;
    for idx in (start_idx + 1)..line.spans.len() {
        let span = &line.spans[idx];
        let text = span.content.as_ref();
        if text == " │ " && is_divider_style(span.style, theme) {
            let right_gutter = line.spans.get(idx + 1)?;
            if !is_gutter_style(right_gutter.style, theme) {
                return None;
            }
            let right_has_digit = parse_gutter_span(right_gutter.content.as_ref())?;
            if !left_has_digit && !right_has_digit && !allow_blank_continuation {
                return None;
            }
            let right_start = cursor + text.chars().count() + right_gutter.content.chars().count();
            let right_blank = line.spans[idx + 2..]
                .iter()
                .all(|s| s.content.chars().all(char::is_whitespace));
            return Some(LineChrome::Split {
                left_start,
                left_end: cursor,
                right_start,
                left_empty: !left_has_digit && left_blank,
                right_empty: !right_has_digit && right_blank,
            });
        }
        if !text.chars().all(char::is_whitespace) {
            left_blank = false;
        }
        cursor += text.chars().count();
    }
    None
}
