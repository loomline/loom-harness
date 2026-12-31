mod common;

use common::line_text;
use loom_tui::{Composer, Editor, KeyStroke, Theme};

fn composer_with(text: &str) -> Composer {
    let mut composer = Composer::new();
    composer.set_text(text);
    composer
}

#[test]
fn empty_render_is_one_line_with_cursor_at_origin() {
    let theme = Theme::dark();
    for width in [0, 1, 10, 80] {
        let render = Editor::new().render(width, &theme);
        assert_eq!(render.lines.len(), 1);
        assert_eq!(line_text(&render.lines[0]), "");
        assert_eq!((render.cursor_row, render.cursor_col), (0, 0));
        assert_eq!(render.lines[0].style, theme.base);
    }
}

#[test]
fn render_hard_wraps_and_uses_base_style() {
    let theme = Theme::dark();
    let render = composer_with("abcde").render(4, &theme);
    assert_eq!(render.lines.len(), 2);
    assert_eq!(line_text(&render.lines[0]), "abcd");
    assert_eq!(line_text(&render.lines[1]), "e");
    assert_eq!((render.cursor_row, render.cursor_col), (1, 1));
    for line in &render.lines {
        for span in &line.spans {
            assert_eq!(span.style, theme.base);
        }
    }

    // Wrapping breaks at word boundaries when a word fits on the next row.
    let render = composer_with("hello world").render(5, &theme);
    let texts: Vec<String> = render.lines.iter().map(line_text).collect();
    assert_eq!(texts, ["hello", " ", "world"]);
}

#[test]
fn render_multiline_and_empty_rows() {
    let theme = Theme::dark();
    let render = composer_with("a\n\nb").render(10, &theme);
    let texts: Vec<String> = render.lines.iter().map(line_text).collect();
    assert_eq!(texts, ["a", "", "b"]);
    assert_eq!((render.cursor_row, render.cursor_col), (2, 1));

    let render = composer_with("a\n").render(10, &theme);
    let texts: Vec<String> = render.lines.iter().map(line_text).collect();
    assert_eq!(texts, ["a", ""]);
    assert_eq!((render.cursor_row, render.cursor_col), (1, 0));
}

#[test]
fn render_cursor_positions_stay_inside_lines() {
    let theme = Theme::dark();
    let docs = [
        "",
        "a",
        "abcd",
        "abcde",
        "ab\ncd",
        "a\n\nb",
        "a\n",
        "你好",
        "ab你好",
        "👨‍👩‍👧‍👦👨‍👩‍👧‍👦",
        "e\u{301}x",
    ];
    for doc in docs {
        for width in 0..=6 {
            let mut editor = Editor::new();
            editor.set_text(doc);
            let total = editor.atoms().len();
            for cursor in 0..=total {
                while editor.cursor() > cursor {
                    editor.move_left();
                }
                while editor.cursor() < cursor {
                    editor.move_right();
                }
                let render = editor.render(width, &theme);
                assert!(!render.lines.is_empty());
                assert!(
                    usize::from(render.cursor_row) < render.lines.len(),
                    "row out of range for {doc:?} width {width} cursor {cursor}"
                );
                assert!(
                    usize::from(render.cursor_col) < width.max(1),
                    "col out of range for {doc:?} width {width} cursor {cursor}"
                );
                let position = editor.cursor_position(width);
                assert_eq!(
                    (
                        usize::from(render.cursor_row),
                        usize::from(render.cursor_col)
                    ),
                    position
                );
            }
        }
    }
}

#[test]
fn render_wide_and_zwj_graphemes_never_split() {
    let theme = Theme::dark();
    let mut composer = composer_with("a你b");
    let render = composer.render(3, &theme);
    let texts: Vec<String> = render.lines.iter().map(line_text).collect();
    assert_eq!(texts, ["a你", "b"]);
    // Cursor at end; before "b" lands on the wrapped row col 0.
    assert_eq!((render.cursor_row, render.cursor_col), (1, 1));
    composer.editor_mut().move_left();
    let render = composer.render(3, &theme);
    assert_eq!((render.cursor_row, render.cursor_col), (1, 0));

    let render = composer_with("👨‍👩‍👧‍👦👨‍👩‍👧‍👦").render(2, &theme);
    let texts: Vec<String> = render.lines.iter().map(line_text).collect();
    assert_eq!(texts, ["👨‍👩‍👧‍👦", "👨‍👩‍👧‍👦"]);
    assert_eq!(render.lines.len(), 2);
    // Full row at end caps to the last cell column.
    assert_eq!((render.cursor_row, render.cursor_col), (1, 1));
}

