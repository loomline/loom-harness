use crossterm::event::{KeyCode, KeyModifiers};

use super::*;
use crate::input::KeyStroke;

fn new_editor(text: &str) -> Editor {
    let mut editor = Editor::new();
    editor.set_text(text);
    editor.set_cursor(0);
    editor
}

fn new_state() -> VimState {
    let mut state = VimState::default();
    state.set_enabled(true);
    state
}

fn key(code: KeyCode) -> KeyStroke {
    KeyStroke::new(code, KeyModifiers::NONE)
}

fn press_normal(state: &mut VimState, editor: &mut Editor, ch: char) {
    let outcome = state.handle_normal_key(key(KeyCode::Char(ch)), editor);
    assert!(outcome.handled, "key {ch:?} was not handled");
}

fn keys(state: &mut VimState, editor: &mut Editor, sequence: &str) {
    for ch in sequence.chars() {
        press_normal(state, editor, ch);
    }
}

fn ctrl(state: &mut VimState, editor: &mut Editor, ch: char) -> bool {
    state
        .handle_normal_key(
            KeyStroke::new(KeyCode::Char(ch), KeyModifiers::CONTROL),
            editor,
        )
        .edited
}

fn insert_text(state: &mut VimState, editor: &mut Editor, text: &str) {
    assert_eq!(state.mode(), VimMode::Insert);
    for ch in text.chars() {
        if ch == '\n' {
            state.insert_newline(editor);
        } else {
            assert!(state.handle_insert_key(KeyStroke::char(ch), editor, 80));
        }
    }
}

fn escape(state: &mut VimState, editor: &mut Editor) {
    let prepare = state.prepare_insert_key(key(KeyCode::Esc), editor);
    assert_eq!(prepare, InsertPrepare::Exit);
}

fn insert(state: &mut VimState, editor: &mut Editor, entry: char, text: &str) {
    press_normal(state, editor, entry);
    insert_text(state, editor, text);
    escape(state, editor);
}

#[test]
fn basic_motions_and_counts() {
    let mut state = new_state();
    let mut editor = new_editor("alpha beta\ngamma delta");
    press_normal(&mut state, &mut editor, 'l');
    assert_eq!(editor.cursor(), 1);
    keys(&mut state, &mut editor, "0w");
    assert_eq!(editor.cursor(), 6);
    press_normal(&mut state, &mut editor, 'e');
    assert_eq!(editor.cursor(), 9);
    press_normal(&mut state, &mut editor, 'b');
    assert_eq!(editor.cursor(), 6);
    keys(&mut state, &mut editor, "0$");
    assert_eq!(editor.cursor(), 9);
    keys(&mut state, &mut editor, "0^");
    assert_eq!(editor.cursor(), 0);
    press_normal(&mut state, &mut editor, 'j');
    assert_eq!(editor.cursor(), 11);
    press_normal(&mut state, &mut editor, 'k');
    assert_eq!(editor.cursor(), 0);
    keys(&mut state, &mut editor, "G");
    assert_eq!(editor.cursor(), 11);
    keys(&mut state, &mut editor, "gg");
    assert_eq!(editor.cursor(), 0);
    keys(&mut state, &mut editor, "$0");
    press_normal(&mut state, &mut editor, 'l');
    press_normal(&mut state, &mut editor, 'l');
    assert_eq!(editor.cursor(), 2);
    press_normal(&mut state, &mut editor, 'h');
    assert_eq!(editor.cursor(), 1);
}

#[test]
fn first_non_blank_and_column_memory() {
    let mut state = new_state();
    let mut editor = new_editor("  abcdef\nxy\n  ghijkl");
    press_normal(&mut state, &mut editor, '^');
    assert_eq!(editor.cursor(), 2);
    keys(&mut state, &mut editor, "4l");
    assert_eq!(editor.cursor(), 6);
    press_normal(&mut state, &mut editor, 'j');
    assert_eq!(editor.cursor(), 10);
    press_normal(&mut state, &mut editor, 'j');
    assert_eq!(editor.cursor(), 13);
    keys(&mut state, &mut editor, "gg");
    assert_eq!(editor.cursor(), 2);
    keys(&mut state, &mut editor, "2gg");
    assert_eq!(editor.cursor(), 9);
    press_normal(&mut state, &mut editor, 'G');
    assert_eq!(editor.cursor(), 14);
}

#[test]
fn word_and_big_word_motions() {
    let mut state = new_state();
    let mut editor = new_editor("foo-bar baz");
    press_normal(&mut state, &mut editor, 'w');
    assert_eq!(editor.cursor(), 3);
    press_normal(&mut state, &mut editor, 'w');
    assert_eq!(editor.cursor(), 4);
    press_normal(&mut state, &mut editor, 'w');
    assert_eq!(editor.cursor(), 8);
    keys(&mut state, &mut editor, "0W");
    assert_eq!(editor.cursor(), 8);
    press_normal(&mut state, &mut editor, 'B');
    assert_eq!(editor.cursor(), 0);
    press_normal(&mut state, &mut editor, 'E');
    assert_eq!(editor.cursor(), 6);
    keys(&mut state, &mut editor, "0e");
    assert_eq!(editor.cursor(), 2);
}

