mod common;

use common::{assert_fits, assert_no_control, line_text, lines_to_text, max_line_width};
use loom_tui::{Theme, render_markdown};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

fn has_span_style_style(
    lines: &[Line<'static>],
    text: &str,
    predicate: impl Fn(&ratatui::style::Style) -> bool,
) -> bool {
    lines.iter().any(|line| {
        line.spans
            .iter()
            .any(|span| span.content.as_ref() == text && predicate(&span.style))
    })
}

fn style_with_text(lines: &[Line<'static>], text: &str) -> ratatui::style::Style {
    for line in lines {
        for span in &line.spans {
            if span.content.contains(text) {
                return span.style;
            }
        }
    }
    panic!("missing text {text:?} in {:?}", lines_to_text(lines));
}

#[test]
fn heading_is_bold_accent_and_wraps() {
    let theme = Theme::dark();
    let lines = render_markdown("# Heading Title", 40, &theme);
    assert_eq!(lines_to_text(&lines), "Heading Title");
    let style = &lines[0].spans[0].style;
    assert_eq!(style.fg, theme.accent.fg);
    assert!(style.add_modifier.contains(Modifier::BOLD));

    let wrapped = render_markdown("# a heading that wraps over lines", 12, &theme);
    assert!(wrapped.len() > 1);
    assert_fits(&wrapped, 12);
    assert!(!lines_to_text(&wrapped).contains('#'));
}

#[test]
fn paragraphs_apply_inline_emphasis_styles() {
    let theme = Theme::dark();
    let lines = render_markdown("plain *italic* **bold** ~~strike~~ `code`", 80, &theme);
    assert_eq!(lines_to_text(&lines), "plain italic bold strike code");
    assert!(has_span_style_style(&lines, "italic", |style| {
        style.add_modifier.contains(Modifier::ITALIC)
    }));
    assert!(has_span_style_style(&lines, "bold", |style| {
        style.add_modifier.contains(Modifier::BOLD)
    }));
    assert!(has_span_style_style(&lines, "strike", |style| {
        style.add_modifier.contains(Modifier::CROSSED_OUT)
    }));
    assert!(has_span_style_style(&lines, "code", |style| {
        *style == theme.code_inline
    }));
}

#[test]
fn links_show_text_and_dim_url_when_different() {
    let theme = Theme::dark();
    let lines = render_markdown("[example](https://example.com)", 80, &theme);
    assert_eq!(lines_to_text(&lines), "example (https://example.com)");
    let link_style = style_with_text(&lines, "example");
    assert_eq!(link_style.fg, theme.link.fg);
    assert!(link_style.add_modifier.contains(Modifier::UNDERLINED));
    let url_style = style_with_text(&lines, "https://example.com");
    assert_eq!(url_style.fg, theme.dim.fg);

    let same = render_markdown("[https://example.com](https://example.com)", 80, &theme);
    assert_eq!(lines_to_text(&same), "https://example.com");

    let narrow = render_markdown("[example](https://example.com/very/long)", 12, &theme);
    assert_fits(&narrow, 12);
    assert!(lines_to_text(&narrow).contains("https://"));
}

#[test]
fn images_render_as_dim_alt_labels() {
    let theme = Theme::dark();
    let lines = render_markdown("before ![alt text](image.png) after", 80, &theme);
    assert_eq!(lines_to_text(&lines), "before [image: alt text] after");
    let style = style_with_text(&lines, "[image: alt text]");
    assert_eq!(style.fg, theme.dim.fg);
    let empty_alt = render_markdown("![](x.png)", 80, &theme);
    assert_eq!(lines_to_text(&empty_alt), "[image]");
}

#[test]
fn soft_break_joins_and_hard_break_splits_lines() {
    let theme = Theme::dark();
    let soft = render_markdown("one\ntwo", 40, &theme);
    assert_eq!(lines_to_text(&soft), "one two");
    let hard = render_markdown("one  \ntwo", 40, &theme);
    assert_eq!(lines_to_text(&hard), "one\ntwo");
    let backslash = render_markdown("one\\\ntwo", 40, &theme);
    assert_eq!(lines_to_text(&backslash), "one\ntwo");
}

#[test]
fn unordered_and_ordered_lists_use_prefixes_and_nesting_indent() {
    let theme = Theme::dark();
    let unordered = render_markdown("- one\n- two", 40, &theme);
    assert_eq!(lines_to_text(&unordered), "• one\n• two");

    let ordered = render_markdown("1. one\n2. two", 40, &theme);
    assert_eq!(lines_to_text(&ordered), "1. one\n2. two");

    let start_at_three = render_markdown("3. three\n4. four", 40, &theme);
    assert_eq!(lines_to_text(&start_at_three), "3. three\n4. four");

    let nested = render_markdown("- a\n  - b\n    - c", 40, &theme);
    assert_eq!(lines_to_text(&nested), "• a\n  • b\n    • c");
}

#[test]
fn task_lists_render_checkboxes() {
    let theme = Theme::dark();
    let lines = render_markdown("- [x] done\n- [ ] todo", 40, &theme);
    assert_eq!(lines_to_text(&lines), "• [x] done\n• [ ] todo");
    let nested = render_markdown("1. [x] first\n2. [ ] second", 40, &theme);
    assert_eq!(lines_to_text(&nested), "1. [x] first\n2. [ ] second");
}

#[test]
fn list_wrapping_aligns_continuation_with_content_indent() {
    let theme = Theme::dark();
    let lines = render_markdown("- hello world foo", 12, &theme);
    assert_eq!(lines_to_text(&lines), "• hello\n  world foo");
    assert_fits(&lines, 12);

    let ordered = render_markdown("10. alpha beta gamma", 12, &theme);
    assert_eq!(lines_to_text(&ordered), "10. alpha\n    beta\n    gamma");
    assert_fits(&ordered, 12);

    let task = render_markdown("- [ ] alpha beta gamma", 12, &theme);
    assert_eq!(lines_to_text(&task), "• [ ] alpha\n      beta\n      gamma");
    assert_fits(&task, 12);
}

#[test]
fn very_narrow_list_width_still_fits() {
    let theme = Theme::dark();
    for width in 1..=4 {
        let lines = render_markdown("- item text", width, &theme);
        assert_fits(&lines, width.max(1));
    }
}

#[test]
fn fenced_code_blocks_use_highlighting_and_padding() {
    let theme = Theme::dark();
    let markdown = "```rust\nfn main() {\n    let x = 1;\n}\n```";
    let lines = render_markdown(markdown, 80, &theme);
    assert_eq!(lines.len(), 3);
    assert_eq!(
        lines_to_text(&lines),
        "  fn main() {\n      let x = 1;\n  }"
    );
    for line in &lines {
        assert_eq!(line.style.bg, theme.code_block.bg);
        assert_eq!(line.spans[0].content, "  ");
        assert_eq!(line.spans[0].style, theme.code_block);
        assert_eq!(line.spans[1].style.bg, theme.code_block.bg);
    }
    assert!(lines[0].spans.len() > 2);
}

#[test]
fn code_block_long_lines_wrap_and_keep_code_background() {
    let theme = Theme::dark();
    let markdown = "```rust\nlet x = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaa\";\n```";
    let lines = render_markdown(markdown, 20, &theme);
    assert!(lines.len() > 1);
    assert_fits(&lines, 20);
    for line in &lines {
        assert_eq!(line.style.bg, theme.code_block.bg);
        assert_eq!(line.spans[0].content, "  ");
    }
}

#[test]
fn fenced_code_does_not_parse_markdown_inside() {
    let theme = Theme::dark();
    let lines = render_markdown("```\n**not bold** # not heading\n```", 80, &theme);
    assert_eq!(lines_to_text(&lines), "  **not bold** # not heading");
    assert!(lines[0].spans.iter().all(|span| {
        !span.style.add_modifier.contains(Modifier::BOLD) && span.style.fg != theme.accent.fg
    }));
}

#[test]
fn indented_code_blocks_render_as_plain_code() {
    let theme = Theme::dark();
    let lines = render_markdown("    let x = 1;\n    let y = 2;", 80, &theme);
    assert_eq!(lines_to_text(&lines), "  let x = 1;\n  let y = 2;");
    for line in &lines {
        assert_eq!(line.style, theme.code_block);
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.bg == theme.code_block.bg)
        );
    }
}

