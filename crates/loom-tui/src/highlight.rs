//! Syntax highlighting for fenced and indented code blocks.
//!
//! Syntect's default syntax and theme sets are large and slow to build, so
//! they load lazily on the first highlight call through `OnceLock`. Rendering
//! stays deterministic and offline; unknown languages fall back to plain text.

use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, HighlightIterator, HighlightState, Highlighter, ThemeSet};
use syntect::parsing::{ParseState, SyntaxReference, SyntaxSet};

use crate::term::ColorDepth;
use crate::theme::{Theme, adapt_color};
use crate::width::sanitize_text;

/// Maximum input bytes accepted for syntax highlighting before falling back to
/// plain styled lines. Keeps pathological payloads from stalling the UI.
const MAX_CODE_BYTES: usize = 512 * 1024;
/// Maximum line count accepted for syntax highlighting.
const MAX_CODE_LINES: usize = 10_000;
/// Maximum bytes in a single line accepted for syntax highlighting.
const MAX_LINE_BYTES: usize = 4096;

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static THEME_SET: OnceLock<ThemeSet> = OnceLock::new();

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn theme_set() -> &'static ThemeSet {
    THEME_SET.get_or_init(ThemeSet::load_defaults)
}

const DARK_SYNTECT_THEMES: [&str; 3] = [
    "base16-ocean.dark",
    "base16-eighties.dark",
    "base16-mocha.dark",
];
const LIGHT_SYNTECT_THEMES: [&str; 2] = ["base16-ocean.light", "InspiredGitHub"];

fn pick_syntect_theme<'a>(
    themes: &'a ThemeSet,
    theme: &Theme,
) -> Option<&'a syntect::highlighting::Theme> {
    let candidates: &[&str] = if theme.is_light() {
        &LIGHT_SYNTECT_THEMES
    } else {
        &DARK_SYNTECT_THEMES
    };
    candidates.iter().find_map(|name| themes.themes.get(*name))
}

fn find_syntax<'a>(syntaxes: &'a SyntaxSet, language: Option<&str>) -> &'a SyntaxReference {
    if let Some(raw) = language {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let lower = trimmed.to_ascii_lowercase();
            if let Some(syntax) = syntaxes
                .find_syntax_by_token(trimmed)
                .or_else(|| syntaxes.find_syntax_by_token(&lower))
                .or_else(|| syntaxes.find_syntax_by_extension(&lower))
                .or_else(|| {
                    lower
                        .strip_prefix('.')
                        .and_then(|ext| syntaxes.find_syntax_by_extension(ext))
                })
            {
                return syntax;
            }
        }
    }
    syntaxes.find_syntax_plain_text()
}

/// Convert a syntect highlight style onto the theme's code block surface.
///
/// The theme owns the background so code blocks keep the palette surface;
/// syntect contributes the foreground color and font style.
fn merge_style(source: syntect::highlighting::Style, theme: &Theme) -> Style {
    let color = source.foreground;
    let mut style = theme.code_block;
    if theme.color_depth != ColorDepth::None {
        style.fg = Some(adapt_color(
            Color::Rgb(color.r, color.g, color.b),
            theme.color_depth,
        ));
    }
    if source.font_style.contains(FontStyle::BOLD) {
        style = style.add_modifier(Modifier::BOLD);
    }
    if source.font_style.contains(FontStyle::ITALIC) {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if source.font_style.contains(FontStyle::UNDERLINE) {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    style
}

fn plain_line(text: &str, theme: &Theme) -> Line<'static> {
    Line::from(vec![Span::styled(text.to_string(), theme.code_block)]).style(theme.code_block)
}

fn plain_lines(cleaned: &str, theme: &Theme) -> Vec<Line<'static>> {
    cleaned
        .split('\n')
        .map(|line| plain_line(line, theme))
        .collect()
}

fn needs_plain_fallback(raw_len: usize, cleaned: &str, lines: &[&str]) -> bool {
    raw_len > MAX_CODE_BYTES
        || cleaned.len() > MAX_CODE_BYTES
        || lines.len() > MAX_CODE_LINES
        || lines.iter().any(|line| line.len() > MAX_LINE_BYTES)
}

