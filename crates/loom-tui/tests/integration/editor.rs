use crossterm::event::KeyModifiers;
use loom_tui::editor::{MAX_HISTORY, MAX_UNDO, PASTE_MAX_CHARS, PASTE_MAX_NEWLINES};
use loom_tui::{Atom, Editor, KeyStroke, PasteBlock, paste_label};

fn plain_set(text: &str) -> Editor {
    let mut editor = Editor::new();
    editor.set_text(text);
    editor
}

#[test]
fn insert_backspace_delete_and_cursor_bounds() {
    let mut editor = Editor::new();
    assert!(editor.is_empty());
    assert!(editor.text_is_empty());
    assert_eq!(editor.cursor(), 0);
    assert!(!editor.backspace());
    assert!(!editor.delete());

    editor.insert_str("abc");
    assert_eq!(editor.expanded_text(), "abc");
    assert_eq!(editor.cursor(), 3);
    assert!(!editor.is_empty());
    assert!(editor.backspace());
    assert_eq!(editor.expanded_text(), "ab");
    assert_eq!(editor.cursor(), 2);

    assert!(editor.move_left());
    assert_eq!(editor.cursor(), 1);
    assert!(editor.delete());
    assert_eq!(editor.expanded_text(), "a");
    assert_eq!(editor.cursor(), 1);
    assert!(!editor.delete());
    assert!(!editor.move_right());
    assert!(editor.move_left());
    assert!(!editor.move_left());
}

#[test]
fn insert_char_handles_printable_newline_and_controls() {
    let mut editor = Editor::new();
    editor.insert_char('A');
    editor.insert_char('b');
    editor.insert_char('\n');
    editor.insert_char('c');
    assert_eq!(editor.expanded_text(), "Ab\nc");
    assert_eq!(editor.atoms().len(), 4);
    assert_eq!(editor.atoms()[2], Atom::Text("\n".to_string()));

    // Tabs sanitize to four spaces; other controls are dropped.
    let mut tabbed = Editor::new();
    tabbed.insert_char('\t');
    assert_eq!(tabbed.expanded_text(), "    ");
    tabbed.insert_char('\x07');
    tabbed.insert_char('\u{1b}');
    assert_eq!(tabbed.expanded_text(), "    ");
    tabbed.insert_str("x\x00y\x1b[31mz\x1b[0m");
    assert_eq!(tabbed.expanded_text(), "    xyz");
}

#[test]
fn grapheme_atoms_stay_whole() {
    let mut editor = Editor::new();
    editor.insert_str("你好👨‍👩‍👧‍👦e\u{301}");
    assert_eq!(editor.atoms().len(), 4);

    assert!(editor.backspace());
    assert_eq!(editor.expanded_text(), "你好👨‍👩‍👧‍👦");
    assert_eq!(editor.cursor(), 3);

    // Moving left crosses the ZWJ emoji as one atom and delete removes it.
    assert!(editor.move_left());
    assert!(editor.delete());
    assert_eq!(editor.expanded_text(), "你好");
    assert_eq!(editor.atoms().len(), 2);
}

#[test]
fn paste_threshold_boundaries() {
    let mut editor = Editor::new();
    let three_newlines = "a\nb\nc\nd";
    assert_eq!(three_newlines.matches('\n').count(), PASTE_MAX_NEWLINES);
    editor.insert_str(three_newlines);
    assert!(editor_atoms_are_text(&editor));

    let mut editor = Editor::new();
    let exact_chars = "x".repeat(PASTE_MAX_CHARS);
    editor.insert_str(&exact_chars);
    assert!(editor_atoms_are_text(&editor));

    let mut editor = Editor::new();
    let four_newlines = "a\nb\nc\nd\ne";
    editor.insert_str(four_newlines);
    assert_eq!(editor.atoms().len(), 1);
    match &editor.atoms()[0] {
        Atom::Paste(paste) => {
            assert_eq!(paste.id, 1);
            assert_eq!(paste.label, "[paste #1 +4 lines]");
            assert_eq!(paste.content, four_newlines);
        }
        other => panic!("expected paste atom, got {other:?}"),
    }

    let mut editor = Editor::new();
    let long_line = "y".repeat(PASTE_MAX_CHARS + 1);
    editor.insert_str(&long_line);
    assert_eq!(editor.atoms().len(), 1);
    match &editor.atoms()[0] {
        Atom::Paste(paste) => {
            assert_eq!(paste.id, 1);
            assert_eq!(paste.label, "[paste #1 401 chars]");
        }
        other => panic!("expected paste atom, got {other:?}"),
    }
}

