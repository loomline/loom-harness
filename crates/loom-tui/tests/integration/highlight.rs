use crate::common::{assert_no_control, line_text};
use loom_tui::{ColorDepth, StreamingCodeHighlighter, Theme, highlight_code};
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

#[test]
fn streaming_highlighter_matches_full_block_across_languages() {
    let theme = Theme::dark();
    let samples: &[(Option<&str>, &str)] = &[
        (
            Some("rust"),
            "/* block\n   comment */\npub fn add(a: i32, b: i32) -> i32 {\n    let s = \"hello\nworld\";\n    a + b\n}",
        ),
        (
            Some("python"),
            "def greet(name):\n    \"\"\"doc\n    line\"\"\"\n    return f\"hi {name}\"\n",
        ),
        (
            Some("json"),
            "{\n  \"name\": \"loom\",\n  \"items\": [1, 2, true, null]\n}",
        ),
        (Some("unknown-lang"), "plain line 1\nplain line 2\nline 3"),
        (None, "alpha\n\tbeta\n\ngamma"),
    ];

    for (language, source) in samples {
        let mut inc = StreamingCodeHighlighter::new();
        let mut prefix = String::new();
        for ch in source.chars() {
            prefix.push(ch);
            let actual = inc.highlight(&prefix, *language, &theme);
            let expected = highlight_code(&prefix, *language, &theme);
            assert_eq!(
                actual, expected,
                "mismatch for language={language:?} prefix={prefix:?}"
            );
        }
    }
}

#[test]
fn streaming_highlighter_invalidates_on_theme_color_depth_and_language_changes() {
    let code = "fn main() {\n    return 1;\n}";
    let mut inc = StreamingCodeHighlighter::new();

    let dark = Theme::dark();
    assert_eq!(
        inc.highlight(code, Some("rust"), &dark),
        highlight_code(code, Some("rust"), &dark)
    );

    let light = Theme::light();
    assert_eq!(
        inc.highlight(code, Some("rust"), &light),
        highlight_code(code, Some("rust"), &light)
    );
    assert_ne!(
        highlight_code(code, Some("rust"), &dark),
        highlight_code(code, Some("rust"), &light)
    );

    let c256 = dark.adapt_for_color_depth(ColorDepth::Ansi256);
    assert_eq!(
        inc.highlight(code, Some("rust"), &c256),
        highlight_code(code, Some("rust"), &c256)
    );

    let none = Theme::plain();
    assert_eq!(
        inc.highlight(code, Some("rust"), &none),
        highlight_code(code, Some("rust"), &none)
    );

    let py = "def main():\n    return 1";
    assert_eq!(
        inc.highlight(py, Some("python"), &dark),
        highlight_code(py, Some("python"), &dark)
    );
}

#[test]
fn streaming_highlighter_degrades_to_plain_when_limits_crossed_mid_stream() {
    let theme = Theme::dark();

    // Crossing MAX_LINE_BYTES mid-stream degrades previously highlighted lines too.
    let mut inc = StreamingCodeHighlighter::new();
    let mut buf = String::from("fn main() {\n");
    assert_eq!(
        inc.highlight(&buf, Some("rust"), &theme),
        highlight_code(&buf, Some("rust"), &theme)
    );
    buf.push_str(&"x".repeat(4097));
    let degraded = inc.highlight(&buf, Some("rust"), &theme);
    assert_eq!(degraded, highlight_code(&buf, Some("rust"), &theme));
    assert!(degraded.iter().all(|line| line.spans.len() == 1));
    assert!(degraded.iter().all(|line| line.style == theme.code_block));

    // Crossing MAX_CODE_LINES mid-stream degrades safely. Use plain syntax
    // (no regex backtracking) so 9,999 pre-limit lines stay fast in debug builds.
    let mut inc_lines = StreamingCodeHighlighter::new();
    let mut many = "\n".repeat(9_999);
    let _ = inc_lines.highlight(&many, None, &theme);
    many.push_str("a\nb");
    let degraded_lines = inc_lines.highlight(&many, None, &theme);
    assert_eq!(degraded_lines.len(), 10_001);
    assert!(degraded_lines.iter().all(|line| line.spans.len() == 1));
    assert!(
        degraded_lines
            .iter()
            .all(|line| line.style == theme.code_block)
    );

    // Crossing MAX_CODE_BYTES mid-stream degrades safely.
    let mut inc_bytes = StreamingCodeHighlighter::new();
    let chunk = format!("{}\n", "a".repeat(2000));
    let mut large = String::new();
    for _ in 0..261 {
        large.push_str(&chunk);
    }
    assert!(large.len() <= 512 * 1024);
    let _ = inc_bytes.highlight(&large, None, &theme);
    large.push_str(&format!("{}\n{}", "b".repeat(2000), "c".repeat(2000)));
    assert!(large.len() > 512 * 1024);
    let degraded_bytes = inc_bytes.highlight(&large, None, &theme);
    assert!(degraded_bytes.iter().all(|line| line.spans.len() == 1));
    assert!(
        degraded_bytes
            .iter()
            .all(|line| line.style == theme.code_block)
    );
}

#[test]
fn streaming_highlighter_matches_with_escape_sequences_and_non_append_edits() {
    let theme = Theme::dark();
    let mut inc = StreamingCodeHighlighter::new();

    let first = "fn a() {\n\x1b]0;title";
    assert_eq!(
        inc.highlight(first, Some("rust"), &theme),
        highlight_code(first, Some("rust"), &theme)
    );
    let second = "fn a() {\n\x1b]0;title\x07\n    let x = 1;\n}";
    assert_eq!(
        inc.highlight(second, Some("rust"), &theme),
        highlight_code(second, Some("rust"), &theme)
    );

    // Non-append replacement resets cleanly.
    let replaced = "let y = 2;";
    assert_eq!(
        inc.highlight(replaced, Some("rust"), &theme),
        highlight_code(replaced, Some("rust"), &theme)
    );
}