#[test]
fn find_char_and_repeat() {
    let mut state = new_state();
    let mut editor = new_editor("a,b,c,d");
    keys(&mut state, &mut editor, "f,");
    assert_eq!(editor.cursor(), 1);
    press_normal(&mut state, &mut editor, ';');
    assert_eq!(editor.cursor(), 3);
    press_normal(&mut state, &mut editor, ',');
    assert_eq!(editor.cursor(), 1);
    keys(&mut state, &mut editor, "0t,");
    assert_eq!(editor.cursor(), 0);
    keys(&mut state, &mut editor, "$F,");
    assert_eq!(editor.cursor(), 5);
    press_normal(&mut state, &mut editor, ';');
    assert_eq!(editor.cursor(), 3);
    keys(&mut state, &mut editor, "$T,");
    assert_eq!(editor.cursor(), 6);
}

#[test]
fn delete_operators_motions_and_lines() {
    let mut state = new_state();
    let mut editor = new_editor("one two three");
    keys(&mut state, &mut editor, "dw");
    assert_eq!(editor.expanded_text(), "two three");
    assert_eq!(editor.cursor(), 0);
    assert_eq!(
        state.unnamed_register.as_ref().map(|r| r.text.as_str()),
        Some("one ")
    );
    let mut editor = new_editor("a\nb\nc");
    editor.set_cursor(2);
    let mut state = new_state();
    keys(&mut state, &mut editor, "dd");
    assert_eq!(editor.expanded_text(), "a\nc");
    assert_eq!(editor.cursor(), 2);
    assert!(state.unnamed_register.as_ref().unwrap().linewise);
    let mut editor = new_editor("a\nb\nc");
    let mut state = new_state();
    keys(&mut state, &mut editor, "2dd");
    assert_eq!(editor.expanded_text(), "c");
    let mut editor = new_editor("one two three");
    let mut state = new_state();
    keys(&mut state, &mut editor, "2dw");
    assert_eq!(editor.expanded_text(), "three");
    let mut editor = new_editor("abcdef");
    let mut state = new_state();
    editor.set_cursor(2);
    keys(&mut state, &mut editor, "D");
    assert_eq!(editor.expanded_text(), "ab");
    let mut editor = new_editor("abcdef");
    let mut state = new_state();
    keys(&mut state, &mut editor, "3x");
    assert_eq!(editor.expanded_text(), "def");
    let mut editor = new_editor("abc");
    let mut state = new_state();
    editor.set_cursor(2);
    keys(&mut state, &mut editor, "X");
    assert_eq!(editor.expanded_text(), "ac");
    assert_eq!(editor.cursor(), 1);
}

#[test]
fn delete_linewise_join() {
    let mut state = new_state();
    let mut editor = new_editor("a\nb\nc");
    editor.set_cursor(4);
    keys(&mut state, &mut editor, "dd");
    assert_eq!(editor.expanded_text(), "a\nb");
    let mut editor = new_editor("a\nb\nc");
    editor.set_cursor(2);
    keys(&mut state, &mut editor, "dj");
    assert_eq!(editor.expanded_text(), "a");
    let mut editor = new_editor("a\nb\nc");
    editor.set_cursor(4);
    keys(&mut state, &mut editor, "dk");
    assert_eq!(editor.expanded_text(), "a");
}

#[test]
fn change_operator_and_dot_repeat() {
    let mut state = new_state();
    let mut editor = new_editor("alpha beta");
    press_normal(&mut state, &mut editor, 'c');
    press_normal(&mut state, &mut editor, 'w');
    insert_text(&mut state, &mut editor, "one");
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "one beta");
    assert_eq!(state.mode(), VimMode::Normal);
    assert_eq!(editor.cursor(), 2);
    press_normal(&mut state, &mut editor, 'w');
    assert_eq!(editor.cursor(), 4);
    press_normal(&mut state, &mut editor, '.');
    assert_eq!(editor.expanded_text(), "one one");
    press_normal(&mut state, &mut editor, 'u');
    assert_eq!(editor.expanded_text(), "one beta");
    press_normal(&mut state, &mut editor, '.');
    assert_eq!(editor.expanded_text(), "one one");
}

#[test]
fn change_preserves_undo_as_one_step() {
    let mut state = new_state();
    let mut editor = new_editor("abc");
    keys(&mut state, &mut editor, "cw");
    insert_text(&mut state, &mut editor, "xy");
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "xy");
    press_normal(&mut state, &mut editor, 'u');
    assert_eq!(editor.expanded_text(), "abc");
    assert!(ctrl(&mut state, &mut editor, 'r'));
    assert_eq!(editor.expanded_text(), "xy");
}