fn editor_atoms_are_text(editor: &Editor) -> bool {
    editor
        .atoms()
        .iter()
        .all(|atom| matches!(atom, Atom::Text(_)))
}

#[test]
fn paste_label_pluralization() {
    assert_eq!(paste_label(3, "a\nb"), "[paste #3 +1 line]");
    assert_eq!(paste_label(3, "a\nb\nc"), "[paste #3 +2 lines]");
    assert_eq!(paste_label(4, "x"), "[paste #4 1 char]");
    assert_eq!(paste_label(4, "xy"), "[paste #4 2 chars]");
    let block = PasteBlock::new(7, "a\tb");
    assert_eq!(block.content, "a    b");
    assert_eq!(block.label, "[paste #7 6 chars]");
}

#[test]
fn paste_atoms_are_atomic_and_ids_increment() {
    let mut editor = Editor::new();
    let first = "z".repeat(401);
    let second = "a\nb\nc\nd\ne";
    editor.insert_str(&first);
    editor.insert_str(second);
    assert_eq!(editor.atoms().len(), 2);
    assert_eq!(
        editor.display_text(),
        "[paste #1 401 chars][paste #2 +4 lines]"
    );
    assert_eq!(editor.expanded_text(), format!("{first}{second}"));
    assert!(!editor.is_empty());

    // Navigation treats each paste as one atom.
    assert!(editor.move_left());
    assert_eq!(editor.cursor(), 1);
    editor.move_left();
    assert_eq!(editor.cursor(), 0);
    assert!(editor.move_right());
    assert_eq!(editor.cursor(), 1);

    // Delete removes the whole following paste atom.
    assert!(editor.delete());
    assert_eq!(editor.atoms().len(), 1);
    assert_eq!(editor.expanded_text(), first);
    // Backspace removes the whole preceding paste atom.
    assert!(editor.backspace());
    assert!(editor.is_empty());
    assert_eq!(editor.expanded_text(), "");
}

#[test]
fn undo_does_not_reuse_paste_ids() {
    let mut editor = Editor::new();
    editor.insert_str(&"q".repeat(401));
    assert!(editor.undo());
    assert!(editor.is_empty());
    editor.insert_str(&"r".repeat(401));
    match &editor.atoms()[0] {
        Atom::Paste(paste) => {
            assert_eq!(paste.id, 2);
            assert_eq!(paste.label, "[paste #2 401 chars]");
        }
        other => panic!("expected paste atom, got {other:?}"),
    }
}

#[test]
fn sanitization_strips_escapes_controls_and_expands_tabs() {
    let mut editor = Editor::new();
    editor.insert_str("a\tb\x1b[31mred\x1b[0m\x00\x07c\r\nd");
    assert_eq!(editor.expanded_text(), "a    bredc\nd");
    assert_eq!(editor.display_text(), "a    bredc\nd");
    assert!(!editor.expanded_text().contains('\u{1b}'));
}