fn push_span(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        return;
    }
    spans.push(Span::styled(text.to_string(), style));
}

/// One syntax-highlighted text fragment within a single source line.
#[derive(Debug, Clone)]
pub(crate) struct HighlightToken {
    pub(crate) text: String,
    pub(crate) fg: Option<Color>,
    pub(crate) modifiers: Modifier,
}

/// Stateful per-line syntax highlighter preserving multiline context across lines.
pub(crate) struct LineHighlighter {
    syntaxes: &'static SyntaxSet,
    highlighter: HighlightLines<'static>,
    color_depth: ColorDepth,
}

impl LineHighlighter {
    /// Create a highlighter for `language`, returning `None` when the language
    /// is missing/unknown (plain text) or color output is disabled.
    pub(crate) fn new(language: Option<&str>, theme: &Theme) -> Option<Self> {
        if theme.color_depth == ColorDepth::None {
            return None;
        }
        let syntaxes = syntax_set();
        let syntax = find_syntax(syntaxes, language);
        if syntax.name == "Plain Text" {
            return None;
        }
        let themes = theme_set();
        let background = pick_syntect_theme(themes, theme)?;
        Some(Self {
            syntaxes,
            highlighter: HighlightLines::new(syntax, background),
            color_depth: theme.color_depth,
        })
    }

    /// Highlight one line (without trailing newline), advancing multiline state.
    pub(crate) fn highlight_line(&mut self, line: &str) -> Vec<HighlightToken> {
        if line.is_empty() {
            let _ = self.highlighter.highlight_line("\n", self.syntaxes);
            return Vec::new();
        }
        if line.len() > MAX_LINE_BYTES {
            return vec![HighlightToken {
                text: line.to_string(),
                fg: None,
                modifiers: Modifier::empty(),
            }];
        }
        let source = format!("{line}\n");
        let Ok(ranges) = self.highlighter.highlight_line(&source, self.syntaxes) else {
            return vec![HighlightToken {
                text: line.to_string(),
                fg: None,
                modifiers: Modifier::empty(),
            }];
        };
        let mut out: Vec<HighlightToken> = Vec::new();
        for (style, text) in ranges {
            let text = text.trim_end_matches('\n');
            if text.is_empty() {
                continue;
            }
            let c = style.foreground;
            let fg = Some(adapt_color(Color::Rgb(c.r, c.g, c.b), self.color_depth));
            let mut modifiers = Modifier::empty();
            if style.font_style.contains(FontStyle::BOLD) {
                modifiers |= Modifier::BOLD;
            }
            if style.font_style.contains(FontStyle::ITALIC) {
                modifiers |= Modifier::ITALIC;
            }
            if style.font_style.contains(FontStyle::UNDERLINE) {
                modifiers |= Modifier::UNDERLINED;
            }
            if let Some(last) = out.last_mut()
                && last.fg == fg
                && last.modifiers == modifiers
            {
                last.text.push_str(text);
            } else {
                out.push(HighlightToken {
                    text: text.to_string(),
                    fg,
                    modifiers,
                });
            }
        }
        out
    }
}

/// Key invalidating cached incremental syntax highlighting state whenever
/// language, theme polarity, color depth, or code-block surface style changes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HighlightKey {
    language: Option<String>,
    is_light: bool,
    color_depth: ColorDepth,
    code_block_style: Style,
}

impl HighlightKey {
    fn new(language: Option<&str>, theme: &Theme) -> Self {
        Self {
            language: language.map(str::to_string),
            is_light: theme.is_light(),
            color_depth: theme.color_depth,
            code_block_style: theme.code_block,
        }
    }
}

/// Persisted syntect parser and highlighter state after all committed
/// `\n`-terminated lines. Stored as `(ParseState, HighlightState)` directly
/// because `HighlightLines` is not `Clone`, allowing a trailing incomplete line
/// to be highlighted against a cloned checkpoint without mutating committed
/// state.
struct IncrementalSyntect {
    syntaxes: &'static SyntaxSet,
    theme_ref: &'static syntect::highlighting::Theme,
    parse_state: ParseState,
    highlight_state: HighlightState,
}