#[test]
fn text_objects_words_brackets_and_quotes() {
    let mut state = new_state();
    let mut editor = new_editor("one two three");
    editor.set_cursor(5);
    keys(&mut state, &mut editor, "diw");
    assert_eq!(editor.expanded_text(), "one  three");
    let mut editor = new_editor("one two three");
    editor.set_cursor(4);
    keys(&mut state, &mut editor, "daw");
    assert_eq!(editor.expanded_text(), "one three");
    let mut editor = new_editor("foo-bar baz");
    let mut state = new_state();
    keys(&mut state, &mut editor, "diW");
    assert_eq!(editor.expanded_text(), " baz");
    let mut editor = new_editor("foo-bar baz");
    let mut state = new_state();
    keys(&mut state, &mut editor, "daW");
    assert_eq!(editor.expanded_text(), "baz");
    let mut editor = new_editor("foo bar(baz qux) end");
    let mut state = new_state();
    editor.set_cursor(9);
    keys(&mut state, &mut editor, "di(");
    assert_eq!(editor.expanded_text(), "foo bar() end");
    let mut editor = new_editor("foo bar(baz qux) end");
    let mut state = new_state();
    editor.set_cursor(9);
    keys(&mut state, &mut editor, "da(");
    assert_eq!(editor.expanded_text(), "foo bar end");
    let mut editor = new_editor("say \"hi there\" end");
    let mut state = new_state();
    editor.set_cursor(6);
    keys(&mut state, &mut editor, "di\"");
    assert_eq!(editor.expanded_text(), "say \"\" end");
    let mut editor = new_editor("say \"hi there\" end");
    let mut state = new_state();
    editor.set_cursor(6);
    keys(&mut state, &mut editor, "da\"");
    assert_eq!(editor.expanded_text(), "say  end");
    let mut editor = new_editor("let `code` run");
    let mut state = new_state();
    editor.set_cursor(6);
    keys(&mut state, &mut editor, "di`");
    assert_eq!(editor.expanded_text(), "let `` run");
    let mut editor = new_editor("outer (inner (deep) tail) end");
    let mut state = new_state();
    editor.set_cursor(15);
    keys(&mut state, &mut editor, "di(");
    assert_eq!(editor.expanded_text(), "outer (inner () tail) end");
}

#[test]
fn insert_entries_and_cursor_return() {
    let mut editor = new_editor("bc");
    let mut state = new_state();
    insert(&mut state, &mut editor, 'i', "a");
    assert_eq!(editor.expanded_text(), "abc");
    assert_eq!(editor.cursor(), 0);
    let mut editor = new_editor("ac");
    let mut state = new_state();
    insert(&mut state, &mut editor, 'a', "b");
    assert_eq!(editor.expanded_text(), "abc");
    assert_eq!(editor.cursor(), 1);
    let mut editor = new_editor("  foo");
    let mut state = new_state();
    editor.set_cursor(3);
    insert(&mut state, &mut editor, 'I', "x ");
    assert_eq!(editor.expanded_text(), "x   foo");
    let mut editor = new_editor("foo");
    let mut state = new_state();
    insert(&mut state, &mut editor, 'A', "!");
    assert_eq!(editor.expanded_text(), "foo!");
    assert_eq!(editor.cursor(), 3);
    let mut editor = new_editor("foo");
    let mut state = new_state();
    insert(&mut state, &mut editor, 'o', "bar");
    assert_eq!(editor.expanded_text(), "foo\nbar");
    assert_eq!(editor.cursor(), 6);
    let mut editor = new_editor("foo");
    let mut state = new_state();
    insert(&mut state, &mut editor, 'O', "bar");
    assert_eq!(editor.expanded_text(), "bar\nfoo");
    assert_eq!(editor.cursor(), 2);
}

#[test]
fn insert_newline_and_dot_repeat_insert() {
    let mut state = new_state();
    let mut editor = new_editor("ab");
    press_normal(&mut state, &mut editor, 'i');
    insert_text(&mut state, &mut editor, "x\ny");
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "x\nyab");
    assert_eq!(editor.cursor(), 2);
    let mut state = new_state();
    let mut editor = new_editor("foo");
    keys(&mut state, &mut editor, "A");
    insert_text(&mut state, &mut editor, "!");
    escape(&mut state, &mut editor);
    keys(&mut state, &mut editor, "0.");
    assert_eq!(editor.expanded_text(), "foo!!");
}

#[test]
fn configured_escape_sequence_jj() {
    let mut state = VimState::default();
    let settings = VimSettings::enabled(true).with_escape_sequence(Some("jj".to_string()));
    state.set_settings(settings);
    let mut editor = new_editor("");
    press_normal(&mut state, &mut editor, 'i');
    insert_text(&mut state, &mut editor, "ab");
    assert_eq!(
        state.prepare_insert_key(KeyStroke::char('j'), &mut editor),
        InsertPrepare::Buffered
    );
    assert_eq!(editor.expanded_text(), "ab");
    assert_eq!(
        state.prepare_insert_key(KeyStroke::char('j'), &mut editor),
        InsertPrepare::Exit
    );
    assert_eq!(state.mode(), VimMode::Normal);
    assert_eq!(editor.expanded_text(), "ab");
    assert_eq!(editor.cursor(), 1);

    let mut editor = new_editor("");
    let mut state = VimState::default();
    state.set_settings(VimSettings::enabled(true).with_escape_sequence(Some("jj".to_string())));
    press_normal(&mut state, &mut editor, 'i');
    assert_eq!(
        state.prepare_insert_key(KeyStroke::char('j'), &mut editor),
        InsertPrepare::Buffered
    );
    assert_eq!(
        state.prepare_insert_key(KeyStroke::char('k'), &mut editor),
        InsertPrepare::Continue
    );
    assert!(state.handle_insert_key(KeyStroke::char('k'), &mut editor, 80));
    assert_eq!(editor.expanded_text(), "jk");
    assert_eq!(
        state.prepare_insert_key(key(KeyCode::Esc), &mut editor),
        InsertPrepare::Exit
    );
    assert_eq!(editor.expanded_text(), "jk");

    let mut editor = new_editor("");
    let mut state = VimState::default();
    state.set_settings(VimSettings::enabled(true).with_escape_sequence(Some("jj".to_string())));
    press_normal(&mut state, &mut editor, 'i');
    assert_eq!(
        state.prepare_insert_key(KeyStroke::char('j'), &mut editor),
        InsertPrepare::Buffered
    );
    assert_eq!(
        state.prepare_insert_key(key(KeyCode::Esc), &mut editor),
        InsertPrepare::Exit
    );
    assert_eq!(editor.expanded_text(), "j");
}