#[test]
fn logical_line_navigation_and_home_end() {
    let mut editor = plain_set("ab\ncd\nef");
    assert_eq!(editor.cursor(), 8);
    assert_eq!(editor.line_start(), 6);
    assert_eq!(editor.line_end(), 8);
    assert!(!editor.move_end());
    assert!(editor.move_home());
    assert_eq!(editor.cursor(), 6);
    assert!(!editor.move_home());

    assert!(editor.move_right());
    assert!(editor.move_right());
    assert_eq!(editor.cursor(), 8);
    assert!(editor.move_up(80));
    // Up preserves column 2 on "cd", landing at its end.
    assert_eq!(editor.cursor(), 5);
    assert_eq!(editor.line_start(), 3);
    assert_eq!(editor.line_end(), 5);
    assert!(editor.move_up(80));
    assert_eq!(editor.cursor(), 2);
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor(), 5);
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor(), 8);
    assert!(!editor.move_down(80));

    editor.move_home();
    assert_eq!(editor.cursor(), 6);
    assert_eq!(editor.line_start(), 6);
    assert!(editor.move_left());
    assert_eq!(editor.cursor(), 5); // before the newline atom
    editor.move_home();
    assert_eq!(editor.cursor(), 3);
}

#[test]
fn visual_up_down_wraps_and_clamps_columns() {
    // Width 4 wraps "abcdefgh" into "abcd" / "efgh".
    let mut editor = plain_set("abcdefgh");
    assert_eq!(editor.cursor_position(4), (1, 3));
    assert!(editor.move_up(4));
    assert_eq!(editor.cursor(), 3);
    assert_eq!(editor.cursor_position(4), (0, 3));
    assert!(!editor.move_up(4));

    editor.set_text("abcdefgh");
    // Cursor between e and f: row 1, column 1.
    for _ in 0..3 {
        editor.move_left();
    }
    assert_eq!(editor.cursor(), 5);
    assert_eq!(editor.cursor_position(4), (1, 1));
    assert!(editor.move_up(4));
    assert_eq!(editor.cursor(), 1);
    assert!(editor.move_down(4));
    assert_eq!(editor.cursor(), 5);

    // Clamp to a shorter line when moving down.
    let mut editor = plain_set("abcdef\nxy");
    assert_eq!(editor.cursor(), 9);
    assert_eq!(editor.cursor_position(80), (1, 2));
    assert!(editor.move_up(80));
    assert_eq!(editor.cursor(), 2);
    assert_eq!(editor.cursor_position(80), (0, 2));
    assert!(editor.move_end());
    assert_eq!(editor.cursor(), 6);
    assert_eq!(editor.cursor_position(80), (0, 6));
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor(), 9);
    assert_eq!(editor.cursor_position(80), (1, 2));
    assert!(!editor.move_down(80));
}

#[test]
fn wide_graphemes_wrap_to_next_row() {
    let mut editor = plain_set("ab你好");
    // Row 0 fits "ab你" (4 cells), row 1 holds "好".
    let layout = editor.layout(4);
    assert_eq!(layout.rows.len(), 2);
    assert_eq!(editor.cursor(), 4);
    assert_eq!(editor.cursor_position(4), (1, 2));
    assert!(editor.move_left());
    assert_eq!(editor.cursor_position(4), (1, 0));
    assert!(editor.move_up(4));
    assert_eq!(editor.cursor(), 0);

    // A wide grapheme wider than the row still emits on its own row.
    let editor = plain_set("你");
    let layout = editor.layout(1);
    assert_eq!(layout.rows.len(), 1);
    assert_eq!(layout.rows[0].cells[0].text, "你");
    assert_eq!(layout.rows[0].cells[0].width, 2);
}