#[test]
fn render_paste_labels_on_their_own_row_with_tool_style() {
    let theme = Theme::dark();
    let mut composer = Composer::new();
    composer.insert_str("pre ");
    composer.insert_str(&"x".repeat(401));
    composer.insert_str("post");
    let render = composer.render(10, &theme);
    let texts: Vec<String> = render.lines.iter().map(line_text).collect();
    assert_eq!(texts, ["pre ", "[paste #1 401 chars]", "post"]);
    assert_eq!(render.lines[0].spans[0].style, theme.base);
    assert_eq!(render.lines[1].spans.len(), 1);
    assert_eq!(render.lines[1].spans[0].style, theme.tool);
    assert_eq!(render.lines[2].spans[0].style, theme.base);
    assert_eq!((render.cursor_row, render.cursor_col), (2, 4));

    // A paste block alone renders on its row with a trailing cursor row.
    let mut composer = Composer::new();
    let multiline = "a\nb\nc\nd\ne";
    composer.insert_str(multiline);
    let render = composer.render(5, &theme);
    let texts: Vec<String> = render.lines.iter().map(line_text).collect();
    assert_eq!(texts, ["[paste #1 +4 lines]", ""]);
    assert_eq!((render.cursor_row, render.cursor_col), (1, 0));
    let layout = composer.layout(5);
    assert_eq!(layout.rows.len(), 2);
    assert_eq!(layout.rows[0].cells.len(), 1);
    assert_eq!(layout.rows[0].cells[0].text, "[paste #1 +4 lines]");
}

#[test]
fn paste_followed_by_newline_does_not_add_blank_row() {
    let theme = Theme::dark();
    let mut composer = Composer::new();
    composer.insert_str(&"x".repeat(401));
    composer.newline();
    composer.insert_str("post");
    let render = composer.render(10, &theme);
    let texts: Vec<String> = render.lines.iter().map(line_text).collect();
    assert_eq!(texts, ["[paste #1 401 chars]", "post"]);
    assert_eq!((render.cursor_row, render.cursor_col), (1, 4));

    let mut composer = Composer::new();
    composer.insert_str(&"x".repeat(401));
    composer.newline();
    let render = composer.render(10, &theme);
    let texts: Vec<String> = render.lines.iter().map(line_text).collect();
    assert_eq!(texts, ["[paste #1 401 chars]", ""]);
    assert_eq!((render.cursor_row, render.cursor_col), (1, 0));
}

#[test]
fn composer_delegates_editing_display_and_keys() {
    let mut composer = Composer::new();
    assert!(composer.is_empty());
    assert!(composer.text_is_empty());
    composer.insert_str("hi");
    assert!(composer.handle_edit_key(KeyStroke::char('!'), 80));
    assert_eq!(composer.expanded_text(), "hi!");
    assert_eq!(composer.display_text(), "hi!");
    assert_eq!(composer.cursor(), 3);
    assert!(composer.backspace());
    assert_eq!(composer.expanded_text(), "hi");
    assert!(composer.undo());
    assert_eq!(composer.expanded_text(), "hi!");
    assert!(composer.redo());
    assert_eq!(composer.expanded_text(), "hi");
    assert!(composer.undo());
    assert_eq!(composer.expanded_text(), "hi!");
    composer.insert_str(&"y".repeat(401));
    assert_eq!(composer.display_text(), "hi![paste #1 401 chars]");
    assert!(composer.expanded_text().starts_with("hi!yyy"));
    assert_eq!(composer.atoms().len(), 4);
    assert!(composer.kill_buffer().is_empty());
    composer.newline();
    composer.delete();
    composer.clear();
    assert!(composer.is_empty());
    assert_eq!(composer.cursor(), 0);
    assert!(composer.editor().is_empty());
}