impl IncrementalSyntect {
    fn new(language: Option<&str>, theme: &Theme) -> Option<Self> {
        let syntaxes = syntax_set();
        let syntax = find_syntax(syntaxes, language);
        let themes = theme_set();
        let theme_ref = pick_syntect_theme(themes, theme)?;
        Some(Self {
            syntaxes,
            theme_ref,
            parse_state: ParseState::new(syntax),
            highlight_state: HighlightState::new(&Highlighter::new(theme_ref), Default::default()),
        })
    }

    fn highlight_with_state(
        syntaxes: &'static SyntaxSet,
        theme_ref: &'static syntect::highlighting::Theme,
        parse_state: &mut ParseState,
        highlight_state: &mut HighlightState,
        line: &str,
        theme: &Theme,
    ) -> Line<'static> {
        let source = format!("{line}\n");
        let highlighter = Highlighter::new(theme_ref);
        let Ok(ops) = parse_state.parse_line(&source, syntaxes) else {
            return plain_line(line, theme);
        };
        let mut spans: Vec<Span<'static>> = Vec::new();
        for (style, text) in
            HighlightIterator::new(highlight_state, &ops[..], &source, &highlighter)
        {
            let text = text.trim_end_matches('\n');
            push_span(&mut spans, text, merge_style(style, theme));
        }
        if spans.is_empty() {
            spans.push(Span::styled(String::new(), theme.code_block));
        }
        Line::from(spans).style(theme.code_block)
    }

    fn commit_line(&mut self, line: &str, theme: &Theme) -> Line<'static> {
        Self::highlight_with_state(
            self.syntaxes,
            self.theme_ref,
            &mut self.parse_state,
            &mut self.highlight_state,
            line,
            theme,
        )
    }

    fn preview_line(&self, line: &str, theme: &Theme) -> Line<'static> {
        let mut parse_state = self.parse_state.clone();
        let mut highlight_state = self.highlight_state.clone();
        Self::highlight_with_state(
            self.syntaxes,
            self.theme_ref,
            &mut parse_state,
            &mut highlight_state,
            line,
            theme,
        )
    }
}

/// Append-only syntax highlighter that persists syntect state across
/// completed `\n`-terminated lines inside a streaming code fence.
///
/// Newly appended lines are highlighted in `O(new_lines)` instead of
/// re-parsing the entire block on every delta. Any change to `language`,
/// theme polarity, `color_depth`, or `theme.code_block`, or any non-append
/// edit, resets the cached state. Crossing [`MAX_CODE_BYTES`],
/// [`MAX_CODE_LINES`], or [`MAX_LINE_BYTES`] mid-stream degrades cleanly to
/// plain styled lines matching [`highlight_code`].
pub struct StreamingCodeHighlighter {
    key: Option<HighlightKey>,
    syntect: Option<IncrementalSyntect>,
    last_raw: String,
    committed_raw_len: usize,
    committed_cleaned_len: usize,
    committed_line_count: usize,
    lines: Vec<Line<'static>>,
    fallback_plain: bool,
    raw_has_esc: bool,
}

impl std::fmt::Debug for StreamingCodeHighlighter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamingCodeHighlighter")
            .field("key", &self.key)
            .field("committed_raw_len", &self.committed_raw_len)
            .field("committed_cleaned_len", &self.committed_cleaned_len)
            .field("committed_line_count", &self.committed_line_count)
            .field("fallback_plain", &self.fallback_plain)
            .field("raw_has_esc", &self.raw_has_esc)
            .finish_non_exhaustive()
    }
}

impl Default for StreamingCodeHighlighter {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingCodeHighlighter {
    /// Create an empty incremental highlighter.
    pub fn new() -> Self {
        Self {
            key: None,
            syntect: None,
            last_raw: String::new(),
            committed_raw_len: 0,
            committed_cleaned_len: 0,
            committed_line_count: 0,
            lines: Vec::new(),
            fallback_plain: false,
            raw_has_esc: false,
        }
    }

    /// Clear all cached state, including the invalidation key.
    pub fn reset(&mut self) {
        self.key = None;
        self.reset_stream();
    }