#[test]
fn cursor_positions_at_wrap_boundaries_and_end() {
    // Exactly full row with no following atom caps at the last cell.
    let editor = plain_set("abcd");
    assert_eq!(editor.cursor_position(4), (0, 3));

    // Full row with a following atom reports the next row col 0.
    let mut editor = plain_set("abcde");
    editor.move_left();
    assert_eq!(editor.cursor(), 4);
    assert_eq!(editor.cursor_position(4), (1, 0));
    assert!(editor.move_right());
    assert_eq!(editor.cursor(), 5);
    assert_eq!(editor.cursor_position(4), (1, 1));

    // Newline boundaries: cursor before a newline stays at line end.
    let mut editor = plain_set("ab\ncd");
    assert_eq!(editor.cursor_position(10), (1, 2));
    editor.move_home();
    editor.move_left();
    assert_eq!(editor.cursor(), 2);
    assert_eq!(editor.cursor_position(10), (0, 2));
    // Full row before a newline caps to the last visible column.
    assert_eq!(editor.cursor_position(2), (0, 1));

    // Empty document and trailing newline rows.
    assert_eq!(Editor::new().cursor_position(10), (0, 0));
    let mut editor = plain_set("a");
    editor.newline();
    assert_eq!(editor.cursor_position(10), (1, 0));
    let layout = editor.layout(10);
    assert_eq!(layout.rows.len(), 2);
}

#[test]
fn kill_and_yank_line_operations() {
    let mut editor = plain_set("hello world\nsecond");
    // Cursor at end of "second"; home then move right 3.
    editor.move_home();
    for _ in 0..3 {
        editor.move_right();
    }
    assert!(editor.kill_to_end_of_line());
    assert_eq!(editor.expanded_text(), "hello world\nsec");
    assert_eq!(editor.kill_buffer(), "ond");
    assert!(!editor.kill_to_end_of_line());
    assert!(editor.yank());
    assert_eq!(editor.expanded_text(), "hello world\nsecond");
    assert_eq!(editor.cursor(), 18);

    // Ctrl+K at end of a non-final line kills the newline.
    let mut editor = plain_set("ab\ncd");
    editor.move_home();
    editor.move_left();
    assert_eq!(editor.cursor(), 2);
    assert!(editor.kill_to_end_of_line());
    assert_eq!(editor.expanded_text(), "abcd");
    assert_eq!(editor.kill_buffer(), "\n");

    // Ctrl+U kills to logical line start only.
    let mut editor = plain_set("one\ntwo three");
    for _ in 0..3 {
        editor.move_left();
    }
    assert_eq!(editor.cursor(), 10);
    assert!(editor.kill_to_start_of_line());
    assert_eq!(editor.expanded_text(), "one\nree");
    assert_eq!(editor.cursor(), 4);
    assert_eq!(editor.kill_buffer(), "two th");
    assert!(!editor.kill_to_start_of_line());

    // Last kill replaces the buffer; yank inserts the replacement.
    let mut editor = plain_set("abc\ndef");
    editor.kill_to_start_of_line();
    assert_eq!(editor.kill_buffer(), "def");
    assert!(editor.move_left());
    assert!(editor.move_home());
    assert!(editor.kill_to_end_of_line());
    assert_eq!(editor.kill_buffer(), "abc");
    assert!(editor.yank());
    assert_eq!(editor.expanded_text(), "abc\n");

    // Multiline kill buffers (from a paste atom) yank as multiline text.
    let mut editor = Editor::new();
    let multiline = "a\nb\nc\nd\ne";
    editor.insert_str(multiline);
    editor.move_left();
    assert!(editor.kill_to_end_of_line());
    assert_eq!(editor.kill_buffer(), multiline);
    assert!(editor.is_empty());
    assert!(editor.yank());
    assert_eq!(editor.expanded_text(), multiline);
}

