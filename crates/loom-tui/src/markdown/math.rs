//! Pure-Rust LaTeX scanner and 2D Unicode math renderer.
//!
//! Scans inline (`$...$`, `\(...\)`) and display (`$$...$$`, `\[...\]`) math
//! outside fenced code blocks, inline code spans, and Markdown links. Math
//! spans are masked with unique ASCII placeholders before `pulldown-cmark`
//! parses Markdown so `_`, `*`, and `|` inside formulas never trigger emphasis
//! or split table cells.

use std::collections::HashMap;

#[path = "math_symbols.rs"]
mod symbols;

use crate::width::display_width;
use symbols::{lookup_symbol, to_subscript, to_superscript};

/// Hard upper bound on any single scanned math span in bytes.
pub const MAX_MATH_SPAN_BYTES: usize = 4096;

/// Maximum recursive nesting depth when parsing LaTeX expressions.
const MAX_PARSE_DEPTH: usize = 16;

/// Maximum recursive nesting depth when rendering parsed LaTeX nodes.
const MAX_RENDER_DEPTH: usize = MAX_PARSE_DEPTH * 2;

/// Kind of delimited LaTeX math span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MathKind {
    Inline,
    Display,
}

/// One scanned math expression with its byte range in the source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MathSpan {
    pub(crate) kind: MathKind,
    /// Byte range covering the delimiters and inner content.
    pub(crate) start: usize,
    pub(crate) end: usize,
    /// Raw LaTeX inside the delimiters.
    pub(crate) latex: String,
}

/// Result of scanning a Markdown string for LaTeX math expressions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MathScan {
    pub(crate) spans: Vec<MathSpan>,
    /// Start byte offset of an unclosed display math opener (`$$` or `\[`)
    /// outside code spans/fences and links, used for streaming holdback.
    pub(crate) pending_display_start: Option<usize>,
}

/// Masked Markdown plus lookup table from placeholder token to math span.
#[derive(Debug, Clone)]
pub(crate) struct MaskedMarkdown {
    pub(crate) text: String,
    pub(crate) prefix: String,
    pub(crate) entries: HashMap<String, (MathKind, String)>,
}

/// Return the start byte offset of an unclosed display math opener (`$$` or
/// `\[`) outside code blocks, inline code, and links.
pub fn pending_display_start(source: &str) -> Option<usize> {
    scan_math(source).pending_display_start
}

fn is_escaped(bytes: &[u8], index: usize) -> bool {
    let mut backslashes = 0usize;
    let mut cursor = index;
    while cursor > 0 && bytes[cursor - 1] == b'\\' {
        backslashes += 1;
        cursor -= 1;
    }
    backslashes % 2 == 1
}

fn fence_open(line: &str) -> Option<(char, usize)> {
    let bytes = line.as_bytes();
    let spaces = bytes.iter().take_while(|b| **b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    let first = rest.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let run = rest.chars().take_while(|ch| *ch == first).count();
    if run < 3 {
        return None;
    }
    if first == '`' && rest[run..].contains('`') {
        return None;
    }
    Some((first, run))
}

fn fence_close(line: &str, ch: char, len: usize) -> bool {
    let bytes = line.as_bytes();
    let spaces = bytes.iter().take_while(|b| **b == b' ').count();
    if spaces > 3 {
        return false;
    }
    let rest = &line[spaces..];
    let run = rest.chars().take_while(|c| *c == ch).count();
    run >= len && rest[run..].trim().is_empty()
}

/// Find the end of an inline code span starting at `start` (which points at `` ` ``).
fn skip_inline_code(bytes: &[u8], start: usize) -> usize {
    let mut ticks = 0usize;
    while start + ticks < bytes.len() && bytes[start + ticks] == b'`' {
        ticks += 1;
    }
    let mut i = start + ticks;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut run = 0usize;
            while i + run < bytes.len() && bytes[i + run] == b'`' {
                run += 1;
            }
            if run == ticks {
                return i + run;
            }
            i += run;
        } else {
            i += 1;
        }
    }
    // Unclosed backtick run: consume only the opener so rest stays visible.
    start + ticks
}

