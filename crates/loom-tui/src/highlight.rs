//! Syntax highlighting for fenced and indented code blocks.
//!
//! Syntect's default syntax and theme sets are large and slow to build, so
//! they load lazily on the first highlight call through `OnceLock`. Rendering
//! stays deterministic and offline; unknown languages fall back to plain text.

use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};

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
}