#[test]
fn kill_prev_word_handles_spaces_newlines_and_paste_atoms() {
    let mut editor = plain_set("foo   bar");
    assert!(editor.kill_prev_word());
    assert_eq!(editor.expanded_text(), "foo   ");
    assert_eq!(editor.kill_buffer(), "bar");
    assert_eq!(editor.cursor(), 6);
    // Consecutive backward kills prepend into the same kill-ring entry.
    assert!(editor.kill_prev_word());
    assert_eq!(editor.expanded_text(), "");
    assert_eq!(editor.kill_buffer(), "foo   bar");

    let mut editor = plain_set("one\ntwo");
    assert!(editor.kill_prev_word());
    assert_eq!(editor.expanded_text(), "one\n");
    // Stopping at a newline even when it is the only preceding atom.
    assert!(!editor.kill_prev_word());

    let mut editor = Editor::new();
    editor.insert_str(&"p".repeat(401));
    assert!(editor.kill_prev_word());
    assert!(editor.is_empty());
    assert_eq!(editor.kill_buffer(), "p".repeat(401));
    assert!(editor.yank());
    assert_eq!(editor.atoms().len(), 1);
    assert!(editor.backspace());
    assert!(editor.is_empty());
}

#[test]
fn undo_coalesces_typed_characters_and_breaks_on_moves_and_edits() {
    let mut editor = Editor::new();
    for ch in "abc".chars() {
        editor.insert_char(ch);
    }
    assert!(editor.undo());
    assert!(editor.is_empty());
    assert_eq!(editor.cursor(), 0);
    assert!(editor.redo());
    assert_eq!(editor.expanded_text(), "abc");

    let mut editor = Editor::new();
    editor.insert_char('a');
    editor.insert_char('b');
    editor.move_left();
    editor.insert_char('X');
    assert_eq!(editor.expanded_text(), "aXb");
    assert!(editor.undo());
    assert_eq!(editor.expanded_text(), "ab");
    assert!(editor.undo());
    assert!(editor.is_empty());
    assert!(!editor.undo());

    let mut editor = Editor::new();
    editor.insert_char('a');
    editor.insert_char('b');
    editor.newline();
    editor.insert_char('c');
    editor.insert_char('d');
    assert!(editor.undo());
    assert_eq!(editor.expanded_text(), "ab\n");
    assert!(editor.undo());
    assert_eq!(editor.expanded_text(), "ab");
    assert!(editor.undo());
    assert_eq!(editor.expanded_text(), "");
}

#[test]
fn redo_clears_on_new_edit_and_undo_cap_holds() {
    let mut editor = Editor::new();
    editor.insert_char('a');
    assert!(editor.undo());
    editor.insert_char('b');
    assert!(!editor.redo());
    assert_eq!(editor.expanded_text(), "b");

    let mut editor = Editor::new();
    for _ in 0..(MAX_UNDO + 5) {
        editor.insert_str("x");
    }
    let mut undone = 0;
    while editor.undo() {
        undone += 1;
    }
    assert_eq!(undone, MAX_UNDO);
    assert_eq!(editor.expanded_text(), "xxxxx");
    let mut redone = 0;
    while editor.redo() {
        redone += 1;
    }
    assert_eq!(redone, MAX_UNDO);
    assert_eq!(editor.expanded_text(), "x".repeat(MAX_UNDO + 5));
}

#[test]
fn set_text_and_clear_reset_state() {
    let mut editor = Editor::new();
    editor.insert_str("hello");
    editor.set_text("a\tb");
    assert_eq!(editor.expanded_text(), "a    b");
    assert_eq!(editor.cursor(), 6);
    assert!(!editor.undo());
    assert!(!editor.redo());

    // set_text keeps the paste id counter and kill buffer.
    let mut editor = Editor::new();
    editor.insert_str(&"k".repeat(401));
    editor.kill_to_start_of_line();
    editor.set_text("abc");
    editor.insert_str(&"m".repeat(401));
    match editor.atoms().last() {
        Some(Atom::Paste(paste)) => assert_eq!(paste.id, 2),
        other => panic!("expected paste atom, got {other:?}"),
    }
    assert_eq!(editor.kill_buffer(), "k".repeat(401));

    // clear empties text and cursor, keeps kill buffer, and is undoable.
    let mut editor = Editor::new();
    editor.insert_str("payload");
    editor.kill_to_start_of_line();
    editor.insert_str("keep");
    editor.clear();
    assert!(editor.is_empty());
    assert_eq!(editor.cursor(), 0);
    assert_eq!(editor.kill_buffer(), "payload");
    assert!(editor.undo());
    assert_eq!(editor.expanded_text(), "keep");
}