#[test]
fn buffered_escape_prefix_flushes_after_timeout() {
    let mut state = VimState::default();
    state.set_settings(VimSettings::enabled(true).with_escape_sequence(Some("jj".to_string())));
    let mut editor = new_editor("");
    press_normal(&mut state, &mut editor, 'i');

    let start = std::time::Instant::now();
    assert_eq!(
        state.prepare_insert_key(KeyStroke::char('j'), &mut editor),
        InsertPrepare::Buffered
    );
    assert!(state.has_escape_pending());
    assert!(!state.flush_expired_escape(&mut editor, start));
    assert_eq!(editor.expanded_text(), "");

    let after = start + std::time::Duration::from_millis(300);
    assert!(state.flush_expired_escape(&mut editor, after));
    assert!(!state.has_escape_pending());
    assert_eq!(state.mode(), VimMode::Insert);
    assert_eq!(editor.expanded_text(), "j");
}

#[test]
fn undo_and_redo() {
    let mut state = new_state();
    let mut editor = new_editor("abc");
    press_normal(&mut state, &mut editor, 'x');
    assert_eq!(editor.expanded_text(), "bc");
    press_normal(&mut state, &mut editor, 'u');
    assert_eq!(editor.expanded_text(), "abc");
    assert!(ctrl(&mut state, &mut editor, 'r'));
    assert_eq!(editor.expanded_text(), "bc");
    let mut state = new_state();
    let mut editor = new_editor("abc");
    press_normal(&mut state, &mut editor, 'i');
    insert_text(&mut state, &mut editor, "xy");
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "xyabc");
    press_normal(&mut state, &mut editor, 'u');
    assert_eq!(editor.expanded_text(), "abc");
}

#[test]
fn insert_mode_redo_with_ctrl_r() {
    let mut state = new_state();
    let mut editor = new_editor("abc");
    press_normal(&mut state, &mut editor, 'x');
    press_normal(&mut state, &mut editor, 'u');
    press_normal(&mut state, &mut editor, 'i');
    let handled = state.handle_insert_key(
        KeyStroke::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        &mut editor,
        80,
    );
    assert!(handled);
    assert_eq!(editor.expanded_text(), "bc");
}

#[test]
fn replace_and_simple_changes() {
    let mut state = new_state();
    let mut editor = new_editor("abc");
    keys(&mut state, &mut editor, "rx");
    assert_eq!(editor.expanded_text(), "xbc");
    assert_eq!(editor.cursor(), 0);
    keys(&mut state, &mut editor, "2rY");
    assert_eq!(editor.expanded_text(), "YYc");
    let mut state = new_state();
    let mut editor = new_editor("abc");
    press_normal(&mut state, &mut editor, 's');
    insert_text(&mut state, &mut editor, "Z");
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "Zbc");
    assert_eq!(editor.cursor(), 0);
    let mut state = new_state();
    let mut editor = new_editor("abc def");
    editor.set_cursor(2);
    press_normal(&mut state, &mut editor, 'S');
    insert_text(&mut state, &mut editor, "new");
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "new");
    let mut state = new_state();
    let mut editor = new_editor("abcdef");
    editor.set_cursor(2);
    press_normal(&mut state, &mut editor, 'C');
    insert_text(&mut state, &mut editor, "X");
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "abX");
    let mut state = new_state();
    let mut editor = new_editor("abcdef");
    editor.set_cursor(2);
    keys(&mut state, &mut editor, "D");
    assert_eq!(editor.expanded_text(), "ab");
    let mut state = new_state();
    let mut editor = new_editor("abcdef");
    editor.set_cursor(2);
    keys(&mut state, &mut editor, "r");
    assert!(editor.expanded_text().starts_with("ab"));
    assert_eq!(state.mode(), VimMode::Normal);
}

#[test]
fn yank_paste_and_named_registers() {
    let mut state = new_state();
    let mut editor = new_editor("first\nsecond");
    keys(&mut state, &mut editor, "\"ayy");
    assert_eq!(editor.expanded_text(), "first\nsecond");
    assert_eq!(
        state.registers.get(&'a').map(|r| r.text.as_str()),
        Some("first")
    );
    keys(&mut state, &mut editor, "j");
    keys(&mut state, &mut editor, "\"ap");
    assert_eq!(editor.expanded_text(), "first\nsecond\nfirst");
    let mut editor = new_editor("abc");
    let mut state = new_state();
    keys(&mut state, &mut editor, "yl");
    assert_eq!(state.unnamed_register.as_ref().unwrap().text, "a");
    keys(&mut state, &mut editor, "$p");
    assert_eq!(editor.expanded_text(), "abca");
    let mut editor = new_editor("abc");
    let mut state = new_state();
    keys(&mut state, &mut editor, "yl");
    keys(&mut state, &mut editor, "0P");
    assert_eq!(editor.expanded_text(), "aabc");
}

