//! Markdown rendering for assistant messages with incremental streaming cache.
//!
//! Rendering walks `pulldown-cmark` events and emits styled, width-wrapped
//! terminal lines directly, without intermediate HTML. Untrusted text is
//! sanitized before layout so escape sequences cannot reach the terminal.

mod blocks;
mod cache;
mod math;
mod mermaid;
mod transform;

pub use cache::{MarkdownCache, trim_partial_closing_fences};
pub use math::{
    MAX_MATH_SPAN_BYTES, pending_display_start, render_display_math, render_inline_math,
};
pub use mermaid::{BuiltinMermaidTransform, DEFAULT_MERMAID_WIDTH, MermaidRenderMode};
pub use transform::{MAX_MARKDOWN_TRANSFORM_BYTES, MarkdownTransform, MarkdownTransformPipeline};

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::highlight::StreamingCodeHighlighter;
use crate::theme::Theme;
use crate::width::{display_width, sanitize_text, wrap_line};

use blocks::{
    CodeBuf, QUOTE_MARKER, RULE_CHAR, TableRow, TableState, emit_code_block, emit_prefixed,
    emit_table, spans_width,
};

const LIST_INDENT: usize = 2;
const BULLET: &str = "• ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanKind {
    Normal,
    Html,
}

struct InlineBuf {
    lines: Vec<Vec<Span<'static>>>,
}

impl InlineBuf {
    fn new() -> Self {
        Self {
            lines: vec![Vec::new()],
        }
    }

    fn push_span(&mut self, span: Span<'static>) {
        if span.content.is_empty() {
            return;
        }
        self.lines
            .last_mut()
            .expect("inline buffer has a line")
            .push(span);
    }

    fn hard_break(&mut self) {
        self.lines.push(Vec::new());
    }

    fn line_width(&self) -> usize {
        self.lines.last().map_or(0, |line| spans_width(line))
    }
}

struct InlineStyles {
    bold: usize,
    italic: usize,
    strike: usize,
    link_depth: usize,
    links: Vec<LinkFrame>,
    images: Vec<usize>,
}

struct LinkFrame {
    url: String,
    start: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ItemState {
    indent_width: usize,
    bullet_width: usize,
    task: Option<bool>,
    content_started: bool,
}

impl ItemState {
    fn prefix_width(&self) -> usize {
        self.indent_width
            + self.bullet_width
            + match self.task {
                Some(true) => 4,
                Some(false) => 4,
                None => 0,
            }
    }
}

struct ListState {
    ordered: bool,
    next: u64,
    indent: usize,
    bullet: String,
    item: Option<ItemState>,
}

struct Renderer<'a> {
    width: usize,
    theme: &'a Theme,
    osc8_links: bool,
    out: Vec<Line<'static>>,
    inline: Option<InlineBuf>,
    styles: InlineStyles,
    quote_depth: usize,
    lists: Vec<ListState>,
    heading: bool,
    code: Option<CodeBuf>,
    code_highlighters: Option<&'a mut Vec<StreamingCodeHighlighter>>,
    code_block_index: usize,
    table: Option<TableState>,
    table_header: bool,
}

impl<'a> Renderer<'a> {
    fn new(
        width: usize,
        theme: &'a Theme,
        osc8_links: bool,
        code_highlighters: Option<&'a mut Vec<StreamingCodeHighlighter>>,
    ) -> Self {
        Self {
            width,
            theme,
            osc8_links,
            out: Vec::new(),
            inline: None,
            styles: InlineStyles {
                bold: 0,
                italic: 0,
                strike: 0,
                link_depth: 0,
                links: Vec::new(),
                images: Vec::new(),
            },
            quote_depth: 0,
            lists: Vec::new(),
            heading: false,
            code: None,
            code_highlighters,
            code_block_index: 0,
            table: None,
            table_header: false,
        }
    }

    fn ensure_inline(&mut self) {
        if self.inline.is_none() {
            self.inline = Some(InlineBuf::new());
        }
    }