#[test]
fn history_recall_draft_dedupe_and_cap() {
    let mut composer = loom_tui::Composer::new();
    composer.insert_str("draft text");
    assert!(!composer.history_prev());
    assert!(!composer.history_next());

    composer.push_history("first");
    composer.push_history("first");
    composer.push_history("second");
    assert_eq!(
        composer
            .history()
            .iter()
            .map(loom_tui::HistoryEntry::plain_text)
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    composer.set_text("draft text");

    assert!(composer.history_prev());
    assert_eq!(composer.expanded_text(), "second");
    assert_eq!(composer.history_index(), Some(1));
    assert!(composer.history_prev());
    assert_eq!(composer.expanded_text(), "first");
    assert!(!composer.history_prev());
    assert!(composer.history_next());
    assert_eq!(composer.expanded_text(), "second");
    assert!(composer.history_next());
    assert_eq!(composer.expanded_text(), "draft text");
    assert_eq!(composer.history_index(), None);
    assert!(!composer.history_next());

    // Editing a recalled entry exits history browsing so subsequent Up/Down
    // navigates lines instead of overwriting the edited draft.
    composer.set_text("draft text");
    assert!(composer.history_prev());
    assert_eq!(composer.expanded_text(), "second");
    composer.insert_char('!');
    assert_eq!(composer.expanded_text(), "second!");
    assert_eq!(composer.history_index(), None);
    assert!(!composer.history_next());
    assert_eq!(composer.expanded_text(), "second!");

    // Cap drops the oldest entries.
    let mut composer = loom_tui::Composer::new();
    for index in 0..(MAX_HISTORY + 5) {
        composer.push_history(&format!("item{index}"));
    }
    assert_eq!(composer.history().len(), MAX_HISTORY);
    assert_eq!(composer.history()[0].plain_text(), "item5");
    assert_eq!(
        composer.history()[MAX_HISTORY - 1].plain_text(),
        format!("item{}", MAX_HISTORY + 4)
    );
}

#[test]
fn history_recall_sanitizes_and_push_resets_browsing() {
    let mut composer = loom_tui::Composer::new();
    composer.push_history("a\x1b[31mred\x1b[0m");
    assert_eq!(composer.history().len(), 1);
    assert_eq!(composer.history()[0].plain_text(), "ared");
    assert!(composer.history_prev());
    assert_eq!(composer.expanded_text(), "ared");
    composer.push_history("next");
    assert_eq!(composer.history_index(), None);
    assert_eq!(composer.history().len(), 2);
}

#[test]
fn handle_edit_key_maps_printable_and_controls() {
    use crossterm::event::KeyCode;
    let mut editor = Editor::new();
    assert!(editor.handle_edit_key(KeyStroke::char('a'), 80));
    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::Char('B'), KeyModifiers::SHIFT), 80));
    assert_eq!(editor.expanded_text(), "aB");

    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::Left, KeyModifiers::NONE), 80));
    assert_eq!(editor.cursor(), 1);
    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::Right, KeyModifiers::NONE), 80));
    assert_eq!(editor.cursor(), 2);
    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::Home, KeyModifiers::NONE), 80));
    assert_eq!(editor.cursor(), 0);
    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::End, KeyModifiers::NONE), 80));
    assert_eq!(editor.cursor(), 2);
    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::Backspace, KeyModifiers::NONE), 80));
    assert_eq!(editor.expanded_text(), "a");
    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::Delete, KeyModifiers::NONE), 80));
    assert_eq!(editor.expanded_text(), "a");

    editor.set_text("one two");
    assert!(editor.handle_edit_key(KeyStroke::ctrl('w'), 80));
    assert_eq!(editor.expanded_text(), "one ");
    assert!(editor.handle_edit_key(KeyStroke::ctrl('k'), 80));
    assert_eq!(editor.expanded_text(), "one ");
    assert!(editor.handle_edit_key(KeyStroke::ctrl('y'), 80));
    assert_eq!(editor.expanded_text(), "one two");
    assert!(editor.handle_edit_key(KeyStroke::ctrl('u'), 80));
    assert_eq!(editor.expanded_text(), "");
    assert!(editor.handle_edit_key(KeyStroke::ctrl('y'), 80));
    assert_eq!(editor.expanded_text(), "one two");

    assert!(editor.handle_edit_key(KeyStroke::ctrl('z'), 80));
    assert_eq!(editor.expanded_text(), "");
    assert!(editor.handle_edit_key(
        KeyStroke::new(
            KeyCode::Char('Z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        ),
        80
    ));
    assert_eq!(editor.expanded_text(), "one two");
    assert!(editor.handle_edit_key(KeyStroke::ctrl('z'), 80));
    assert!(editor.handle_edit_key(
        KeyStroke::new(
            KeyCode::Char('z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        ),
        80
    ));
    assert_eq!(editor.expanded_text(), "one two");

    // Unhandled app-level keys return false and leave text untouched.
    for code in [
        KeyCode::Enter,
        KeyCode::Tab,
        KeyCode::Esc,
        KeyCode::Char('c'),
        KeyCode::Char('d'),
        KeyCode::Char('o'),
        KeyCode::Char('t'),
    ] {
        let modifiers = match code {
            KeyCode::Char(_) => KeyModifiers::CONTROL,
            _ => KeyModifiers::NONE,
        };
        assert!(!editor.handle_edit_key(KeyStroke::new(code, modifiers), 80));
    }
    assert!(!editor.handle_edit_key(KeyStroke::alt('x'), 80));
    assert_eq!(editor.expanded_text(), "one two");
}

#[test]
fn handle_edit_key_uses_width_for_vertical_movement() {
    use crossterm::event::KeyCode;
    let mut editor = plain_set("abcdefgh");
    assert_eq!(editor.cursor_position(4), (1, 3));
    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::Up, KeyModifiers::NONE), 4));
    assert_eq!(editor.cursor(), 3);
    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::Down, KeyModifiers::NONE), 4));
    assert_eq!(editor.cursor(), 7);
}