#[test]
fn unclosed_code_fence_renders_without_panic() {
    let theme = Theme::dark();
    let lines = render_markdown("```rust\nfn main() {}", 80, &theme);
    assert_eq!(lines_to_text(&lines), "  fn main() {}");
    assert_eq!(lines[0].style.bg, theme.code_block.bg);
}

#[test]
fn block_quotes_prefix_and_style_dim() {
    let theme = Theme::dark();
    let lines = render_markdown("> quoted text", 40, &theme);
    assert_eq!(lines_to_text(&lines), "│ quoted text");
    assert_eq!(lines[0].spans[0].content, "│ ");
    assert_eq!(lines[0].spans[0].style.fg, theme.dim.fg);
    assert_eq!(style_with_text(&lines, "quoted").fg, theme.dim.fg);

    let wrapped = render_markdown("> one two three four", 10, &theme);
    for line in &wrapped {
        assert_eq!(line.spans[0].content, "│ ");
    }
    assert_fits(&wrapped, 10);

    let nested = render_markdown("> > deep", 40, &theme);
    assert_eq!(lines_to_text(&nested), "│ │ deep");
}

#[test]
fn horizontal_rule_is_dim_and_width_bounded() {
    let theme = Theme::dark();
    let lines = render_markdown("above\n\n---\n\nbelow", 12, &theme);
    assert_eq!(
        lines_to_text(&lines),
        format!("above\n\n{}\n\nbelow", "─".repeat(12))
    );
    let rule = lines
        .iter()
        .find(|line| line_text(line) == "─".repeat(12))
        .expect("rule line");
    assert_eq!(rule.style.fg, theme.dim.fg);
}