#[test]
fn paste_counts_and_linewise_put() {
    let mut state = new_state();
    let mut editor = new_editor("x\ny");
    keys(&mut state, &mut editor, "yyj");
    keys(&mut state, &mut editor, "2p");
    assert_eq!(editor.expanded_text(), "x\ny\nx\nx");
    let mut editor = new_editor("abc");
    let mut state = new_state();
    keys(&mut state, &mut editor, "yl2p");
    assert_eq!(editor.expanded_text(), "aaabc");
}

#[test]
fn dot_repeats_delete_replace_and_paste() {
    let mut state = new_state();
    let mut editor = new_editor("abc def ghi");
    keys(&mut state, &mut editor, "xw.");
    assert_eq!(editor.expanded_text(), "bc ef ghi");
    let mut state = new_state();
    let mut editor = new_editor("abc");
    keys(&mut state, &mut editor, "rx");
    press_normal(&mut state, &mut editor, 'l');
    press_normal(&mut state, &mut editor, '.');
    assert_eq!(editor.expanded_text(), "xxc");
    let mut state = new_state();
    let mut editor = new_editor("abc");
    keys(&mut state, &mut editor, "ylp.");
    assert_eq!(editor.expanded_text(), "aaabc");
}

#[test]
fn visual_charwise_and_linewise_operations() {
    let mut state = new_state();
    let mut editor = new_editor("abcdef");
    keys(&mut state, &mut editor, "vll");
    assert_eq!(state.mode(), VimMode::Visual);
    press_normal(&mut state, &mut editor, 'd');
    assert_eq!(editor.expanded_text(), "def");
    assert_eq!(state.mode(), VimMode::Normal);
    assert_eq!(state.unnamed_register.as_ref().unwrap().text, "abc");

    let mut state = new_state();
    let mut editor = new_editor("abcdef");
    keys(&mut state, &mut editor, "vly");
    assert_eq!(editor.expanded_text(), "abcdef");
    assert_eq!(editor.cursor(), 0);
    assert_eq!(state.unnamed_register.as_ref().unwrap().text, "ab");

    let mut state = new_state();
    let mut editor = new_editor("abcdef");
    keys(&mut state, &mut editor, "vlc");
    insert_text(&mut state, &mut editor, "XY");
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "XYcdef");
    assert_eq!(editor.cursor(), 1);

    let mut state = new_state();
    let mut editor = new_editor("a\nb\nc");
    keys(&mut state, &mut editor, "Vjd");
    assert_eq!(editor.expanded_text(), "c");
    assert!(state.unnamed_register.as_ref().unwrap().linewise);
    assert_eq!(state.unnamed_register.as_ref().unwrap().text, "a\nb");
}

#[test]
fn visual_swap_toggle_text_object_and_cancel() {
    let mut state = new_state();
    let mut editor = new_editor("abc");
    keys(&mut state, &mut editor, "vll");
    assert_eq!(editor.cursor(), 2);
    assert_eq!(state.visual_anchor, Some(0));
    press_normal(&mut state, &mut editor, 'o');
    assert_eq!(editor.cursor(), 0);
    assert_eq!(state.visual_anchor, Some(2));
    press_normal(&mut state, &mut editor, 'V');
    assert_eq!(state.mode(), VimMode::VisualLine);
    press_normal(&mut state, &mut editor, 'v');
    assert_eq!(state.mode(), VimMode::Visual);
    press_normal(&mut state, &mut editor, 'v');
    assert_eq!(state.mode(), VimMode::Normal);

    let mut state = new_state();
    let mut editor = new_editor("one two");
    editor.set_cursor(5);
    keys(&mut state, &mut editor, "v");
    press_normal(&mut state, &mut editor, 'i');
    press_normal(&mut state, &mut editor, 'w');
    press_normal(&mut state, &mut editor, 'y');
    assert_eq!(state.unnamed_register.as_ref().unwrap().text, "two");

    let mut state = new_state();
    let mut editor = new_editor("abc");
    keys(&mut state, &mut editor, "vl");
    state.handle_normal_key(key(KeyCode::Esc), &mut editor);
    assert_eq!(state.mode(), VimMode::Normal);
    assert_eq!(editor.expanded_text(), "abc");
    assert_eq!(state.visual_anchor, None);
}

#[test]
fn unicode_graphemes_are_atomic() {
    let mut state = new_state();
    let mut editor = new_editor("a😀b");
    press_normal(&mut state, &mut editor, 'l');
    assert_eq!(editor.cursor(), 1);
    press_normal(&mut state, &mut editor, 'x');
    assert_eq!(editor.expanded_text(), "ab");
    assert_eq!(editor.cursor(), 1);
    press_normal(&mut state, &mut editor, 'u');
    assert_eq!(editor.expanded_text(), "a😀b");
    let mut editor = new_editor("e\u{301}x");
    let mut state = new_state();
    press_normal(&mut state, &mut editor, 'x');
    assert_eq!(editor.expanded_text(), "x");
}

#[test]
fn disabled_state_ignores_keys() {
    let mut state = VimState::default();
    let mut editor = new_editor("abc");
    let outcome = state.handle_normal_key(KeyStroke::char('x'), &mut editor);
    assert!(!outcome.handled);
    assert_eq!(editor.expanded_text(), "abc");
    assert_eq!(state.mode_label(), None);
}

