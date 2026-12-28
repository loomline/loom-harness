mod common;

use common::{assert_fits, assert_no_control, line_text, lines_to_text};
use loom_tui::diff::{
    DIFF_TRUNCATED_NOTICE, DiffLayout, DiffRenderOptions, MAX_DIFF_LINES,
    render_file_diff_with_options, render_unified_diff_with_options,
};
use loom_tui::{ColorDepth, Theme, render_file_diff, render_unified_diff};
use ratatui::style::{Color, Modifier, Style};

const SAMPLE_DIFF: &str = concat!(
    "diff --git a/foo.rs b/foo.rs\n",
    "--- a/foo.rs\n",
    "+++ b/foo.rs\n",
    "@@ -1,3 +1,3 @@\n",
    " context line\n",
    "-old line\n",
    "+new line\n",
);

fn style_of_line(lines: &[ratatui::text::Line<'static>], text: &str) -> Style {
    let line = lines
        .iter()
        .find(|line| line_text(line) == text)
        .unwrap_or_else(|| panic!("missing line {text:?} in {:?}", lines_to_text(lines)));
    line.style
}

#[test]
fn unified_diff_styles_headers_hunks_add_and_del() {
    let theme = Theme::dark();
    let lines = render_unified_diff(SAMPLE_DIFF, &theme, 80);
    assert_eq!(
        lines_to_text(&lines),
        concat!(
            "diff --git a/foo.rs b/foo.rs\n",
            "--- a/foo.rs\n",
            "+++ b/foo.rs\n",
            "@@ -1,3 +1,3 @@\n",
            " context line\n",
            "-old line\n",
            "+new line",
        )
    );
    assert_eq!(
        style_of_line(&lines, "diff --git a/foo.rs b/foo.rs"),
        theme.dim
    );
    assert_eq!(style_of_line(&lines, "--- a/foo.rs"), theme.dim);
    assert_eq!(style_of_line(&lines, "+++ b/foo.rs"), theme.dim);
    assert_eq!(style_of_line(&lines, "@@ -1,3 +1,3 @@"), theme.accent);
    assert_eq!(style_of_line(&lines, " context line"), theme.base);
    assert_eq!(style_of_line(&lines, "-old line"), theme.tool_diff_del);
    assert_eq!(style_of_line(&lines, "+new line"), theme.tool_diff_add);
}

#[test]
fn unified_diff_wraps_long_lines_and_preserves_style() {
    let theme = Theme::dark();
    let added = format!("+{}", "a".repeat(50));
    let diff = format!("@@ -0,0 +1 @@\n{added}\n");
    let lines = render_unified_diff(&diff, &theme, 20);
    assert_eq!(lines.len(), 1 + 3);
    for line in &lines[1..] {
        assert_eq!(line.style, theme.tool_diff_add);
        assert!(
            line.spans
                .iter()
                .all(|span| span.style == theme.tool_diff_add)
        );
    }
    let rejoined: String = lines[1..].iter().map(line_text).collect();
    assert_eq!(rejoined, added);
    assert_fits(&lines, 20);
}

#[test]
fn unified_diff_sanitizes_escapes_and_handles_empty_input() {
    let theme = Theme::dark();
    let diff = "+safe \x1b[31mred\x1b[0m text\x1b]0;title\x07\n";
    let lines = render_unified_diff(diff, &theme, 80);
    assert_no_control(&lines);
    assert_eq!(lines_to_text(&lines), "+safe red text");
    assert!(render_unified_diff("", &theme, 80).is_empty());
    assert!(render_unified_diff("\n\n", &theme, 80).is_empty());
}

#[test]
fn file_diff_prepends_dim_path_header_and_omits_diffy_headers() {
    let theme = Theme::dark();
    let lines = render_file_diff("a\nb\n", "a\nc\n", Some("src/lib.rs"), &theme, 80);
    let text = lines_to_text(&lines);
    assert!(text.starts_with("src/lib.rs\n@@"), "text: {text}");
    assert!(!text.contains("--- original"));
    assert!(!text.contains("+++ modified"));
    assert_eq!(style_of_line(&lines, "src/lib.rs"), theme.dim);
    assert!(
        lines
            .iter()
            .any(|line| line_text(line) == "-b" && line.style == theme.tool_diff_del)
    );
    assert!(
        lines
            .iter()
            .any(|line| line_text(line) == "+c" && line.style == theme.tool_diff_add)
    );
}

#[test]
fn file_diff_without_path_starts_at_hunk() {
    let theme = Theme::dark();
    let lines = render_file_diff("old\n", "new\n", None, &theme, 80);
    assert!(
        lines[0]
            .spans
            .iter()
            .all(|span| span.content.starts_with("@@"))
    );
    assert_eq!(lines_to_text(&lines), "@@ -1 +1 @@\n-old\n+new");
}

#[test]
fn file_diff_handles_empty_old_and_new() {
    let theme = Theme::dark();
    let added = render_file_diff("", "alpha\nbeta\n", Some("new.txt"), &theme, 80);
    let added_text = lines_to_text(&added);
    assert!(added_text.contains("+alpha"));
    assert!(added_text.contains("+beta"));
    assert!(!added_text.contains("-alpha"));
    assert!(
        added
            .iter()
            .filter(|line| line_text(line).starts_with('+'))
            .all(|line| line.style == theme.tool_diff_add)
    );

    let removed = render_file_diff("alpha\nbeta\n", "", Some("old.txt"), &theme, 80);
    let removed_text = lines_to_text(&removed);
    assert!(removed_text.contains("-alpha"));
    assert!(removed_text.contains("-beta"));
    assert!(!removed_text.contains("+alpha"));
    assert!(
        removed
            .iter()
            .filter(|line| line_text(line).starts_with('-'))
            .all(|line| line.style == theme.tool_diff_del)
    );
}

#[test]
fn file_diff_identical_and_both_empty_return_empty() {
    let theme = Theme::dark();
    assert!(render_file_diff("same\n", "same\n", Some("a"), &theme, 80).is_empty());
    assert!(render_file_diff("", "", Some("a"), &theme, 80).is_empty());
    assert!(render_file_diff("", "", None, &theme, 80).is_empty());
}

#[test]
fn file_diff_sanitizes_path_and_content() {
    let theme = Theme::dark();
    let lines = render_file_diff("old", "new", Some("bad\x1b[31mpath\nname"), &theme, 80);
    assert_no_control(&lines);
    assert_eq!(line_text(&lines[0]), "badpath name");
}

#[test]
fn large_diff_is_truncated_with_dim_notice() {
    let theme = Theme::dark();
    let additions = (0..MAX_DIFF_LINES + 5)
        .map(|index| format!("+line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let diff = format!("@@ -0,0 +1,{MAX_DIFF_LINES} @@\n{additions}\n");
    let lines = render_unified_diff(&diff, &theme, 80);
    assert_eq!(lines.len(), MAX_DIFF_LINES + 1);
    let last = lines.last().expect("notice line");
    assert_eq!(line_text(last), DIFF_TRUNCATED_NOTICE);
    assert_eq!(last.style, theme.dim);
}

#[test]
fn file_diff_large_content_is_truncated_with_notice() {
    let theme = Theme::dark();
    let new_content = (0..MAX_DIFF_LINES + 10)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let lines = render_file_diff("", &new_content, Some("big.txt"), &theme, 80);
    assert_eq!(
        line_text(lines.last().expect("notice")),
        DIFF_TRUNCATED_NOTICE
    );
    assert!(lines.len() <= MAX_DIFF_LINES + 2);
}

#[test]
fn enhanced_unified_diff_renders_dual_line_number_gutters_from_hunk_headers() {
    let theme = Theme::dark();
    let diff = concat!("@@ -10,3 +20,3 @@\n", " ctx\n", "-old\n", "+new\n",);
    let opts = DiffRenderOptions {
        layout: DiffLayout::Unified,
        file_path: None,
        line_numbers: true,
        syntax_highlight: false,
        word_diff: false,
    };
    let lines = render_unified_diff_with_options(diff, &theme, 80, &opts);
    let text = lines_to_text(&lines);
    assert_eq!(
        text,
        concat!(
            "@@ -10,3 +20,3 @@\n",
            "10 20 │  ctx\n",
            "11    │ -old\n",
            "   21 │ +new",
        )
    );
}

#[test]
fn enhanced_diff_syntax_highlights_hunk_with_isolated_old_and_new_multiline_state() {
    let theme = Theme::dark();
    let diff = concat!(
        "@@ -1,4 +1,4 @@\n",
        " fn demo() {\n",
        "-    let broken = \"unterminated\n",
        "+    let fixed = \"ok\";\n",
        "     let after = 42;\n",
        " }\n",
    );
    let opts = DiffRenderOptions {
        layout: DiffLayout::Unified,
        file_path: Some("src/demo.rs"),
        line_numbers: true,
        syntax_highlight: true,
        word_diff: false,
    };
    let lines = render_unified_diff_with_options(diff, &theme, 80, &opts);
    let fn_line = lines
        .iter()
        .find(|line| line_text(line).contains("fn demo()"))
        .expect("fn line");
    assert!(fn_line.spans.len() > 2, "expected syntax-highlighted spans");
    let after_line = lines
        .iter()
        .find(|line| line_text(line).contains("let after = 42;"))
        .expect("after line");
    let fixed_line = lines
        .iter()
        .find(|line| line_text(line).contains("let fixed = \"ok\""))
        .expect("fixed line");
    // Unterminated quote on deleted line must not bleed string color onto `let` on `after`.
    let kw_color = |line: &ratatui::text::Line<'_>, word: &str| {
        line.spans
            .iter()
            .find(|s| s.content.contains(word))
            .and_then(|s| s.style.fg)
    };
    assert_eq!(kw_color(after_line, "let"), kw_color(fixed_line, "let"));
}

#[test]
fn enhanced_diff_adapts_tints_for_color_depth_and_theme_brightness() {
    let diff = "@@ -1,1 +1,1 @@\n-let x = 1;\n+let x = 2;\n";
    let opts = DiffRenderOptions {
        layout: DiffLayout::Unified,
        file_path: Some("src/main.rs"),
        line_numbers: true,
        syntax_highlight: true,
        word_diff: true,
    };

    let dark = render_unified_diff_with_options(diff, &Theme::dark(), 80, &opts);
    let light = render_unified_diff_with_options(diff, &Theme::light(), 80, &opts);
    let dark_add_bg = dark[2].style.bg;
    let light_add_bg = light[2].style.bg;
    assert!(matches!(dark_add_bg, Some(Color::Rgb(_, _, _))));
    assert!(matches!(light_add_bg, Some(Color::Rgb(_, _, _))));
    assert_ne!(dark_add_bg, light_add_bg);

    let c256_theme = Theme::dark().adapt_for_color_depth(ColorDepth::Ansi256);
    let c256 = render_unified_diff_with_options(diff, &c256_theme, 80, &opts);
    assert!(matches!(c256[2].style.bg, Some(Color::Indexed(_))));

    let c16_theme = Theme::dark().adapt_for_color_depth(ColorDepth::Ansi16);
    let c16 = render_unified_diff_with_options(diff, &c16_theme, 80, &opts);
    assert_eq!(c16[2].style.bg, None);
    assert!(
        c16[2]
            .spans
            .iter()
            .any(|s| s.content == "2" && s.style.add_modifier.contains(Modifier::REVERSED))
    );

    let plain = render_unified_diff_with_options(diff, &Theme::plain(), 80, &opts);
    assert_eq!(plain[2].style.fg, None);
    assert_eq!(plain[2].style.bg, None);
    assert!(
        plain[2]
            .spans
            .iter()
            .any(|s| s.content == "2" && s.style.add_modifier.contains(Modifier::REVERSED))
    );
}

#[test]
fn enhanced_diff_word_diff_highlights_changed_tokens_and_preserves_indent() {
    let theme = Theme::dark();
    let diff =
        "@@ -1,1 +1,1 @@\n-    let total = old_value + 1;\n+    let total = new_value + 1;\n";
    let opts = DiffRenderOptions {
        layout: DiffLayout::Unified,
        file_path: None,
        line_numbers: true,
        syntax_highlight: false,
        word_diff: true,
    };
    let lines = render_unified_diff_with_options(diff, &theme, 80, &opts);
    let del_line = &lines[1];
    let add_line = &lines[2];
    let old_span = del_line
        .spans
        .iter()
        .find(|s| s.content.contains("old_value"))
        .expect("old_value span");
    let new_span = add_line
        .spans
        .iter()
        .find(|s| s.content.contains("new_value"))
        .expect("new_value span");
    assert!(old_span.style.add_modifier.contains(Modifier::BOLD));
    assert!(new_span.style.add_modifier.contains(Modifier::BOLD));
    assert_ne!(old_span.style.bg, del_line.style.bg);
    assert_ne!(new_span.style.bg, add_line.style.bg);
    let indent_span = add_line
        .spans
        .iter()
        .find(|s| s.content.contains("let total"))
        .expect("unchanged span");
    assert!(!indent_span.style.add_modifier.contains(Modifier::BOLD));
}

#[test]
fn enhanced_diff_split_layout_responsiveness_and_alignment() {
    let theme = Theme::dark();
    let old = "line one\nremoved line\nline three\n";
    let new = "line one\nadded A\nadded B\nline three\n";

    let auto_wide = render_file_diff_with_options(
        old,
        new,
        Some("notes.txt"),
        &theme,
        120,
        &DiffRenderOptions {
            layout: DiffLayout::Auto,
            ..DiffRenderOptions::default()
        },
    );
    assert_fits(&auto_wide, 120);
    // Split rows have two `│` chars (left gutter + center divider + right gutter = 3 total).
    assert!(
        auto_wide
            .iter()
            .any(|l| line_text(l).chars().filter(|c| *c == '│').count() == 3),
        "expected split rows at width 120"
    );

    let auto_narrow = render_file_diff_with_options(
        old,
        new,
        Some("notes.txt"),
        &theme,
        119,
        &DiffRenderOptions {
            layout: DiffLayout::Auto,
            ..DiffRenderOptions::default()
        },
    );
    assert!(
        auto_narrow
            .iter()
            .all(|l| line_text(l).chars().filter(|c| *c == '│').count() <= 1),
        "expected unified fallback below 120 in Auto mode"
    );

    let force_split_80 = render_file_diff_with_options(
        old,
        new,
        Some("notes.txt"),
        &theme,
        80,
        &DiffRenderOptions {
            layout: DiffLayout::Split,
            ..DiffRenderOptions::default()
        },
    );
    assert_fits(&force_split_80, 80);
    assert!(
        force_split_80
            .iter()
            .any(|l| line_text(l).chars().filter(|c| *c == '│').count() == 3),
        "expected split rows at width 80 in Split mode"
    );

    let force_split_79 = render_file_diff_with_options(
        old,
        new,
        Some("notes.txt"),
        &theme,
        79,
        &DiffRenderOptions {
            layout: DiffLayout::Split,
            ..DiffRenderOptions::default()
        },
    );
    assert!(
        force_split_79
            .iter()
            .all(|l| line_text(l).chars().filter(|c| *c == '│').count() <= 1),
        "expected unified fallback below 80 in Split mode"
    );

    let force_unified_140 = render_file_diff_with_options(
        old,
        new,
        Some("notes.txt"),
        &theme,
        140,
        &DiffRenderOptions {
            layout: DiffLayout::Unified,
            ..DiffRenderOptions::default()
        },
    );
    assert!(
        force_unified_140
            .iter()
            .all(|l| line_text(l).chars().filter(|c| *c == '│').count() <= 1),
        "expected unified layout in Unified mode"
    );
}