    fn base_style(&self) -> Style {
        if self.heading || self.table_header {
            self.theme.accent
        } else if self.quote_depth > 0 {
            self.theme.dim
        } else {
            self.theme.base
        }
    }

    fn span_style(&self, kind: SpanKind) -> Style {
        let mut style = match kind {
            SpanKind::Html => self.theme.dim,
            SpanKind::Normal if self.styles.link_depth > 0 => self.theme.link,
            SpanKind::Normal => self.base_style(),
        };
        if self.styles.bold > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.styles.italic > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if self.styles.strike > 0 {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        style
    }

    fn push_text(&mut self, text: &str, kind: SpanKind) {
        self.ensure_inline();
        let cleaned = sanitize_text(text);
        let style = self.span_style(kind);
        let buf = self.inline.as_mut().expect("inline buffer started");
        let mut first = true;
        for part in cleaned.split('\n') {
            if !first {
                buf.hard_break();
            }
            first = false;
            if !part.is_empty() {
                buf.push_span(Span::styled(part.to_string(), style));
            }
        }
    }

    fn maybe_sep(&mut self) {
        if self.quote_depth > 0 || !self.lists.is_empty() || self.table.is_some() {
            return;
        }
        let last_blank = self
            .out
            .last()
            .is_none_or(|line| spans_width(&line.spans) == 0);
        if !self.out.is_empty() && !last_blank {
            self.out.push(Line::default());
        }
    }

    fn prefix_parts(&mut self) -> (String, String) {
        let quote = QUOTE_MARKER.repeat(self.quote_depth);
        let Some(list) = self.lists.last_mut() else {
            return (quote.clone(), quote);
        };
        let Some(item) = list.item.as_mut() else {
            return (quote.clone(), quote);
        };
        let width = item.prefix_width();
        let spaces = " ".repeat(width);
        let first_item = if item.content_started {
            spaces.clone()
        } else {
            item.content_started = true;
            let task = match item.task {
                Some(true) => "[x] ",
                Some(false) => "[ ] ",
                None => "",
            };
            format!("{}{}{}", " ".repeat(item.indent_width), list.bullet, task)
        };
        (format!("{quote}{first_item}"), format!("{quote}{spaces}"))
    }

    fn emit_pending_item_prefix(&mut self) {
        let has_pending = self
            .lists
            .last()
            .and_then(|list| list.item)
            .is_some_and(|item| !item.content_started);
        if !has_pending {
            return;
        }
        let (first, _) = self.prefix_parts();
        let line = Line::from(Span::styled(first, self.theme.dim)).style(self.theme.dim);
        let rows = wrap_line(line, self.width);
        self.out.extend(rows);
    }

    fn emit_display_math(&mut self, latex: &str) {
        if self.table.is_some() {
            let rendered = math::render_inline_math(latex);
            self.push_text(&rendered, SpanKind::Normal);
            return;
        }
        let has_inline_content = self
            .inline
            .as_ref()
            .is_some_and(|buf| buf.lines.iter().any(|line| !line.is_empty()));
        if has_inline_content {
            self.flush_inline();
        } else {
            self.inline = None;
        }
        self.maybe_sep();
        let quote = QUOTE_MARKER.repeat(self.quote_depth);
        let quote_width = display_width(&quote);
        let avail = self.width.saturating_sub(quote_width).max(1);
        let math_lines = math::render_display_math(latex, avail);
        let style = self.span_style(SpanKind::Normal);
        for math_line in math_lines {
            let spans = vec![Span::styled(math_line, style)];
            let rows = emit_prefixed(spans, &quote, &quote, self.theme.dim, self.width);
            self.out.extend(rows);
        }
    }

    fn flush_inline(&mut self) {
        let Some(mut buf) = self.inline.take() else {
            return;
        };
        while buf.lines.len() > 1 && buf.lines.last().is_some_and(|line| line.is_empty()) {
            buf.lines.pop();
        }
        let (first, cont) = self.prefix_parts();
        let prefix_style = self.theme.dim;
        for (index, mut spans) in buf.lines.into_iter().enumerate() {
            let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
            if mermaid::is_fallback_notice(&joined) {
                for span in &mut spans {
                    span.style = self.theme.dim;
                }
            }
            let fp = if index == 0 {
                first.as_str()
            } else {
                cont.as_str()
            };
            let rows = emit_prefixed(spans, fp, &cont, prefix_style, self.width);
            self.out.extend(rows);
        }
    }

    fn start_link(&mut self, url: &str) {
        self.ensure_inline();
        let start = self
            .inline
            .as_ref()
            .and_then(|buf| buf.lines.last())
            .map_or(0, Vec::len);
        let url = sanitize_text(url).replace('\n', " ");
        self.styles.links.push(LinkFrame { url, start });
        self.styles.link_depth += 1;
    }

    fn end_link(&mut self) {
        self.styles.link_depth = self.styles.link_depth.saturating_sub(1);
        let Some(frame) = self.styles.links.pop() else {
            return;
        };
        if frame.url.is_empty() {
            return;
        }
        let Some(buf) = self.inline.as_mut() else {
            return;
        };
        let line = buf.lines.last().cloned().unwrap_or_default();
        let link_text: String = line
            .iter()
            .skip(frame.start.min(line.len()))
            .map(|span| span.content.as_ref())
            .collect();
        if self.osc8_links {
            if let Some(line) = buf.lines.last_mut()
                && frame.start < line.len()
            {
                let drained: Vec<Span<'static>> = line.drain(frame.start..).collect();
                let label: String = drained.iter().map(|s| s.content.as_ref()).collect();
                let style = drained.first().map_or(self.theme.link, |span| span.style);
                let visible = if label.is_empty() {
                    frame.url.as_str()
                } else {
                    label.as_str()
                };
                let wrapped = crate::term::format_osc8_hyperlink(&frame.url, visible, true);
                line.push(Span::styled(wrapped, style));
            }
            return;
        }
        if link_text == frame.url {
            return;
        }
        let used = buf.line_width();
        let suffix = if link_text.is_empty() {
            format!("({})", frame.url)
        } else {
            format!(" ({})", frame.url)
        };
        let style = self.theme.dim;
        if used + display_width(&suffix) <= self.width.max(1) {
            buf.push_span(Span::styled(suffix, style));
        } else {
            if used > 0 {
                buf.hard_break();
            }
            buf.push_span(Span::styled(format!("({})", frame.url), style));
        }
    }

    fn start_image(&mut self) {
        self.ensure_inline();
        let start = self
            .inline
            .as_ref()
            .and_then(|buf| buf.lines.last())
            .map_or(0, Vec::len);
        self.styles.images.push(start);
    }

    fn end_image(&mut self) {
        let Some(start) = self.styles.images.pop() else {
            return;
        };
        let Some(buf) = self.inline.as_mut() else {
            return;
        };
        let Some(line) = buf.lines.last_mut() else {
            return;
        };
        let start = start.min(line.len());
        let alt: String = line
            .drain(start..)
            .map(|span| span.content.into_owned())
            .collect();
        let label = if alt.is_empty() {
            "[image]".to_string()
        } else {
            format!("[image: {alt}]")
        };
        let mut style = self.theme.dim;
        if self.styles.bold > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.styles.italic > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        buf.push_span(Span::styled(label, style));
    }

    fn push_code(&mut self, code: &str) {
        let cleaned = sanitize_text(code);
        let mut style = self.theme.code_inline;
        if self.styles.bold > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.styles.italic > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if self.styles.strike > 0 {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        self.ensure_inline();
        let buf = self.inline.as_mut().expect("inline buffer started");
        let mut first = true;
        for part in cleaned.split('\n') {
            if !first {
                buf.hard_break();
            }
            first = false;
            buf.push_span(Span::styled(part.to_string(), style));
        }
    }

    fn end_cell(&mut self) {
        let Some(buf) = self.inline.take() else {
            return;
        };
        let mut spans = Vec::new();
        for (index, line) in buf.lines.into_iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw(" "));
            }
            spans.extend(line);
        }
        if let Some(table) = self.table.as_mut() {
            table.current_row.push(spans);
        }
    }

    fn handle_start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                self.maybe_sep();
                self.ensure_inline();
            }
            Tag::Heading { .. } => {
                self.flush_inline();
                self.maybe_sep();
                self.heading = true;
                self.ensure_inline();
            }
            Tag::BlockQuote(_) => {
                self.flush_inline();
                if self.quote_depth == 0 {
                    self.maybe_sep();
                }
                self.quote_depth += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline();
                self.emit_pending_item_prefix();
                let language = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split(|ch: char| ch.is_whitespace() || ch == ',')
                        .next()
                        .filter(|token| !token.is_empty())
                        .map(str::to_string),
                    CodeBlockKind::Indented => None,
                };
                self.code = Some(CodeBuf {
                    language,
                    text: String::new(),
                });
            }
            Tag::HtmlBlock => {
                self.flush_inline();
                self.maybe_sep();
                self.ensure_inline();
            }
            Tag::List(start) => {
                self.flush_inline();
                if self.lists.is_empty() {
                    self.maybe_sep();
                } else {
                    self.emit_pending_item_prefix();
                }
                let indent = self
                    .lists
                    .last()
                    .map_or(0, |list| list.indent + LIST_INDENT);
                let ordered = start.is_some();
                self.lists.push(ListState {
                    ordered,
                    next: start.unwrap_or(1),
                    indent,
                    bullet: String::new(),
                    item: None,
                });
            }
            Tag::Item => {
                self.flush_inline();
                if let Some(list) = self.lists.last_mut() {
                    let bullet = if list.ordered {
                        let number = list.next;
                        list.next += 1;
                        format!("{number}. ")
                    } else {
                        BULLET.to_string()
                    };
                    list.bullet = bullet.clone();
                    list.item = Some(ItemState {
                        indent_width: list.indent,
                        bullet_width: display_width(&bullet),
                        task: None,
                        content_started: false,
                    });
                }
            }
            Tag::Table(alignments) => {
                self.flush_inline();
                let columns = alignments.len();
                self.table = Some(TableState {
                    rows: Vec::new(),
                    current_row: Vec::new(),
                    in_head: false,
                    columns,
                    alignments,
                });
            }
            Tag::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.in_head = true;
                    table.current_row = Vec::new();
                }
                self.table_header = true;
            }
            Tag::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.current_row = Vec::new();
                }
            }
            Tag::TableCell => {
                self.inline = Some(InlineBuf::new());
            }
            Tag::Emphasis => {
                self.ensure_inline();
                self.styles.italic += 1;
            }
            Tag::Strong => {
                self.ensure_inline();
                self.styles.bold += 1;
            }
            Tag::Strikethrough => {
                self.ensure_inline();
                self.styles.strike += 1;
            }
            Tag::Link { dest_url, .. } => self.start_link(&dest_url),
            Tag::Image { .. } => self.start_image(),
            _ => {
                self.ensure_inline();
            }
        }
    }

    fn handle_end(&mut self, end: TagEnd) {
        match end {
            TagEnd::Paragraph => self.flush_inline(),
            TagEnd::Heading(_) => {
                self.flush_inline();
                self.heading = false;
            }
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                self.quote_depth = self.quote_depth.saturating_sub(1);
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    self.maybe_sep();
                    let streaming =
                        if code.language.as_deref() == Some(mermaid::MERMAID_DIAGRAM_LANG) {
                            None
                        } else if let Some(slots) = self.code_highlighters.as_deref_mut() {
                            let idx = self.code_block_index;
                            self.code_block_index += 1;
                            while slots.len() <= idx {
                                slots.push(StreamingCodeHighlighter::new());
                            }
                            Some(&mut slots[idx])
                        } else {
                            None
                        };
                    emit_code_block(
                        &mut self.out,
                        &code,
                        self.quote_depth,
                        self.width,
                        self.theme,
                        streaming,
                    );
                }
            }
            TagEnd::HtmlBlock => self.flush_inline(),
            TagEnd::List(_) => {
                self.flush_inline();
                self.lists.pop();
            }
            TagEnd::Item => {
                self.flush_inline();
                self.emit_pending_item_prefix();
                if let Some(list) = self.lists.last_mut() {
                    list.item = None;
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take()
                    && !table.rows.is_empty()
                {
                    self.maybe_sep();
                    emit_table(&mut self.out, &table, self.width, self.theme);
                }
                self.table_header = false;
            }
            TagEnd::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    if !table.current_row.is_empty() {
                        let cells = std::mem::take(&mut table.current_row);
                        table.rows.push(TableRow {
                            header: true,
                            cells,
                        });
                    }
                    table.in_head = false;
                }
                self.table_header = false;
            }
            TagEnd::TableRow => {
                if let Some(table) = self.table.as_mut()
                    && !table.current_row.is_empty()
                {
                    let cells = std::mem::take(&mut table.current_row);
                    let header = table.in_head;
                    table.rows.push(TableRow { header, cells });
                }
            }
            TagEnd::TableCell => self.end_cell(),
            TagEnd::Emphasis => self.styles.italic = self.styles.italic.saturating_sub(1),
            TagEnd::Strong => self.styles.bold = self.styles.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.styles.strike = self.styles.strike.saturating_sub(1),
            TagEnd::Link => self.end_link(),
            TagEnd::Image => self.end_image(),
            _ => {}
        }
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.flush_inline();
        if let Some(slots) = self.code_highlighters {
            slots.truncate(self.code_block_index);
        }
        self.out
    }
}