#[test]
fn table_fits_renders_aligned_columns_and_dim_separator() {
    let theme = Theme::dark();
    let markdown = "| Name | Age |\n| --- | --- |\n| Alice | 30 |\n| Bob | 7 |";
    let lines = render_markdown(markdown, 40, &theme);
    assert_eq!(lines.len(), 4);
    assert_eq!(
        lines_to_text(&lines),
        "Name   Age\n\
         ─────  ───\n\
         Alice  30 \n\
         Bob    7  "
    );
    let header_style = style_with_text(&lines, "Name");
    assert_eq!(header_style.fg, theme.accent.fg);
    let separator = &lines[1];
    assert!(
        separator
            .spans
            .iter()
            .all(|span| span.style.fg == theme.dim.fg)
    );
    assert_no_control(&lines);
}

#[test]
fn table_narrow_falls_back_to_wrapped_pipe_rows() {
    let theme = Theme::dark();
    let markdown = "| First column | Second column |\n| --- | --- |\n| alpha value | beta value |";
    let lines = render_markdown(markdown, 16, &theme);
    assert_fits(&lines, 16);
    let text = lines_to_text(&lines);
    assert!(text.contains("First"));
    assert!(text.contains("Second"));
    assert!(text.contains('|'));
    assert!(text.contains("alpha"));
    assert!(text.contains("beta"));
    let header_cells = style_with_text(&lines, "First");
    assert_eq!(header_cells.fg, theme.accent.fg);
    assert!(
        lines
            .iter()
            .any(|line| { line_text(line) == "─".repeat(16) && line.style.fg == theme.dim.fg })
    );
}

#[test]
fn table_with_inline_markup_uses_styled_cells() {
    let theme = Theme::dark();
    let markdown = "| Key | Value |\n| --- | --- |\n| `k` | **v** |";
    let lines = render_markdown(markdown, 40, &theme);
    assert_eq!(lines.len(), 3);
    let text = lines_to_text(&lines);
    assert!(text.contains("`k`") || text.contains("k"));
    let key_span = lines[2]
        .spans
        .iter()
        .find(|span| span.content.as_ref() == "k")
        .expect("inline code cell");
    assert_eq!(key_span.style, theme.code_inline);
}

#[test]
fn malformed_markdown_never_panics() {
    let theme = Theme::dark();
    let cases = [
        "**unclosed emphasis",
        "[dangling link](",
        "```unclosed fence",
        "~~~\nunclosed tilde",
        "| broken | table\n| only | header",
        "> ",
        "- ",
        "1. ",
        "#",
        "***",
        "<div>unclosed html",
        "![](broken",
        "text with | pipes | in paragraph",
        "\u{0}\u{1b}[31m",
    ];
    for case in cases {
        let lines = render_markdown(case, 30, &theme);
        assert_fits(&lines, 30);
        assert_no_control(&lines);
    }
}