    fn reset_stream(&mut self) {
        self.syntect = None;
        self.last_raw.clear();
        self.committed_raw_len = 0;
        self.committed_cleaned_len = 0;
        self.committed_line_count = 0;
        self.lines.clear();
        self.fallback_plain = false;
        self.raw_has_esc = false;
    }

    fn switch_to_plain(&mut self, code: &str, theme: &Theme) {
        self.syntect = None;
        self.fallback_plain = true;
        self.lines.clear();
        self.committed_raw_len = 0;
        self.committed_cleaned_len = 0;
        self.committed_line_count = 0;

        if let Some(last_nl) = code.rfind('\n') {
            let complete_raw = &code[..=last_nl];
            let cleaned_complete = sanitize_text(complete_raw);
            let body = cleaned_complete
                .strip_suffix('\n')
                .unwrap_or(&cleaned_complete);
            for line in body.split('\n') {
                self.lines.push(plain_line(line, theme));
            }
            self.committed_raw_len = last_nl + 1;
            self.committed_cleaned_len = cleaned_complete.len();
            self.committed_line_count = self.lines.len();
        }
        let trailing_cleaned = sanitize_text(&code[self.committed_raw_len..]);
        self.lines.push(plain_line(&trailing_cleaned, theme));
        self.last_raw.clear();
        self.last_raw.push_str(code);
    }

    /// Highlight `code` incrementally, returning a slice matching
    /// [`highlight_code`] line-for-line and span-for-span.
    pub fn highlight(
        &mut self,
        code: &str,
        language: Option<&str>,
        theme: &Theme,
    ) -> &[Line<'static>] {
        let key = HighlightKey::new(language, theme);
        if self.key.as_ref() != Some(&key) {
            self.reset_stream();
            self.key = Some(key);
        } else if code == self.last_raw {
            return &self.lines;
        } else if !code.starts_with(&self.last_raw) {
            self.reset_stream();
        }

        // Escape sequences can span across chunks and swallow newlines in
        // `sanitize_text`; delegate dirty inputs to full-block highlighting to
        // preserve exact parity.
        let appended_raw = &code[self.last_raw.len()..];
        if self.raw_has_esc || appended_raw.contains('\u{1b}') {
            self.raw_has_esc = true;
            self.syntect = None;
            self.lines = highlight_code(code, language, theme);
            self.committed_raw_len = 0;
            self.committed_cleaned_len = 0;
            self.committed_line_count = 0;
            self.last_raw.clear();
            self.last_raw.push_str(code);
            return &self.lines;
        }

        if code.len() > MAX_CODE_BYTES {
            if !self.fallback_plain {
                self.switch_to_plain(code, theme);
                return &self.lines;
            }
        } else if !self.fallback_plain && self.syntect.is_none() {
            self.syntect = IncrementalSyntect::new(language, theme);
            if self.syntect.is_none() {
                self.switch_to_plain(code, theme);
                return &self.lines;
            }
        }

        let new_raw = &code[self.committed_raw_len..];
        let (complete_raw, trailing_raw, new_committed_raw_end) = match new_raw.rfind('\n') {
            Some(last_nl) => (
                Some(&new_raw[..=last_nl]),
                &new_raw[last_nl + 1..],
                self.committed_raw_len + last_nl + 1,
            ),
            None => (None, new_raw, self.committed_raw_len),
        };

        let cleaned_complete = complete_raw.map(sanitize_text);
        let cleaned_trailing = sanitize_text(trailing_raw);

        if !self.fallback_plain {
            let added_cleaned_len =
                cleaned_complete.as_ref().map_or(0, String::len) + cleaned_trailing.len();
            let total_cleaned_len = self.committed_cleaned_len.saturating_add(added_cleaned_len);
            let complete_line_count = cleaned_complete.as_ref().map_or(0, |s| {
                let body = s.strip_suffix('\n').unwrap_or(s);
                body.split('\n').count()
            });
            let total_line_count = self
                .committed_line_count
                .saturating_add(complete_line_count)
                .saturating_add(1);
            let complete_line_too_long = cleaned_complete.as_ref().is_some_and(|s| {
                let body = s.strip_suffix('\n').unwrap_or(s);
                body.split('\n').any(|line| line.len() > MAX_LINE_BYTES)
            });
            let trailing_too_long = cleaned_trailing.len() > MAX_LINE_BYTES;

            if total_cleaned_len > MAX_CODE_BYTES
                || total_line_count > MAX_CODE_LINES
                || complete_line_too_long
                || trailing_too_long
            {
                self.switch_to_plain(code, theme);
                return &self.lines;
            }
        }

        self.lines.truncate(self.committed_line_count);
        if let Some(cleaned_complete) = cleaned_complete {
            let body = cleaned_complete
                .strip_suffix('\n')
                .unwrap_or(&cleaned_complete);
            if self.fallback_plain {
                for line in body.split('\n') {
                    self.lines.push(plain_line(line, theme));
                }
            } else if let Some(syntect) = self.syntect.as_mut() {
                for line in body.split('\n') {
                    self.lines.push(syntect.commit_line(line, theme));
                }
            }
            self.committed_raw_len = new_committed_raw_end;
            self.committed_cleaned_len = self
                .committed_cleaned_len
                .saturating_add(cleaned_complete.len());
            self.committed_line_count = self.lines.len();
        }

        let tail_line = if self.fallback_plain {
            plain_line(&cleaned_trailing, theme)
        } else if let Some(syntect) = self.syntect.as_ref() {
            syntect.preview_line(&cleaned_trailing, theme)
        } else {
            plain_line(&cleaned_trailing, theme)
        };
        self.lines.push(tail_line);

        self.last_raw.clear();
        self.last_raw.push_str(code);
        &self.lines
    }