#[test]
fn toggle_and_settings_restart_in_normal() {
    let mut state = VimState::default();
    assert!(!state.enabled());
    assert!(state.toggle());
    assert_eq!(state.mode(), VimMode::Normal);
    assert_eq!(state.mode_label(), Some("NORMAL"));
    let mut editor = new_editor("abc");
    press_normal(&mut state, &mut editor, 'v');
    assert_eq!(state.mode(), VimMode::Visual);
    assert!(!state.toggle());
    assert_eq!(state.mode(), VimMode::Normal);
    assert_eq!(state.mode_label(), None);
    state.set_settings(VimSettings::enabled(true));
    assert_eq!(state.mode(), VimMode::Normal);
}

#[test]
fn escape_cancels_pending_operator_and_counts() {
    let mut state = new_state();
    let mut editor = new_editor("abc");
    keys(&mut state, &mut editor, "d");
    assert!(state.has_pending());
    press_normal(&mut state, &mut editor, '\u{1b}');
    assert!(!state.has_pending());
    assert_eq!(editor.expanded_text(), "abc");
    keys(&mut state, &mut editor, "2");
    assert!(state.has_pending());
    press_normal(&mut state, &mut editor, '\u{1b}');
    assert!(!state.has_pending());
}

#[test]
fn escape_sequence_validation() {
    assert_eq!(validate_vim_escape_sequence(" jj ").unwrap(), "jj");
    assert!(validate_vim_escape_sequence("j").is_err());
    assert!(validate_vim_escape_sequence("jjj").is_err());
    assert!(validate_vim_escape_sequence("j j").is_err());
    assert!(validate_vim_escape_sequence("").is_err());
}

#[test]
fn visual_selection_range_matches_charwise_and_linewise_modes() {
    let mut state = new_state();
    let mut editor = new_editor("alpha\nbeta\ngamma");
    assert_eq!(state.visual_selection_range(&editor), None);

    keys(&mut state, &mut editor, "vll");
    assert_eq!(state.visual_selection_range(&editor), Some((0, 3)));
    // Swapping anchor and cursor preserves the same range.
    press_normal(&mut state, &mut editor, 'o');
    assert_eq!(state.visual_selection_range(&editor), Some((0, 3)));

    // Linewise selection covers full line contents on both selected lines.
    press_normal(&mut state, &mut editor, 'V');
    press_normal(&mut state, &mut editor, 'j');
    assert_eq!(state.visual_selection_range(&editor), Some((0, 10)));

    state.handle_normal_key(key(KeyCode::Esc), &mut editor);
    assert_eq!(state.visual_selection_range(&editor), None);

    // Empty editor reports no selection even after entering visual.
    let mut empty = new_editor("");
    press_normal(&mut state, &mut empty, 'v');
    assert_eq!(state.visual_selection_range(&empty), None);
}

#[test]
fn normal_and_visual_up_down_arrow_keys_move_by_line() {
    let mut state = new_state();
    let mut editor = new_editor("first\nsecond\nthird");
    let down = state.handle_normal_key(key(KeyCode::Down), &mut editor);
    assert!(down.handled);
    assert_eq!(editor.cursor(), 6);
    let down2 = state.handle_normal_key(key(KeyCode::Down), &mut editor);
    assert!(down2.handled);
    assert_eq!(editor.cursor(), 13);
    let up = state.handle_normal_key(key(KeyCode::Up), &mut editor);
    assert!(up.handled);
    assert_eq!(editor.cursor(), 6);

    // Arrow keys extend VisualLine selection.
    press_normal(&mut state, &mut editor, 'V');
    state.handle_normal_key(key(KeyCode::Down), &mut editor);
    assert_eq!(state.visual_selection_range(&editor), Some((6, 18)));
}

#[test]
fn insert_capture_backspace_handles_combining_grapheme_clusters() {
    // Pasted combining sequence stored as a single grapheme atom.
    let mut state = new_state();
    let mut editor = new_editor("");
    press_normal(&mut state, &mut editor, 'i');
    editor.insert_str("e\u{301}");
    state.note_paste(&mut editor, "e\u{301}");
    assert_eq!(editor.atoms().len(), 1);
    assert!(state.handle_insert_key(key(KeyCode::Backspace), &mut editor, 80));
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "");
    press_normal(&mut state, &mut editor, '.');
    assert_eq!(editor.expanded_text(), "");

    // Separately typed base char + combining mark stored as two atoms.
    let mut state = new_state();
    let mut editor = new_editor("");
    press_normal(&mut state, &mut editor, 'i');
    assert!(state.handle_insert_key(KeyStroke::char('e'), &mut editor, 80));
    assert!(state.handle_insert_key(KeyStroke::char('\u{301}'), &mut editor, 80));
    assert!(state.handle_insert_key(key(KeyCode::Backspace), &mut editor, 80));
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "e");
    press_normal(&mut state, &mut editor, '.');
    assert_eq!(editor.expanded_text(), "ee");
}

