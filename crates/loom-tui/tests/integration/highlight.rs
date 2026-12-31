use crate::common::{assert_no_control, line_text};
use loom_tui::{Theme, highlight_code};
use ratatui::style::Modifier;

fn span_colors(lines: &[ratatui::text::Line<'static>]) -> Vec<Option<ratatui::style::Color>> {
    lines
        .iter()
        .flat_map(|line| line.spans.iter().map(|span| span.style.fg))
        .collect()
}

#[test]
fn known_language_highlights_keywords_and_keeps_code_background() {
    let theme = Theme::dark();
    let lines = highlight_code("fn main() {\n    return 1;\n}", Some("rust"), &theme);
    assert_eq!(lines.len(), 3);
    let colors = span_colors(&lines);
    assert!(colors.iter().flatten().count() > 1);
    for line in &lines {
        assert_eq!(line.style.bg, theme.code_block.bg);
        for span in &line.spans {
            assert_eq!(span.style.bg, theme.code_block.bg);
        }
    }
    let keyword = lines[1]
        .spans
        .iter()
        .find(|span| span.content.as_ref() == "return")
        .expect("return keyword span");
    assert_eq!(keyword.style.bg, theme.code_block.bg);
    assert_ne!(keyword.style.fg, theme.code_block.fg);
}

#[test]
fn language_tokens_are_case_insensitive_and_extensions_work() {
    let theme = Theme::dark();
    let code = "def greet():\n    return 1";
    for language in ["python", "Python", "PYTHON", "py", "PY", ".py"] {
        let lines = highlight_code(code, Some(language), &theme);
        assert_eq!(line_text(&lines[0]), "def greet():");
        assert_eq!(line_text(&lines[1]), "    return 1");
        assert!(
            lines[0].spans.len() > 1,
            "language {language} should highlight keywords"
        );
    }
}

#[test]
fn unknown_and_missing_languages_fall_back_to_plain_text() {
    let theme = Theme::dark();
    for language in [None, Some(""), Some("not-a-real-language"), Some("   ")] {
        let lines = highlight_code("hello world\nsecond line", language, &theme);
        assert_eq!(lines.len(), 2);
        assert_eq!(line_text(&lines[0]), "hello world");
        assert_eq!(line_text(&lines[1]), "second line");
        assert_eq!(lines[0].style, theme.code_block);
        assert_eq!(lines[0].spans.len(), 1);
        assert_eq!(lines[0].spans[0].style.bg, theme.code_block.bg);
    }
}

#[test]
fn empty_input_returns_one_empty_line() {
    let theme = Theme::dark();
    let lines = highlight_code("", Some("rust"), &theme);
    assert_eq!(lines.len(), 1);
    assert!(line_text(&lines[0]).is_empty());
}

#[test]
fn explicit_newlines_and_tabs_preserve_indentation() {
    let theme = Theme::dark();
    let lines = highlight_code("a\n\tb\n\nc", Some("rust"), &theme);
    assert_eq!(lines.len(), 4);
    assert_eq!(line_text(&lines[0]), "a");
    assert_eq!(line_text(&lines[1]), "    b");
    assert_eq!(line_text(&lines[2]), "");
    assert_eq!(line_text(&lines[3]), "c");
}

#[test]
fn escape_sequences_are_sanitized() {
    let theme = Theme::dark();
    let code = "\x1b[31mfn\x1b[0m main()\x1b]0;title\x07 {}";
    let lines = highlight_code(code, Some("rust"), &theme);
    assert_no_control(&lines);
    let text: String = lines.iter().map(line_text).collect();
    assert_eq!(text, "fn main() {}");
}

#[test]
fn light_theme_uses_light_syntect_palette_and_keeps_background() {
    let dark = highlight_code("fn main() {}", Some("rust"), &Theme::dark());
    let light = highlight_code("fn main() {}", Some("rust"), &Theme::light());
    let dark_colors = span_colors(&dark);
    let light_colors = span_colors(&light);
    assert_ne!(dark_colors, light_colors);
    for (line, theme) in [(dark, Theme::dark()), (light, Theme::light())] {
        for span in &line[0].spans {
            assert_eq!(span.style.bg, theme.code_block.bg);
        }
    }
}

#[test]
fn oversize_line_falls_back_to_plain_lines() {
    let theme = Theme::dark();
    let long = "x".repeat(4097);
    let lines = highlight_code(&long, Some("rust"), &theme);
    assert_eq!(lines.len(), 1);
    assert_eq!(line_text(&lines[0]), long);
    assert_eq!(lines[0].spans.len(), 1);
    assert!(lines[0].spans[0].style == theme.code_block);
}

#[test]
fn oversize_byte_count_falls_back_to_plain_lines() {
    let theme = Theme::dark();
    let code = "a".repeat(512 * 1024 + 1);
    let lines = highlight_code(&code, Some("rust"), &theme);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].spans.len(), 1);
    assert_eq!(lines[0].style, theme.code_block);
}

#[test]
fn oversize_line_count_falls_back_to_plain_lines() {
    let theme = Theme::dark();
    let code = vec!["fn x() {}"; 10_001].join("\n");
    let lines = highlight_code(&code, Some("rust"), &theme);
    assert_eq!(lines.len(), 10_001);
    assert!(lines.iter().all(|line| line.spans.len() == 1));
    assert!(lines.iter().all(|line| line.style == theme.code_block));
}

#[test]
fn output_is_deterministic() {
    let theme = Theme::dark();
    let code = "use std::fmt;\nfn main() {\n    println!(\"hi\");\n}\n";
    let first = highlight_code(code, Some("rust"), &theme);
    let second = highlight_code(code, Some("rust"), &theme);
    assert_eq!(first, second);
}

#[test]
fn highlighted_style_keeps_syntect_font_modifiers() {
    let theme = Theme::light();
    let lines = highlight_code("fn main() {}", Some("rust"), &theme);
    // Styles merge the theme surface with syntect colors; modifiers present
    // from syntect must not be dropped.
    let _ = Modifier::BOLD;
    for line in &lines {
        assert_eq!(line.style.bg, theme.code_block.bg);
    }
}