    #[cfg(test)]
    fn committed_line_count(&self) -> usize {
        self.committed_line_count
    }

    #[cfg(test)]
    fn is_plain_fallback(&self) -> bool {
        self.fallback_plain
    }
}

/// Highlight source code with one output line per source line.
///
/// `language` accepts a syntax token or file extension case-insensitively;
/// unknown or missing languages fall back to plain text highlighting. Input is
/// sanitized before parsing so escape sequences cannot reach the terminal.
/// Oversized input, line counts, or line lengths skip syntect entirely and
/// return plain lines styled with `theme.code_block`. Empty input yields one
/// empty line.
pub fn highlight_code(code: &str, language: Option<&str>, theme: &Theme) -> Vec<Line<'static>> {
    let cleaned = sanitize_text(code);
    let lines: Vec<&str> = cleaned.split('\n').collect();
    if needs_plain_fallback(code.len(), &cleaned, &lines) {
        return plain_lines(&cleaned, theme);
    }

    let syntaxes = syntax_set();
    let syntax = find_syntax(syntaxes, language);
    let themes = theme_set();
    let Some(background) = pick_syntect_theme(themes, theme) else {
        return plain_lines(&cleaned, theme);
    };
    let mut highlighter = HighlightLines::new(syntax, background);

    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let source = format!("{line}\n");
        match highlighter.highlight_line(&source, syntaxes) {
            Ok(ranges) => {
                let mut spans: Vec<Span<'static>> = Vec::new();
                for (style, text) in ranges {
                    let text = text.trim_end_matches('\n');
                    push_span(&mut spans, text, merge_style(style, theme));
                }
                if spans.is_empty() {
                    spans.push(Span::styled(String::new(), theme.code_block));
                }
                out.push(Line::from(spans).style(theme.code_block));
            }
            Err(_) => out.push(plain_line(line, theme)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_brightness_selects_matching_syntect_theme() {
        let themes = theme_set();
        let dark = pick_syntect_theme(themes, &Theme::dark()).expect("dark theme");
        let light = pick_syntect_theme(themes, &Theme::light()).expect("light theme");
        // Known palettes exist in syntect defaults; both selections resolve.
        assert!(themes.themes.contains_key("base16-ocean.dark"));
        assert!(themes.themes.contains_key("base16-ocean.light"));
        let marker_dark: Color = dark
            .settings
            .background
            .map_or(Color::Reset, |c| Color::Rgb(c.r, c.g, c.b));
        let marker_light: Color = light
            .settings
            .background
            .map_or(Color::Reset, |c| Color::Rgb(c.r, c.g, c.b));
        assert_ne!(marker_dark, marker_light);
    }

    #[test]
    fn keyword_highlight_adds_non_default_color_spans() {
        let theme = Theme::dark();
        let lines = highlight_code("fn main() {\n    return 1;\n}", Some("rust"), &theme);
        assert_eq!(lines.len(), 3);
        let keyword_color = lines[0]
            .spans
            .first()
            .map(|span| span.style.fg)
            .expect("span");
        assert!(keyword_color.is_some());
        assert!(lines[0].spans.len() > 1);
        // Background stays the theme's code block surface.
        assert_eq!(lines[0].style.bg, theme.code_block.bg);
    }

    #[test]
    fn empty_input_yields_one_empty_line() {
        let theme = Theme::dark();
        let lines = highlight_code("", Some("rust"), &theme);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].spans.iter().all(|span| span.content.is_empty()));
    }