#[test]
fn insert_capture_clears_on_cursor_move_delete_and_ctrl_z() {
    let mut state = new_state();
    let mut editor = new_editor("hi");
    press_normal(&mut state, &mut editor, 'i');
    insert_text(&mut state, &mut editor, "ab");
    assert!(state.handle_insert_key(key(KeyCode::Left), &mut editor, 80));
    insert_text(&mut state, &mut editor, "X");
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "aXbhi");
    // Only post-move text repeats, not "abX".
    press_normal(&mut state, &mut editor, '.');
    assert_eq!(editor.expanded_text(), "aXXbhi");

    // Mid-text forward Delete clears capture.
    let mut state = new_state();
    let mut editor = new_editor("zz");
    press_normal(&mut state, &mut editor, 'i');
    insert_text(&mut state, &mut editor, "ab");
    assert!(state.handle_insert_key(key(KeyCode::Delete), &mut editor, 80));
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "abz");
    press_normal(&mut state, &mut editor, '.');
    assert_eq!(editor.expanded_text(), "abz");

    // Ctrl+Z undo clears capture so dot repeat does not replay undone text.
    let mut state = new_state();
    let mut editor = new_editor("base");
    press_normal(&mut state, &mut editor, 'A');
    insert_text(&mut state, &mut editor, "!");
    assert!(state.handle_insert_key(
        KeyStroke::new(KeyCode::Char('z'), KeyModifiers::CONTROL),
        &mut editor,
        80,
    ));
    assert_eq!(editor.expanded_text(), "base");
    escape(&mut state, &mut editor);
    press_normal(&mut state, &mut editor, '.');
    assert_eq!(editor.expanded_text(), "base");
}

#[test]
fn counted_text_objects_expand_words_and_nested_brackets() {
    let mut state = new_state();
    let mut editor = new_editor("one two three");
    keys(&mut state, &mut editor, "2diw");
    assert_eq!(editor.expanded_text(), " three");

    let mut state = new_state();
    let mut editor = new_editor("one two three");
    keys(&mut state, &mut editor, "2daw");
    assert_eq!(editor.expanded_text(), "three");

    let mut state = new_state();
    let mut editor = new_editor("foo-bar baz qux");
    keys(&mut state, &mut editor, "2diW");
    assert_eq!(editor.expanded_text(), " qux");

    let mut state = new_state();
    let mut editor = new_editor("a (b (c) d) e");
    editor.set_cursor(6);
    keys(&mut state, &mut editor, "2ci(");
    insert_text(&mut state, &mut editor, "X");
    escape(&mut state, &mut editor);
    assert_eq!(editor.expanded_text(), "a (X) e");

    let mut state = new_state();
    let mut editor = new_editor("a (b (c) d) e");
    editor.set_cursor(6);
    keys(&mut state, &mut editor, "2da(");
    assert_eq!(editor.expanded_text(), "a  e");

    // Sibling ')' directly before inner '(' still contributes to nesting depth.
    let mut state = new_state();
    let mut editor = new_editor("(()(x))");
    editor.set_cursor(4);
    keys(&mut state, &mut editor, "2di(");
    assert_eq!(editor.expanded_text(), "()");

    // Count deeper than available nesting leaves text untouched.
    let mut state = new_state();
    let mut editor = new_editor("(only)");
    editor.set_cursor(2);
    keys(&mut state, &mut editor, "2di(");
    assert_eq!(editor.expanded_text(), "(only)");

    // Visual mode text object also honors count.
    let mut state = new_state();
    let mut editor = new_editor("a (b (c) d) e");
    editor.set_cursor(6);
    keys(&mut state, &mut editor, "v2i(");
    assert_eq!(state.visual_selection_range(&editor), Some((3, 10)));
}

#[test]
fn paste_atom_is_distinct_from_punctuation_for_word_motions_and_objects() {
    use crate::editor::PasteBlock;

    let paste = Atom::Paste(PasteBlock::new(1, "l1\nl2\nl3\nl4\nl5"));
    let mut editor = Editor::new();
    editor.set_atoms(vec![
        paste.clone(),
        Atom::Text(".".to_string()),
        Atom::Text(" ".to_string()),
        Atom::Text("h".to_string()),
        Atom::Text("i".to_string()),
    ]);
    editor.set_cursor(0);

    let mut state = new_state();
    press_normal(&mut state, &mut editor, 'w');
    assert_eq!(editor.cursor(), 1);

    editor.set_cursor(0);
    keys(&mut state, &mut editor, "diw");
    assert_eq!(editor.expanded_text(), ". hi");

    // BIGWORD still spans paste plus adjacent punctuation.
    let mut editor = Editor::new();
    editor.set_atoms(vec![
        paste,
        Atom::Text(".".to_string()),
        Atom::Text(" ".to_string()),
        Atom::Text("h".to_string()),
        Atom::Text("i".to_string()),
    ]);
    editor.set_cursor(0);
    keys(&mut state, &mut editor, "diW");
    assert_eq!(editor.expanded_text(), " hi");
}

#[test]
fn word_end_stops_before_trailing_whitespace() {
    let mut state = new_state();
    let mut editor = new_editor("hi   ");
    editor.set_cursor(1);
    press_normal(&mut state, &mut editor, 'e');
    assert_eq!(editor.cursor(), 1);

    editor.set_cursor(0);
    press_normal(&mut state, &mut editor, 'e');
    assert_eq!(editor.cursor(), 1);

    let mut editor = new_editor("hi  by  ");
    keys(&mut state, &mut editor, "3e");
    assert_eq!(editor.cursor(), 5);

    let mut editor = new_editor("   ");
    press_normal(&mut state, &mut editor, 'e');
    assert_eq!(editor.cursor(), 0);

    let mut editor = new_editor("a b");
    press_normal(&mut state, &mut editor, 'e');
    assert_eq!(editor.cursor(), 2);
}

