use std::time::Instant;

use crossterm::event::{KeyCode, KeyModifiers};

use super::insert::ESCAPE_PENDING_TIMEOUT;
use super::{InsertPrepare, VimMode, VimSettings, VimState};
use crate::editor::{Atom, Editor, MentionAtom};
use crate::input::KeyStroke;

fn type_normal(vim: &mut VimState, editor: &mut Editor, keys: &str) {
    for ch in keys.chars() {
        vim.handle_normal_key(KeyStroke::char(ch), editor);
    }
}

fn type_insert_at(
    vim: &mut VimState,
    editor: &mut Editor,
    ch: char,
    now: Instant,
) -> InsertPrepare {
    let key = KeyStroke::char(ch);
    let prepared = vim.prepare_insert_key_at(key, editor, now);
    if prepared == InsertPrepare::Continue {
        vim.handle_insert_key(key, editor, 80);
    }
    prepared
}

#[test]
fn huge_repeat_paste_count_is_bounded_in_charwise_linewise_and_rich_modes() {
    // Charwise plain paste with excessive count does not panic or OOM.
    let mut vim = VimState::default();
    vim.set_enabled(true);
    let mut editor = Editor::new();
    editor.set_text("abcd");
    editor.set_cursor(0);
    type_normal(&mut vim, &mut editor, "yw");
    type_normal(&mut vim, &mut editor, "999999999999p");
    let text = editor.expanded_text();
    assert!(
        text.len() <= 1024 * 1024 + 16,
        "charwise paste exceeded bound: {}",
        text.len()
    );
    assert!(
        editor.atoms().len() <= 100_000 + 16,
        "charwise paste atoms exceeded bound: {}",
        editor.atoms().len()
    );

    // Linewise plain paste with excessive count stays bounded.
    let mut vim = VimState::default();
    vim.set_enabled(true);
    let mut editor = Editor::new();
    editor.set_text("line one\nline two");
    editor.set_cursor(0);
    type_normal(&mut vim, &mut editor, "yy");
    type_normal(&mut vim, &mut editor, "999999999999p");
    let text = editor.expanded_text();
    assert!(
        text.len() <= 1024 * 1024 + 32,
        "linewise paste exceeded bound: {}",
        text.len()
    );
    assert!(
        editor.atoms().len() <= 100_000 + 32,
        "linewise paste atoms exceeded bound: {}",
        editor.atoms().len()
    );

    // Rich charwise paste (containing a mention atom) stays bounded.
    let mut vim = VimState::default();
    vim.set_enabled(true);
    let mut editor = Editor::new();
    editor.replace_range_with_atoms(
        0,
        0,
        vec![
            Atom::Mention {
                kind: loom_app_client::TriggerKind::Subsession,
                id: "c1".to_string(),
                label: "worker".to_string(),
                insert_text: "@worker ".to_string(),
            },
            Atom::Text("x".to_string()),
        ],
    );
    editor.set_cursor(0);
    type_normal(&mut vim, &mut editor, "vly");
    type_normal(&mut vim, &mut editor, "999999999999p");
    assert!(
        editor.atoms().len() <= 100_000 + 16,
        "rich charwise paste atoms exceeded bound: {}",
        editor.atoms().len()
    );

    // Rich linewise paste stays bounded.
    let mut vim = VimState::default();
    vim.set_enabled(true);
    let mut editor = Editor::new();
    editor.replace_range_with_atoms(
        0,
        0,
        vec![
            Atom::Mention {
                kind: loom_app_client::TriggerKind::Subsession,
                id: "c1".to_string(),
                label: "worker".to_string(),
                insert_text: "@worker ".to_string(),
            },
            Atom::Text("y".to_string()),
        ],
    );
    editor.set_cursor(0);
    type_normal(&mut vim, &mut editor, "yy");
    type_normal(&mut vim, &mut editor, "999999999999p");
    assert!(
        editor.atoms().len() <= 100_000 + 32,
        "rich linewise paste atoms exceeded bound: {}",
        editor.atoms().len()
    );
    // Keep unused import check satisfied if MentionAtom is used directly.
    let _ = MentionAtom {
        kind: loom_app_client::TriggerKind::Subsession,
        id: "c1".to_string(),
        label: "worker".to_string(),
        insert_text: "@worker ".to_string(),
    };
}

#[test]
fn escape_sequence_re_buffers_overlapping_first_character() {
    let mut vim = VimState::default();
    vim.set_settings(VimSettings::enabled(true).with_escape_sequence(Some("fd".to_string())));
    let mut editor = Editor::new();
    vim.handle_normal_key(KeyStroke::char('i'), &mut editor);
    assert_eq!(vim.mode(), VimMode::Insert);

    let t0 = Instant::now();
    assert_eq!(
        type_insert_at(&mut vim, &mut editor, 'i', t0),
        InsertPrepare::Continue
    );
    assert_eq!(
        type_insert_at(&mut vim, &mut editor, 'f', t0),
        InsertPrepare::Buffered
    );
    // Second 'f' flushes the first 'f' and re-buffers the new 'f'.
    assert_eq!(
        type_insert_at(&mut vim, &mut editor, 'f', t0),
        InsertPrepare::Buffered
    );
    assert_eq!(editor.expanded_text(), "if");
    // 'd' completes the re-buffered 'f' -> exits Insert leaving "if".
    assert_eq!(
        type_insert_at(&mut vim, &mut editor, 'd', t0),
        InsertPrepare::Exit
    );
    assert_eq!(vim.mode(), VimMode::Normal);
    assert_eq!(editor.expanded_text(), "if");
}

#[test]
fn escape_sequence_flushes_pending_and_inserts_second_char_after_timeout() {
    let mut vim = VimState::default();
    vim.set_settings(VimSettings::enabled(true).with_escape_sequence(Some("fd".to_string())));
    let mut editor = Editor::new();
    vim.handle_normal_key(KeyStroke::char('i'), &mut editor);
    assert_eq!(vim.mode(), VimMode::Insert);

    let t0 = Instant::now();
    assert_eq!(
        type_insert_at(&mut vim, &mut editor, 'f', t0),
        InsertPrepare::Buffered
    );
    // Delayed 'd' after timeout must flush 'f', insert 'd', and stay in Insert mode.
    let after_timeout = t0 + ESCAPE_PENDING_TIMEOUT;
    assert_eq!(
        type_insert_at(&mut vim, &mut editor, 'd', after_timeout),
        InsertPrepare::Continue
    );
    assert_eq!(vim.mode(), VimMode::Insert);
    assert_eq!(editor.expanded_text(), "fd");
    assert!(!vim.has_escape_pending());

    // Sanity check: Esc still exits Insert.
    assert_eq!(
        vim.prepare_insert_key_at(
            KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut editor,
            after_timeout,
        ),
        InsertPrepare::Exit
    );
    assert_eq!(vim.mode(), VimMode::Normal);
}