    #[test]
    fn highlight_respects_color_depth_and_no_color() {
        let plain = Theme::plain();
        let lines = highlight_code("fn main() { return 1; }", Some("rust"), &plain);
        assert!(!lines.is_empty());
        for line in &lines {
            assert_eq!(line.style.fg, None);
            assert_eq!(line.style.bg, None);
            for span in &line.spans {
                assert_eq!(span.style.fg, None);
                assert_eq!(span.style.bg, None);
            }
        }

        let c256 = Theme::dark().adapt_for_color_depth(ColorDepth::Ansi256);
        let lines256 = highlight_code("fn main() { return 1; }", Some("rust"), &c256);
        assert!(
            lines256[0]
                .spans
                .iter()
                .all(|span| !matches!(span.style.fg, Some(Color::Rgb(_, _, _))))
        );

        let c16 = Theme::dark().adapt_for_color_depth(ColorDepth::Ansi16);
        let lines16 = highlight_code("fn main() { return 1; }", Some("rust"), &c16);
        assert!(
            lines16[0].spans.iter().all(|span| !matches!(
                span.style.fg,
                Some(Color::Rgb(_, _, _) | Color::Indexed(_))
            ))
        );
    }

    #[test]
    fn streaming_highlighter_commits_completed_lines_and_tracks_fallback() {
        let theme = Theme::dark();
        let mut inc = StreamingCodeHighlighter::new();
        let _ = inc.highlight("fn main() {", Some("rust"), &theme);
        assert_eq!(inc.committed_line_count(), 0);
        assert!(!inc.is_plain_fallback());

        let _ = inc.highlight("fn main() {\n    let x = 1;", Some("rust"), &theme);
        assert_eq!(inc.committed_line_count(), 1);
        assert!(!inc.is_plain_fallback());

        let _ = inc.highlight(
            "fn main() {\n    let x = 1;\n    x\n}",
            Some("rust"),
            &theme,
        );
        assert_eq!(inc.committed_line_count(), 3);
        assert!(!inc.is_plain_fallback());

        // Appending a line over MAX_LINE_BYTES flips sticky fallback.
        let mut huge = "fn main() {\n".to_string();
        huge.push_str(&"z".repeat(MAX_LINE_BYTES + 1));
        let lines = inc.highlight(&huge, Some("rust"), &theme).to_vec();
        assert!(inc.is_plain_fallback());
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l.spans.len() == 1));
    }

    #[test]
    fn streaming_highlighter_tab_expansion_crossing_max_code_bytes_degrades() {
        let theme = Theme::dark();
        let mut inc = StreamingCodeHighlighter::new();
        // Raw bytes stay below MAX_CODE_BYTES (512 KiB), while tab-expanded
        // cleaned bytes exceed it (200_000 tabs -> 800_000 spaces).
        let raw = "\t".repeat(200_000);
        assert!(raw.len() < MAX_CODE_BYTES);
        let lines = inc.highlight(&raw, Some("rust"), &theme).to_vec();
        assert!(inc.is_plain_fallback());
        assert_eq!(lines, highlight_code(&raw, Some("rust"), &theme));
    }
}