/// Render Markdown to styled terminal lines fitting `width` cells.
///
/// Empty or whitespace-only input returns an empty vector. Top-level blocks
/// are separated by one blank line. Rendering never panics on malformed or
/// unclosed Markdown and sanitizes all text before layout.
pub fn render_markdown(markdown: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    render_markdown_with_osc8(markdown, width, theme, false)
}

/// Render Markdown to styled terminal lines, optionally wrapping link text in
/// OSC 8 hyperlinks when the target terminal profile supports them.
///
/// Use `osc8_links = false` (the default of [`render_markdown`]) when drawing
/// into a `ratatui::Buffer`, which measures escape bytes as visible columns.
pub fn render_markdown_with_osc8(
    markdown: &str,
    width: usize,
    theme: &Theme,
    osc8_links: bool,
) -> Vec<Line<'static>> {
    render_markdown_with_code_cache(markdown, width, theme, osc8_links, None)
}

pub(super) fn render_markdown_with_code_cache(
    markdown: &str,
    width: usize,
    theme: &Theme,
    osc8_links: bool,
    code_highlighters: Option<&mut Vec<StreamingCodeHighlighter>>,
) -> Vec<Line<'static>> {
    if markdown.trim().is_empty() {
        if let Some(slots) = code_highlighters {
            slots.clear();
        }
        return Vec::new();
    }
    // Sanitize once so escape sequences that the parser splits across text
    // events (for example around `[`) are still removed as a whole.
    let cleaned = sanitize_text(markdown);
    if cleaned.trim().is_empty() {
        if let Some(slots) = code_highlighters {
            slots.clear();
        }
        return Vec::new();
    }
    let masked = math::mask_math(&cleaned);
    let mut renderer = Renderer::new(width, theme, osc8_links, code_highlighters);
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES;
    for event in Parser::new_ext(&masked.text, options) {
        match event {
            Event::Start(tag) => renderer.handle_start(tag),
            Event::End(end) => renderer.handle_end(end),
            Event::Text(text) => {
                if let Some(code) = renderer.code.as_mut() {
                    code.text.push_str(&text);
                } else {
                    for piece in math::split_math_placeholders(&text, &masked) {
                        match piece {
                            math::TextPiece::Literal(lit) => {
                                renderer.push_text(lit, SpanKind::Normal);
                            }
                            math::TextPiece::Math(math::MathKind::Inline, latex) => {
                                let rendered = math::render_inline_math(latex);
                                renderer.push_text(&rendered, SpanKind::Normal);
                            }
                            math::TextPiece::Math(math::MathKind::Display, latex) => {
                                renderer.emit_display_math(latex);
                            }
                        }
                    }
                }
            }
            Event::Code(code) => renderer.push_code(&code),
            Event::InlineMath(text) => {
                let rendered = math::render_inline_math(&text);
                renderer.push_text(&rendered, SpanKind::Normal);
            }
            Event::DisplayMath(text) => {
                renderer.emit_display_math(&text);
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                renderer.push_text(&html, SpanKind::Html);
            }
            Event::SoftBreak => renderer.push_text(" ", SpanKind::Normal),
            Event::HardBreak => {
                renderer.ensure_inline();
                if let Some(buf) = renderer.inline.as_mut() {
                    buf.hard_break();
                }
            }
            Event::Rule => {
                renderer.flush_inline();
                renderer.maybe_sep();
                let width = width.max(1);
                let line =
                    Line::from(Span::styled(RULE_CHAR.repeat(width), theme.dim)).style(theme.dim);
                renderer.out.push(line);
            }
            Event::TaskListMarker(checked) => {
                if let Some(item) = renderer
                    .lists
                    .last_mut()
                    .and_then(|list| list.item.as_mut())
                {
                    item.task = Some(checked);
                }
            }
            Event::FootnoteReference(label) => {
                renderer.push_text(&format!("[^{label}]"), SpanKind::Html);
            }
        }
    }
    renderer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_osc8_long_link_wraps_url_instead_of_dropping() {
        let theme = Theme::dark();
        let md = "See [docs](https://example.com/very/long/path/to/documentation).";
        let lines = render_markdown_with_osc8(md, 24, &theme, false);
        let joined: String = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(
            joined.contains("https://example.com/"),
            "URL was dropped: {joined:?}"
        );
        assert!(
            joined.contains("documentation)"),
            "URL tail was dropped: {joined:?}"
        );
    }

    #[test]
    fn footnotes_are_enabled_and_render_reference_marker() {
        let theme = Theme::dark();
        let md = "Claim[^1].\n\n[^1]: supporting detail";
        let lines = render_markdown(md, 40, &theme);
        let joined: String = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(
            joined.contains("[^1]"),
            "expected footnote reference marker in {joined:?}"
        );
        assert!(
            joined.contains("supporting detail"),
            "expected footnote definition text in {joined:?}"
        );
    }

    #[test]
    fn renders_inline_and_display_math_and_preserves_shell_vars() {
        let theme = Theme::dark();
        let md = "Use $HOME and $100, math $a_1 + b^2$ and $$\\frac{x+1}{y}$$.";
        let lines = render_markdown(md, 40, &theme);
        let text: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("$HOME"), "{text}");
        assert!(text.contains("$100"), "{text}");
        assert!(text.contains("a₁ + b²"), "{text}");
        assert!(text.contains("───"), "{text}");
    }

    #[test]
    fn renders_mermaid_diagram_and_dims_fallback_notice() {
        let theme = Theme::dark();
        let pipeline = MarkdownTransformPipeline::new().with_mermaid(MermaidRenderMode::On);

        let md = "```mermaid\nflowchart TD\n  A[Start] --> B[End]\n```";
        let transformed = pipeline.apply(md);
        let lines = render_markdown(&transformed, 40, &theme);
        let text: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("Start") && text.contains("▼") && text.contains("End"),
            "{text}"
        );

        let pie = "```mermaid\npie\n  \"A\" : 1\n```";
        let pie_tx = pipeline.apply(pie);
        let pie_lines = render_markdown(&pie_tx, 40, &theme);
        let notice = &pie_lines[0];
        assert!(
            notice.spans.iter().all(|s| s.style.fg == theme.dim.fg),
            "expected dim fallback notice, got {:?}",
            notice
        );
    }
}