#[test]
fn replace_range_preserves_paste_atoms_and_undoes_once() {
    let mut editor = Editor::new();
    editor.insert_str("before ");
    editor.insert_str("a\nb\nc\nd\ne");
    assert!(
        editor
            .atoms()
            .iter()
            .any(|atom| matches!(atom, Atom::Paste(_)))
    );
    editor.insert_str(" @qu tail");
    let original = editor.expanded_text();
    let at = editor
        .atoms()
        .iter()
        .position(|atom| matches!(atom, Atom::Text(text) if text == "@"))
        .expect("@ atom");
    assert!(editor.replace_range(at, at + 3, "@path/x.rs "));
    assert_eq!(
        editor.expanded_text(),
        original.replacen("@qu", "@path/x.rs ", 1)
    );
    assert_eq!(editor.cursor(), at + "@path/x.rs ".chars().count());
    assert!(
        editor
            .atoms()
            .iter()
            .any(|atom| matches!(atom, Atom::Paste(_)))
    );

    assert!(editor.undo());
    assert_eq!(editor.expanded_text(), original);
    assert!(
        editor
            .atoms()
            .iter()
            .any(|atom| matches!(atom, Atom::Paste(_)))
    );
    let len = editor.atoms().len();
    assert!(editor.replace_range(len, len + 5, "X"));
    assert_eq!(editor.expanded_text(), format!("{original}X"));
}