#[test]
fn yank_and_put_preserve_paste_and_mention_atoms() {
    use crate::editor::PasteBlock;
    use loom_app_client::TriggerKind;

    let paste = Atom::Paste(PasteBlock::new(1, "l1\nl2\nl3\nl4\nl5"));
    let mention = Atom::Mention {
        kind: TriggerKind::Subsession,
        id: "child-1".to_string(),
        label: "worker".to_string(),
        insert_text: "@worker".to_string(),
    };

    // Charwise yank/put preserves collapsed paste atom.
    let mut editor = Editor::new();
    editor.set_atoms(vec![
        paste.clone(),
        Atom::Text(" ".to_string()),
        mention.clone(),
    ]);
    editor.set_cursor(0);
    let mut state = new_state();
    keys(&mut state, &mut editor, "yl");
    keys(&mut state, &mut editor, "0P");
    assert!(matches!(editor.atoms()[0], Atom::Paste(_)));
    assert!(matches!(editor.atoms()[1], Atom::Paste(_)));
    assert_eq!(editor.atoms().len(), 4);

    // Linewise yank/put preserves both paste and mention atoms.
    let mut editor = Editor::new();
    editor.set_atoms(vec![
        paste.clone(),
        Atom::Text(" ".to_string()),
        mention.clone(),
    ]);
    editor.set_cursor(0);
    let mut state = new_state();
    keys(&mut state, &mut editor, "yy");
    press_normal(&mut state, &mut editor, 'p');
    assert_eq!(editor.atoms().len(), 7);
    assert!(matches!(editor.atoms()[0], Atom::Paste(_)));
    assert!(matches!(editor.atoms()[2], Atom::Mention { .. }));
    assert!(matches!(editor.atoms()[3], Atom::Text(ref t) if t == "\n"));
    assert!(matches!(editor.atoms()[4], Atom::Paste(_)));
    assert!(matches!(editor.atoms()[6], Atom::Mention { .. }));
}

#[test]
fn insert_capture_clears_on_readline_shortcuts() {
    let cases = [
        (
            "alt-backspace",
            KeyStroke::new(KeyCode::Backspace, KeyModifiers::ALT),
        ),
        ("alt-d", KeyStroke::alt('d')),
        ("alt-b", KeyStroke::alt('b')),
        ("alt-f", KeyStroke::alt('f')),
        ("ctrl-a", KeyStroke::ctrl('a')),
        ("ctrl-e", KeyStroke::ctrl('e')),
        (
            "ctrl-left",
            KeyStroke::new(KeyCode::Left, KeyModifiers::CONTROL),
        ),
        (
            "ctrl-right",
            KeyStroke::new(KeyCode::Right, KeyModifiers::CONTROL),
        ),
    ];
    for (name, shortcut) in cases {
        let mut state = new_state();
        let mut editor = new_editor("pre post");
        editor.set_cursor(4);
        press_normal(&mut state, &mut editor, 'i');
        insert_text(&mut state, &mut editor, "xyz");
        let _ = state.handle_insert_key(shortcut, &mut editor, 80);
        escape(&mut state, &mut editor);
        let after_escape = editor.expanded_text();
        press_normal(&mut state, &mut editor, '.');
        assert_eq!(
            editor.expanded_text(),
            after_escape,
            "shortcut {name} should clear insert_capture before dot repeat"
        );
    }

    // Alt+Y yank-pop also clears insert_capture.
    let mut state = new_state();
    let mut editor = new_editor("one two");
    editor.set_cursor(editor.atoms().len());
    assert!(editor.kill_prev_word());
    press_normal(&mut state, &mut editor, 'A');
    insert_text(&mut state, &mut editor, "abc");
    let _ = state.handle_insert_key(KeyStroke::ctrl('y'), &mut editor, 80);
    let _ = state.handle_insert_key(KeyStroke::alt('y'), &mut editor, 80);
    escape(&mut state, &mut editor);
    let after_escape = editor.expanded_text();
    press_normal(&mut state, &mut editor, '.');
    assert_eq!(editor.expanded_text(), after_escape);
}

#[test]
fn s_shift_s_and_shift_c_report_edited_true_when_buffer_changes() {
    let mut state = new_state();
    let mut editor = new_editor("abc");
    assert!(
        state
            .handle_normal_key(KeyStroke::char('s'), &mut editor)
            .edited
    );
    assert_eq!(state.mode(), VimMode::Insert);

    let mut state = new_state();
    let mut editor = new_editor("abc def");
    assert!(
        state
            .handle_normal_key(KeyStroke::char('S'), &mut editor)
            .edited
    );
    assert_eq!(state.mode(), VimMode::Insert);

    let mut state = new_state();
    let mut editor = new_editor("abcdef");
    editor.set_cursor(2);
    assert!(
        state
            .handle_normal_key(KeyStroke::char('C'), &mut editor)
            .edited
    );
    assert_eq!(state.mode(), VimMode::Insert);
}