#[test]
fn cjk_paragraphs_wrap_by_display_width() {
    let theme = Theme::dark();
    let text = "你好世界这是一个测试";
    let lines = render_markdown(text, 8, &theme);
    assert!(lines.len() > 1);
    assert!(max_line_width(&lines) <= 8);
    let rejoined: String = lines.iter().map(line_text).collect();
    assert_eq!(rejoined, text);
}

#[test]
fn text_is_sanitized_everywhere() {
    let theme = Theme::dark();
    let markdown = "para \x1b[31mred\x1b[0m \x1b]0;title\x07\n\n\
                    > quote \x1b[2J\n\n\
                    `code \x1b[31m`\n\n\
                    [link \x1b[31mtext](https://e\x1b[0mx.com)\n\n\
                    | a\x1b[31m | b |\n| --- | --- |\n| c\x1b[0m | d |\n\n\
                    ```\ncode \x1b[31m\n```";
    let lines = render_markdown(markdown, 60, &theme);
    assert_no_control(&lines);
    let text = lines_to_text(&lines);
    assert!(text.contains("para red"));
    assert!(text.contains("link text"));
}

#[test]
fn empty_and_whitespace_documents_render_no_lines() {
    let theme = Theme::dark();
    assert!(render_markdown("", 40, &theme).is_empty());
    assert!(render_markdown("  \n\t\n   ", 40, &theme).is_empty());
}

#[test]
fn html_is_rendered_dim_and_sanitized() {
    let theme = Theme::dark();
    let lines = render_markdown("a <span>b</span> c", 40, &theme);
    assert_eq!(lines_to_text(&lines), "a <span>b</span> c");
    assert_eq!(style_with_text(&lines, "<span>").fg, theme.dim.fg);
    assert_eq!(style_with_text(&lines, "b").fg, theme.base.fg);

    let block = render_markdown("<div>\nraw\n</div>", 40, &theme);
    assert_eq!(lines_to_text(&block), "<div>\nraw\n</div>");
    assert!(
        block
            .iter()
            .all(|line| { line.spans.iter().all(|span| span.style.fg == theme.dim.fg) })
    );
}

#[test]
fn blocks_are_separated_by_single_blank_line() {
    let theme = Theme::dark();
    let lines = render_markdown("# Title\n\nParagraph\n\n- item", 40, &theme);
    assert_eq!(lines_to_text(&lines), "Title\n\nParagraph\n\n• item");
    let spacer: Vec<Span> = Vec::new();
    assert_eq!(lines[1].spans, spacer);
}

#[test]
fn empty_list_item_renders_prefix_line() {
    let theme = Theme::dark();
    let lines = render_markdown("- a\n-\n- c", 40, &theme);
    assert_eq!(lines_to_text(&lines), "• a\n• \n• c");
}

#[test]
fn styles_are_stable_for_light_theme() {
    let light = Theme::light();
    let lines = render_markdown("# Heading\n\n`code` and [link](https://x.test)", 60, &light);
    assert_eq!(style_with_text(&lines, "Heading").fg, light.accent.fg);
    assert_eq!(style_with_text(&lines, "code"), light.code_inline);
    assert_eq!(style_with_text(&lines, "link").fg, light.link.fg);
}

#[test]
fn representative_document_snapshot() {
    let theme = Theme::dark();
    let markdown = "\
# Release notes

Ship *markdown* **rendering** with `inline code` and [docs](https://example.com/docs).

- first item
- second item with a longer description that wraps
  - nested item
- [x] finished task

> quoted remark that wraps across the width

```rust
fn main() {
    println!(\"hello\");
}
```

| Key | Value |
| --- | --- |
| alpha | 1 |
";
    let lines = render_markdown(markdown, 40, &theme);
    assert_fits(&lines, 40);
    insta::assert_snapshot!("representative_document", lines_to_text(&lines));
}

#[test]
fn narrow_representative_document_snapshot() {
    let theme = Theme::dark();
    let markdown = "\
## Narrow view

Paragraph with several words that wraps.

1. ordered item
2. second ordered item

| Column One | Column Two |
| --- | --- |
| value one | value two |

> quote text here
";
    let lines = render_markdown(markdown, 20, &theme);
    assert_fits(&lines, 20);
    insta::assert_snapshot!("narrow_document", lines_to_text(&lines));
}