/// If `bytes[start..]` starts a Markdown inline link `[text](url)`, return
/// the byte index right after `)` so math scanning skips link destinations.
fn skip_markdown_link_dest(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b']') || bytes.get(start + 1) != Some(&b'(') {
        return None;
    }
    let mut i = start + 2;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            b'\n' => return None,
            _ => i += 1,
        }
    }
    None
}

fn find_closing_delimiter(bytes: &[u8], from: usize, delim: &[u8]) -> Option<usize> {
    let limit = (from + MAX_MATH_SPAN_BYTES).min(bytes.len());
    let mut i = from;
    while i + delim.len() <= limit {
        if &bytes[i..i + delim.len()] == delim && !is_escaped(bytes, i) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_valid_single_dollar_open(bytes: &[u8], open: usize) -> bool {
    if open + 1 >= bytes.len() {
        return false;
    }
    // Trailing whitespace after opening `$` rejects prose like "$ 5".
    if bytes[open + 1].is_ascii_whitespace() {
        return false;
    }
    // Preceding digit or backslash rejects `10$foo$` and escaped `\$`.
    if open > 0 && bytes[open - 1].is_ascii_digit() {
        return false;
    }
    if is_escaped(bytes, open) {
        return false;
    }
    true
}

fn is_valid_single_dollar_span(bytes: &[u8], open: usize, close: usize) -> bool {
    if close <= open + 1 {
        return false;
    }
    // Leading whitespace before closing `$` rejects "$HOME and $PATH".
    if bytes[close - 1].is_ascii_whitespace() {
        return false;
    }
    // Closing `$` followed immediately by an ASCII alphanumeric rejects
    // shell variables (`$HOME/$PATH`) and prices (`$3/$15/1M`, `$10$20`).
    if let Some(next) = bytes.get(close + 1)
        && next.is_ascii_alphanumeric()
    {
        return false;
    }
    let inner = &bytes[open + 1..close];
    if inner.len() > MAX_MATH_SPAN_BYTES {
        return false;
    }
    // Single-dollar inline math does not cross newlines.
    if inner.contains(&b'\n') {
        return false;
    }
    // Reject pure numeric/currency fragments like `$1,000$` or `$100$`.
    if inner
        .iter()
        .all(|b| b.is_ascii_digit() || matches!(*b, b',' | b'.'))
    {
        return false;
    }
    true
}

/// Scan `source` for valid inline and display math spans.
pub(crate) fn scan_math(source: &str) -> MathScan {
    let bytes = source.as_bytes();
    let mut scan = MathScan::default();
    let mut i = 0usize;
    let mut at_line_start = true;
    let mut fence: Option<(char, usize)> = None;

    while i < bytes.len() {
        if at_line_start {
            let line_end = bytes[i..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(bytes.len(), |pos| i + pos);
            let line = &source[i..line_end];
            let line = line.strip_suffix('\r').unwrap_or(line);
            if let Some((ch, len)) = fence {
                if fence_close(line, ch, len) {
                    fence = None;
                }
                i = (line_end + 1).min(bytes.len());
                continue;
            }
            if let Some((ch, len)) = fence_open(line) {
                fence = Some((ch, len));
                i = (line_end + 1).min(bytes.len());
                continue;
            }
            at_line_start = false;
        }

        match bytes[i] {
            b'\n' => {
                at_line_start = true;
                i += 1;
            }
            b'`' => {
                i = skip_inline_code(bytes, i);
            }
            b']' if !is_escaped(bytes, i) => {
                if let Some(after) = skip_markdown_link_dest(bytes, i) {
                    i = after;
                } else {
                    i += 1;
                }
            }
            b'\\' if !is_escaped(bytes, i) => {
                if bytes.get(i + 1) == Some(&b'[') {
                    let content_start = i + 2;
                    if let Some(close) = find_closing_delimiter(bytes, content_start, b"\\]") {
                        let latex = source[content_start..close].to_string();
                        if !latex.trim().is_empty() {
                            scan.spans.push(MathSpan {
                                kind: MathKind::Display,
                                start: i,
                                end: close + 2,
                                latex,
                            });
                        }
                        i = close + 2;
                        continue;
                    } else if bytes.len() - content_start <= MAX_MATH_SPAN_BYTES {
                        scan.pending_display_start = Some(i);
                        break;
                    }
                    i += 2;
                } else if bytes.get(i + 1) == Some(&b'(') {
                    let content_start = i + 2;
                    if let Some(close) = find_closing_delimiter(bytes, content_start, b"\\)") {
                        let latex = source[content_start..close].to_string();
                        if !latex.trim().is_empty() {
                            scan.spans.push(MathSpan {
                                kind: MathKind::Inline,
                                start: i,
                                end: close + 2,
                                latex,
                            });
                        }
                        i = close + 2;
                        continue;
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'$' if !is_escaped(bytes, i) => {
                if bytes.get(i + 1) == Some(&b'$') {
                    let content_start = i + 2;
                    if let Some(close) = find_closing_delimiter(bytes, content_start, b"$$") {
                        let latex = source[content_start..close].to_string();
                        if !latex.trim().is_empty() {
                            scan.spans.push(MathSpan {
                                kind: MathKind::Display,
                                start: i,
                                end: close + 2,
                                latex,
                            });
                        }
                        i = close + 2;
                        continue;
                    } else if bytes.len() - content_start <= MAX_MATH_SPAN_BYTES {
                        scan.pending_display_start = Some(i);
                        break;
                    }
                    i += 2;
                } else if is_valid_single_dollar_open(bytes, i) {
                    let content_start = i + 1;
                    let limit = (content_start + MAX_MATH_SPAN_BYTES).min(bytes.len());
                    let mut close = None;
                    let mut j = content_start;
                    while j < limit {
                        if bytes[j] == b'\n' {
                            break;
                        }
                        if bytes[j] == b'$' && !is_escaped(bytes, j) {
                            // Do not treat `$$` as the closing delimiter of `$...$`.
                            if bytes.get(j + 1) == Some(&b'$') {
                                break;
                            }
                            close = Some(j);
                            break;
                        }
                        j += 1;
                    }
                    if let Some(end) = close
                        && is_valid_single_dollar_span(bytes, i, end)
                    {
                        let latex = source[content_start..end].to_string();
                        scan.spans.push(MathSpan {
                            kind: MathKind::Inline,
                            start: i,
                            end: end + 1,
                            latex,
                        });
                        i = end + 1;
                        continue;
                    }
                    i += 1;
                } else {
                    i += 1;
                }
            }
            _ => {
                // Advance one UTF-8 character safely.
                let ch_len = source[i..].chars().next().map_or(1, char::len_utf8);
                i += ch_len;
            }
        }
    }

    scan
}

fn unique_prefix(source: &str) -> String {
    let mut candidate = "ZLMTH".to_string();
    while source.contains(&candidate) {
        candidate.push('X');
    }
    candidate
}

/// Mask all valid math spans with unique ASCII placeholders so CommonMark
/// parsing preserves math verbatim without splitting on `_`, `*`, or `|`.
pub(crate) fn mask_math(source: &str) -> MaskedMarkdown {
    let scan = scan_math(source);
    if scan.spans.is_empty() {
        return MaskedMarkdown {
            text: source.to_string(),
            prefix: String::new(),
            entries: HashMap::new(),
        };
    }
    let prefix = unique_prefix(source);
    let mut out = String::with_capacity(source.len());
    let mut entries = HashMap::with_capacity(scan.spans.len());
    let mut cursor = 0usize;

    for (idx, span) in scan.spans.iter().enumerate() {
        out.push_str(&source[cursor..span.start]);
        let token = format!("{prefix}{idx}Q");
        out.push_str(&token);
        entries.insert(token, (span.kind, span.latex.clone()));
        cursor = span.end;
    }
    out.push_str(&source[cursor..]);
    MaskedMarkdown {
        text: out,
        prefix,
        entries,
    }
}

/// Split `text` into literal segments and math placeholders produced by [`mask_math`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TextPiece<'a> {
    Literal(&'a str),
    Math(MathKind, &'a str),
}

pub(crate) fn split_math_placeholders<'a>(
    text: &'a str,
    masked: &'a MaskedMarkdown,
) -> Vec<TextPiece<'a>> {
    if masked.entries.is_empty() || !text.contains(&masked.prefix) {
        return vec![TextPiece::Literal(text)];
    }
    let mut pieces = Vec::new();
    let mut cursor = 0usize;
    let prefix = masked.prefix.as_str();

    while let Some(rel) = text[cursor..].find(prefix) {
        let start = cursor + rel;
        let after_prefix = start + prefix.len();
        let digits_len = text[after_prefix..]
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let q_pos = after_prefix + digits_len;
        if digits_len > 0 && text.as_bytes().get(q_pos) == Some(&b'Q') {
            let token = &text[start..=q_pos];
            if let Some((kind, latex)) = masked.entries.get(token) {
                if start > cursor {
                    pieces.push(TextPiece::Literal(&text[cursor..start]));
                }
                pieces.push(TextPiece::Math(*kind, latex.as_str()));
                cursor = q_pos + 1;
                continue;
            }
        }
        pieces.push(TextPiece::Literal(&text[cursor..after_prefix]));
        cursor = after_prefix;
    }
    if cursor < text.len() {
        pieces.push(TextPiece::Literal(&text[cursor..]));
    }
    pieces
}

// ---------------------------------------------------------------------------
// LaTeX AST parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Node {
    Text(String),
    Sup(Vec<Node>),
    Sub(Vec<Node>),
    Frac(Vec<Node>, Vec<Node>),
    Sqrt(Vec<Node>),
    Group(Vec<Node>),
    Raw(String),
}

struct Parser<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            chars: input.chars().peekable(),
            depth: 0,
        }
    }

    fn parse_seq(&mut self, stop_on_brace: bool) -> Vec<Node> {
        if self.depth >= MAX_PARSE_DEPTH {
            let rest: String = self.chars.by_ref().collect();
            return vec![Node::Text(rest)];
        }
        let mut nodes = Vec::new();
        let mut buf = String::new();
        let flush = |buf: &mut String, nodes: &mut Vec<Node>| {
            if !buf.is_empty() {
                nodes.push(Node::Text(std::mem::take(buf)));
            }
        };

        while let Some(ch) = self.chars.peek().copied() {
            match ch {
                '}' if stop_on_brace => {
                    self.chars.next();
                    break;
                }
                '{' => {
                    flush(&mut buf, &mut nodes);
                    self.chars.next();
                    self.depth += 1;
                    let inner = self.parse_seq(true);
                    self.depth -= 1;
                    nodes.push(Node::Group(inner));
                }
                '^' => {
                    flush(&mut buf, &mut nodes);
                    self.chars.next();
                    let arg = self.parse_script_arg();
                    nodes.push(Node::Sup(arg));
                }
                '_' => {
                    flush(&mut buf, &mut nodes);
                    self.chars.next();
                    let arg = self.parse_script_arg();
                    nodes.push(Node::Sub(arg));
                }
                '\\' => {
                    flush(&mut buf, &mut nodes);
                    self.chars.next();
                    self.parse_command(&mut nodes);
                }
                _ => {
                    self.chars.next();
                    buf.push(ch);
                }
            }
        }
        flush(&mut buf, &mut nodes);
        nodes
    }

    fn skip_spaces(&mut self) {
        while self.chars.peek().is_some_and(|ch| ch.is_ascii_whitespace()) {
            self.chars.next();
        }
    }

    fn parse_braced_raw(&mut self) -> Option<String> {
        self.skip_spaces();
        if self.chars.peek() != Some(&'{') {
            return None;
        }
        self.chars.next();
        let mut out = String::new();
        let mut depth = 1usize;
        for ch in self.chars.by_ref() {
            match ch {
                '{' => {
                    depth += 1;
                    out.push(ch);
                }
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
        Some(out)
    }

    fn parse_script_arg(&mut self) -> Vec<Node> {
        self.skip_spaces();
        if self.depth >= MAX_PARSE_DEPTH {
            let rest: String = self.chars.by_ref().collect();
            return if rest.is_empty() {
                Vec::new()
            } else {
                vec![Node::Text(rest)]
            };
        }
        match self.chars.peek().copied() {
            Some('{') => {
                self.chars.next();
                self.depth += 1;
                let inner = self.parse_seq(true);
                self.depth -= 1;
                inner
            }
            Some('\\') => {
                self.chars.next();
                self.depth += 1;
                let mut nodes = Vec::new();
                self.parse_command(&mut nodes);
                self.depth -= 1;
                nodes
            }
            Some(ch) => {
                self.chars.next();
                vec![Node::Text(ch.to_string())]
            }
            None => Vec::new(),
        }
    }

    fn parse_group_arg(&mut self) -> Vec<Node> {
        self.skip_spaces();
        if self.chars.peek() == Some(&'{') {
            self.chars.next();
            self.depth += 1;
            let inner = self.parse_seq(true);
            self.depth -= 1;
            inner
        } else {
            self.parse_script_arg()
        }
    }

    fn parse_command(&mut self, out: &mut Vec<Node>) {
        if self.depth >= MAX_PARSE_DEPTH {
            let rest: String = self.chars.by_ref().collect();
            if !rest.is_empty() {
                out.push(Node::Text(format!("\\{rest}")));
            }
            return;
        }
        let Some(first) = self.chars.peek().copied() else {
            return;
        };
        if !first.is_ascii_alphabetic() {
            self.chars.next();
            let replacement = match first {
                '{' => "{",
                '}' => "}",
                '%' => "%",
                '$' => "$",
                '_' => "_",
                '&' => "&",
                '#' => "#",
                ',' | ';' | ':' | ' ' => " ",
                '!' => "",
                '\\' => "\n",
                other => {
                    let mut s = String::new();
                    s.push(other);
                    out.push(Node::Text(s));
                    return;
                }
            };
            if !replacement.is_empty() {
                out.push(Node::Text(replacement.to_string()));
            }
            return;
        }

        let mut name = String::new();
        while self.chars.peek().is_some_and(char::is_ascii_alphabetic) {
            name.push(self.chars.next().expect("peeked char"));
        }

        match name.as_str() {
            "frac" | "dfrac" | "tfrac" => {
                self.depth += 1;
                let num = self.parse_group_arg();
                let den = self.parse_group_arg();
                self.depth -= 1;
                out.push(Node::Frac(num, den));
            }
            "sqrt" => {
                // Skip optional root index like `\sqrt[3]{x}` gracefully.
                self.skip_spaces();
                let mut index_text = None;
                if self.chars.peek() == Some(&'[') {
                    self.chars.next();
                    let mut idx = String::new();
                    for c in self.chars.by_ref() {
                        if c == ']' {
                            break;
                        }
                        idx.push(c);
                    }
                    index_text = Some(idx);
                }
                self.depth += 1;
                let inner = self.parse_group_arg();
                self.depth -= 1;
                if let Some(idx) = index_text {
                    let sup = to_superscript(&idx).unwrap_or_else(|| format!("^({idx})"));
                    out.push(Node::Raw(sup));
                }
                out.push(Node::Sqrt(inner));
            }
            "text" | "mathrm" | "mathbf" | "mathit" | "mathsf" | "mathtt" | "mathcal"
            | "mathbb" | "operatorname" | "textbf" | "textit" => {
                if let Some(raw) = self.parse_braced_raw() {
                    out.push(Node::Raw(raw));
                }
            }
            "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl"
            | "Bigr" => {
                self.skip_spaces();
                if self.chars.peek() == Some(&'.') {
                    self.chars.next();
                }
            }
            "begin" | "end" => {
                // Unwrap common display environments cleanly.
                let _ = self.parse_braced_raw();
            }
            "quad" => out.push(Node::Text("  ".to_string())),
            "qquad" => out.push(Node::Text("    ".to_string())),
            _ => {
                if let Some(sym) = lookup_symbol(&name) {
                    out.push(Node::Text(sym.to_string()));
                } else {
                    out.push(Node::Text(format!("\\{name}")));
                }
            }
        }
    }
}

fn needs_parens(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.chars().count() <= 1 {
        return false;
    }
    if trimmed.starts_with('(') && trimmed.ends_with(')') {
        return false;
    }
    trimmed
        .chars()
        .any(|c| matches!(c, ' ' | '+' | '-' | '/' | '=' | '±' | '∓'))
}

fn sanitize_plain_math(latex: &str) -> String {
    let trimmed = latex.trim();
    let mut out = String::with_capacity(trimmed.len().min(MAX_MATH_SPAN_BYTES));
    for ch in trimmed.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn render_inline_nodes(nodes: &[Node], depth: usize) -> String {
    if depth >= MAX_RENDER_DEPTH {
        return String::new();
    }
    let mut out = String::new();
    for node in nodes {
        match node {
            Node::Text(text) | Node::Raw(text) => out.push_str(text),
            Node::Group(inner) => out.push_str(&render_inline_nodes(inner, depth + 1)),
            Node::Sup(inner) => {
                let rendered = render_inline_nodes(inner, depth + 1);
                if let Some(sup) = to_superscript(&rendered) {
                    out.push_str(&sup);
                } else if !rendered.is_empty() {
                    out.push_str("^(");
                    out.push_str(&rendered);
                    out.push(')');
                }
            }
            Node::Sub(inner) => {
                let rendered = render_inline_nodes(inner, depth + 1);
                if let Some(sub) = to_subscript(&rendered) {
                    out.push_str(&sub);
                } else if !rendered.is_empty() {
                    out.push_str("_(");
                    out.push_str(&rendered);
                    out.push(')');
                }
            }
            Node::Frac(num, den) => {
                let n = render_inline_nodes(num, depth + 1);
                let d = render_inline_nodes(den, depth + 1);
                if needs_parens(&n) {
                    out.push('(');
                    out.push_str(&n);
                    out.push(')');
                } else {
                    out.push_str(&n);
                }
                out.push('/');
                if needs_parens(&d) {
                    out.push('(');
                    out.push_str(&d);
                    out.push(')');
                } else {
                    out.push_str(&d);
                }
            }
            Node::Sqrt(inner) => {
                let s = render_inline_nodes(inner, depth + 1);
                out.push('√');
                if s.chars().count() == 1 {
                    out.push_str(&s);
                } else {
                    out.push('(');
                    out.push_str(&s);
                    out.push(')');
                }
            }
        }
    }
    out
}

/// 2D character box with a baseline row for horizontal formula alignment.
#[derive(Debug, Clone)]
struct MathBox {
    lines: Vec<String>,
    width: usize,
    baseline: usize,
}

impl MathBox {
    fn from_inline(text: String) -> Self {
        let width = display_width(&text);
        Self {
            lines: vec![text],
            width,
            baseline: 0,
        }
    }

    fn center_line(line: &str, target_width: usize) -> String {
        let lw = display_width(line);
        let pad = target_width.saturating_sub(lw);
        let left = pad / 2;
        let right = pad - left;
        format!("{}{}{}", " ".repeat(left), line, " ".repeat(right))
    }

    fn hcat(boxes: Vec<MathBox>) -> Self {
        if boxes.is_empty() {
            return Self::from_inline(String::new());
        }
        let max_above = boxes.iter().map(|b| b.baseline).max().unwrap_or(0);
        let max_below = boxes
            .iter()
            .map(|b| b.lines.len().saturating_sub(b.baseline + 1))
            .max()
            .unwrap_or(0);
        let total_height = max_above + 1 + max_below;
        let mut lines = vec![String::new(); total_height];
        let mut total_width = 0usize;

        for b in &boxes {
            let offset = max_above - b.baseline;
            for (row_idx, line) in lines.iter_mut().enumerate() {
                if row_idx >= offset && row_idx < offset + b.lines.len() {
                    let src = &b.lines[row_idx - offset];
                    let pad = b.width.saturating_sub(display_width(src));
                    line.push_str(src);
                    if pad > 0 {
                        line.push_str(&" ".repeat(pad));
                    }
                } else if b.width > 0 {
                    line.push_str(&" ".repeat(b.width));
                }
            }
            total_width += b.width;
        }

        Self {
            lines,
            width: total_width,
            baseline: max_above,
        }
    }
}

fn render_display_nodes(nodes: &[Node], max_width: usize, depth: usize) -> MathBox {
    if depth >= MAX_RENDER_DEPTH {
        return MathBox::from_inline(String::new());
    }
    let mut boxes = Vec::new();
    for node in nodes {
        match node {
            Node::Text(text) | Node::Raw(text) => {
                boxes.push(MathBox::from_inline(text.clone()));
            }
            Node::Group(inner) => {
                boxes.push(render_display_nodes(inner, max_width, depth + 1));
            }
            Node::Sup(_) | Node::Sub(_) | Node::Sqrt(_) => {
                boxes.push(MathBox::from_inline(render_inline_nodes(
                    std::slice::from_ref(node),
                    depth + 1,
                )));
            }
            Node::Frac(num, den) => {
                let nbox = render_display_nodes(num, max_width, depth + 1);
                let dbox = render_display_nodes(den, max_width, depth + 1);
                let bar_width = nbox.width.max(dbox.width).max(1);
                if bar_width <= max_width {
                    let mut lines = Vec::with_capacity(nbox.lines.len() + 1 + dbox.lines.len());
                    for line in &nbox.lines {
                        lines.push(MathBox::center_line(line, bar_width));
                    }
                    let baseline = lines.len();
                    lines.push("─".repeat(bar_width));
                    for line in &dbox.lines {
                        lines.push(MathBox::center_line(line, bar_width));
                    }
                    boxes.push(MathBox {
                        lines,
                        width: bar_width,
                        baseline,
                    });
                } else {
                    boxes.push(MathBox::from_inline(render_inline_nodes(
                        std::slice::from_ref(node),
                        depth + 1,
                    )));
                }
            }
        }
    }
    MathBox::hcat(boxes)
}

/// Render an inline LaTeX expression to a single-line Unicode string.
pub fn render_inline_math(latex: &str) -> String {
    if latex.len() > MAX_MATH_SPAN_BYTES {
        return sanitize_plain_math(latex);
    }
    let nodes = Parser::new(latex.trim()).parse_seq(false);
    render_inline_nodes(&nodes, 0).replace('\n', " ")
}

/// Render a display LaTeX expression into 2D Unicode lines fitting `width`.
///
/// Fractions render stacked with a horizontal rule bar when they fit within
/// `width`; wider expressions fall back to compact inline notation.
pub fn render_display_math(latex: &str, width: usize) -> Vec<String> {
    if latex.len() > MAX_MATH_SPAN_BYTES {
        let plain = sanitize_plain_math(latex);
        return if plain.is_empty() {
            Vec::new()
        } else {
            vec![plain]
        };
    }
    let width = width.max(1);
    let trimmed = latex.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for segment in trimmed.split("\\\\") {
        let seg = segment.replace('&', " ").trim().to_string();
        if seg.is_empty() {
            continue;
        }
        let nodes = Parser::new(&seg).parse_seq(false);
        let rendered = render_display_nodes(&nodes, width, 0);
        if rendered.width <= width {
            for line in rendered.lines {
                out.push(line.trim_end().to_string());
            }
        } else {
            out.push(render_inline_nodes(&nodes, 0).replace('\n', " "));
        }
    }
    out
}

#[cfg(test)]
#[path = "math_tests.rs"]
mod tests;
