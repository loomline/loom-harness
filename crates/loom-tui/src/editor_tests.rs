use super::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::TriggerKind;

fn mention(id: &str) -> MentionAtom {
    MentionAtom {
        kind: TriggerKind::Subsession,
        id: id.to_string(),
        label: "worker".to_string(),
        insert_text: "@worker:".to_string(),
    }
}

fn composer_with_recalled_history() -> Composer {
    let mut composer = Composer::new();
    composer.push_history("first entry");
    composer.push_history("second entry");
    composer.set_text("unsent draft");
    assert!(composer.history_prev());
    assert_eq!(composer.history_index(), Some(1));
    assert_eq!(composer.expanded_text(), "second entry");
    composer
}

#[test]
fn cursor_movement_and_noop_edits_preserve_history_browsing() {
    let mut composer = composer_with_recalled_history();

    assert!(composer.handle_edit_key(KeyStroke::new(KeyCode::Left, KeyModifiers::NONE), 80));
    assert_eq!(composer.history_index(), Some(1));
    assert!(composer.handle_edit_key(KeyStroke::new(KeyCode::Home, KeyModifiers::NONE), 80));
    assert_eq!(composer.history_index(), Some(1));
    assert!(!composer.backspace());
    assert_eq!(composer.history_index(), Some(1));
    assert!(composer.handle_edit_key(KeyStroke::new(KeyCode::End, KeyModifiers::NONE), 80));
    assert_eq!(composer.history_index(), Some(1));
    assert!(!composer.delete());
    assert_eq!(composer.history_index(), Some(1));
    assert!(!composer.redo());
    assert_eq!(composer.history_index(), Some(1));
    composer.insert_str("");
    assert_eq!(composer.history_index(), Some(1));
    composer.insert_char('\x07');
    assert_eq!(composer.history_index(), Some(1));

    // Draft is still intact when exiting past the newest entry.
    assert!(composer.history_next());
    assert_eq!(composer.history_index(), None);
    assert_eq!(composer.expanded_text(), "unsent draft");
}

#[test]
fn history_prev_pushes_undo_snapshot_for_unsent_draft() {
    let mut composer = composer_with_recalled_history();
    assert!(composer.history_prev());
    assert_eq!(composer.expanded_text(), "first entry");
    assert!(composer.undo());
    assert_eq!(composer.expanded_text(), "second entry");
    assert_eq!(composer.history_index(), None);
    assert!(composer.undo());
    assert_eq!(composer.expanded_text(), "unsent draft");
}

#[test]
fn every_content_mutation_exits_history_browsing_and_clears_draft() {
    type Mutation = Box<dyn Fn(&mut Composer)>;
    let mutations: Vec<Mutation> = vec![
        Box::new(|c| c.insert_char('!')),
        Box::new(|c| c.insert_str(" extra")),
        Box::new(|c| {
            c.backspace();
        }),
        Box::new(|c| {
            c.editor_mut().set_cursor(0);
            c.delete();
        }),
        Box::new(Composer::newline),
        Box::new(Composer::clear),
        Box::new(|c| {
            c.replace_range(0, 6, "latest");
        }),
        Box::new(|c| c.replace_range_with_mention(0, 6, mention("child-1"))),
        Box::new(|c| {
            c.handle_edit_key(KeyStroke::new(KeyCode::Char('x'), KeyModifiers::NONE), 80);
        }),
        Box::new(|c| {
            c.handle_edit_key(
                KeyStroke::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
                80,
            );
        }),
        Box::new(|c| {
            c.set_text_undoable("replaced");
        }),
        Box::new(|c| {
            c.prepend_text_preserving_atoms("prefix\n");
        }),
    ];

    for mutate in mutations {
        let mut composer = composer_with_recalled_history();
        mutate(&mut composer);
        assert_eq!(composer.history_index(), None);
        assert!(composer.draft.is_empty());
        assert!(!composer.history_next());
    }
}

#[test]
fn undo_and_redo_exit_history_browsing_when_buffer_changes() {
    let mut composer = composer_with_recalled_history();
    composer.editor_mut().insert_char('!');
    assert_eq!(composer.history_index(), Some(1));
    assert!(composer.undo());
    assert_eq!(composer.history_index(), None);

    let mut composer = composer_with_recalled_history();
    composer.editor_mut().insert_char('!');
    assert!(composer.editor_mut().undo());
    assert_eq!(composer.history_index(), Some(1));
    assert!(composer.redo());
    assert_eq!(composer.history_index(), None);
}

#[test]
fn starts_with_paste_atom_and_leading_typed_text_respect_atoms() {
    let mut pasted = Composer::new();
    pasted.insert_str("  \n");
    pasted.insert_str("/help\nline2\nline3\nline4\nline5");
    assert!(pasted.starts_with_paste_atom());
    assert_eq!(pasted.leading_typed_text(), "  \n");

    let mut typed_then_paste = Composer::new();
    typed_then_paste.insert_str("/cmd ");
    typed_then_paste.insert_str("line1\nline2\nline3\nline4\nline5");
    assert!(!typed_then_paste.starts_with_paste_atom());
    assert_eq!(typed_then_paste.leading_typed_text(), "/cmd ");

    let mut mention_first = Composer::new();
    mention_first.replace_range_with_mention(0, 0, mention("child-1"));
    assert!(!mention_first.starts_with_paste_atom());
    assert_eq!(mention_first.leading_typed_text(), "");
}

#[test]
fn set_text_undoable_and_prepend_preserve_atoms_and_undo_stack() {
    let mut composer = Composer::new();
    composer.insert_str("before ");
    composer.insert_str("line1\nline2\nline3\nline4\nline5");
    composer.insert_str(" ");
    let at = composer.cursor();
    composer.replace_range_with_mention(at, at, mention("child-1"));
    let original_atoms = composer.atoms().to_vec();
    let original_cursor = composer.cursor();

    composer.set_text_undoable("external replacement");
    assert_eq!(composer.expanded_text(), "external replacement");
    assert!(composer.undo());
    assert_eq!(composer.atoms(), original_atoms.as_slice());
    assert_eq!(composer.cursor(), original_cursor);

    composer.prepend_text_preserving_atoms("queued\n");
    assert!(composer.expanded_text().starts_with("queued\nbefore "));
    assert!(
        composer
            .atoms()
            .iter()
            .any(|atom| matches!(atom, Atom::Paste(_)))
    );
    assert!(
        composer
            .atoms()
            .iter()
            .any(|atom| matches!(atom, Atom::Mention { id, .. } if id == "child-1"))
    );
    assert!(composer.undo());
    assert_eq!(composer.atoms(), original_atoms.as_slice());
    assert_eq!(composer.cursor(), original_cursor);
}

#[test]
fn word_boundary_soft_wrap_prefers_spaces_and_cjk_and_keeps_atoms_exact() {
    // ASCII whitespace break keeps "world" intact on row 1.
    let mut editor = Editor::new();
    editor.set_text("hello world");
    let layout = editor.layout(8);
    let row_texts: Vec<String> = layout
        .rows
        .iter()
        .map(|row| row.cells.iter().map(|c| c.text.as_str()).collect())
        .collect();
    assert_eq!(row_texts, vec!["hello ", "world"]);
    assert_eq!(layout.cursor_positions[6], (1, 0));
    assert_eq!(layout.cursor_positions[11], (1, 5));
    for row in &layout.rows {
        for cell in &row.cells {
            assert_eq!(editor.atoms()[cell.atom].expanded(), cell.text);
        }
    }

    // Unicode non-breaking space also acts as a soft-wrap boundary.
    let mut unicode_ws = Editor::new();
    unicode_ws.set_text("aa\u{00a0}bbcc");
    let ulayout = unicode_ws.layout(5);
    let urows: Vec<String> = ulayout
        .rows
        .iter()
        .map(|row| row.cells.iter().map(|c| c.text.as_str()).collect())
        .collect();
    assert_eq!(urows, vec!["aa\u{00a0}", "bbcc"]);

    // CJK character boundary is allowed when overflowing.
    let mut cjk = Editor::new();
    cjk.set_text("hi你好世界");
    let clayout = cjk.layout(6);
    let crows: Vec<String> = clayout
        .rows
        .iter()
        .map(|row| row.cells.iter().map(|c| c.text.as_str()).collect())
        .collect();
    assert_eq!(crows, vec!["hi你好", "世界"]);

    // Single unbreakable word wider than line width hard-breaks.
    let mut long = Editor::new();
    long.set_text("abcdefghij");
    let llayout = long.layout(4);
    let lrows: Vec<String> = llayout
        .rows
        .iter()
        .map(|row| row.cells.iter().map(|c| c.text.as_str()).collect())
        .collect();
    assert_eq!(lrows, vec!["abcd", "efgh", "ij"]);

    // Mention atoms remain indivisible and wrap whole; trailing space lands on row 2.
    let mut mentioned = Editor::new();
    mentioned.insert_str("hi ");
    let at = mentioned.cursor();
    mentioned.replace_range_with_mention(at, at, mention("child-1"));
    let mlayout = mentioned.layout(8);
    assert_eq!(mlayout.rows.len(), 3);
    assert_eq!(mlayout.rows[0].cells.len(), 3);
    assert_eq!(mlayout.rows[1].cells[0].kind, LayoutCellKind::Mention);
    assert_eq!(mlayout.rows[1].cells[0].text, "@worker:");
    assert_eq!(mlayout.rows[2].cells[0].text, " ");
}

#[test]
fn sticky_vertical_column_survives_short_lines_and_clears_on_horizontal_move_or_edit() {
    let mut editor = Editor::new();
    editor.set_text("abcdefgh\nxy\n12345678");
    // Cursor at end of line 2 (col 8).
    assert_eq!(editor.cursor_position(80), (2, 8));
    assert!(editor.move_up(80));
    assert_eq!(editor.cursor_position(80), (1, 2));
    assert!(editor.move_up(80));
    assert_eq!(editor.cursor_position(80), (0, 8));

    // Moving down across the short line preserves col 8 again.
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor_position(80), (1, 2));
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor_position(80), (2, 8));

    // Horizontal move resets preferred_col to the new column.
    assert!(editor.move_up(80));
    assert_eq!(editor.cursor_position(80), (1, 2));
    assert!(editor.move_left());
    assert_eq!(editor.cursor_position(80), (1, 1));
    assert!(editor.move_up(80));
    assert_eq!(editor.cursor_position(80), (0, 1));

    // Edit resets preferred_col as well.
    editor.move_end();
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor_position(80), (1, 2));
    editor.insert_char('z');
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor_position(80), (2, 3));
}

#[test]
fn word_boundary_undo_coalesces_per_word_and_cap_is_500() {
    assert_eq!(MAX_UNDO, 500);
    let mut editor = Editor::new();
    for ch in "hello  world".chars() {
        editor.insert_char(ch);
    }
    assert!(editor.undo());
    assert_eq!(editor.expanded_text(), "hello  ");
    assert!(editor.undo());
    assert_eq!(editor.expanded_text(), "hello");
    assert!(editor.undo());
    assert_eq!(editor.expanded_text(), "");
    assert!(!editor.undo());
}

#[test]
fn replace_range_with_atoms_preserves_rich_atoms_and_undoes() {
    let mut editor = Editor::new();
    editor.insert_str("a ");
    let paste = PasteBlock::new(1, "l1\nl2\nl3\nl4\nl5");
    let atoms = vec![
        Atom::Paste(paste.clone()),
        Atom::Text(" ".to_string()),
        Atom::Mention {
            kind: TriggerKind::Subsession,
            id: "w1".to_string(),
            label: "worker".to_string(),
            insert_text: "@worker:".to_string(),
        },
    ];
    assert!(editor.replace_range_with_atoms(1, 2, atoms));
    assert!(matches!(editor.atoms()[1], Atom::Paste(ref p) if p.id == paste.id));
    assert!(matches!(editor.atoms()[3], Atom::Mention { ref id, .. } if id == "w1"));
    assert!(editor.undo());
    assert_eq!(editor.expanded_text(), "a ");
    assert!(!editor.replace_range_with_atoms(1, 1, Vec::new()));
}

#[test]
fn kill_ring_accumulates_preserves_atoms_caps_at_64_and_yank_pops() {
    assert_eq!(MAX_KILL_RING, 64);

    // Consecutive backward kills prepend.
    let mut editor = Editor::new();
    editor.set_text("one two three");
    assert!(editor.kill_prev_word());
    assert_eq!(editor.kill_buffer(), "three");
    assert!(editor.kill_prev_word());
    assert_eq!(editor.kill_buffer(), "two three");
    assert_eq!(editor.kill_ring().len(), 1);

    // Consecutive forward kills append.
    let mut fwd = Editor::new();
    fwd.set_text("alpha beta gamma");
    fwd.move_home();
    assert!(fwd.kill_next_word());
    assert_eq!(fwd.kill_buffer(), "alpha");
    assert!(fwd.kill_next_word());
    assert_eq!(fwd.kill_buffer(), "alpha beta");
    assert_eq!(fwd.kill_ring().len(), 1);

    // Yank + Alt+Y yank_pop cycles older entries in place, preserving rich atoms.
    let mut ring = Editor::new();
    ring.insert_str("first");
    ring.kill_prev_word();
    ring.insert_str("l1\nl2\nl3\nl4\nl5");
    ring.kill_prev_word();
    ring.insert_str("third");
    ring.kill_prev_word();
    assert_eq!(ring.kill_ring().len(), 3);
    assert!(ring.yank());
    assert_eq!(ring.expanded_text(), "third");
    assert!(ring.handle_edit_key(KeyStroke::alt('y'), 80));
    assert!(matches!(ring.atoms()[0], Atom::Paste(_)));
    assert_eq!(ring.atoms().len(), 1);
    assert!(ring.handle_edit_key(KeyStroke::alt('y'), 80));
    assert_eq!(ring.expanded_text(), "first");
    assert!(ring.handle_edit_key(KeyStroke::alt('y'), 80));
    assert_eq!(ring.expanded_text(), "third");

    // Non-yank breaks yank_pop.
    ring.move_left();
    assert!(!ring.yank_pop());

    // Cap holds at MAX_KILL_RING.
    let mut capped = Editor::new();
    for i in 0..(MAX_KILL_RING + 10) {
        capped.insert_str(&format!("entry{i}"));
        capped.move_home();
        capped.kill_to_end_of_line();
    }
    assert_eq!(capped.kill_ring().len(), MAX_KILL_RING);
    assert_eq!(capped.kill_buffer(), format!("entry{}", MAX_KILL_RING + 9));
}

#[test]
fn readline_shortcuts_and_smart_word_boundaries_respect_reserved_keys() {
    let mut editor = Editor::new();
    editor.set_text("foo.bar你好 baz");
    assert!(editor.handle_edit_key(KeyStroke::ctrl('a'), 80));
    assert_eq!(editor.cursor(), 0);
    assert!(editor.handle_edit_key(KeyStroke::ctrl('e'), 80));
    assert_eq!(editor.cursor(), editor.atoms().len());

    // Alt+B / Ctrl+Left jump word by word across ASCII, CJK, punctuation.
    assert!(editor.handle_edit_key(KeyStroke::alt('b'), 80));
    assert_eq!(editor.cursor(), 10); // before "baz"
    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::Left, KeyModifiers::CONTROL), 80));
    assert_eq!(editor.cursor(), 7); // before "你好"
    assert!(editor.handle_edit_key(KeyStroke::alt('b'), 80));
    assert_eq!(editor.cursor(), 4); // before "bar"
    assert!(editor.handle_edit_key(KeyStroke::alt('b'), 80));
    assert_eq!(editor.cursor(), 3); // before "."
    assert!(editor.handle_edit_key(KeyStroke::alt('b'), 80));
    assert_eq!(editor.cursor(), 0);

    // Alt+F / Ctrl+Right move forward symmetrically.
    assert!(editor.handle_edit_key(KeyStroke::alt('f'), 80));
    assert_eq!(editor.cursor(), 3);
    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::Right, KeyModifiers::CONTROL), 80));
    assert_eq!(editor.cursor(), 4);
    assert!(editor.handle_edit_key(KeyStroke::alt('f'), 80));
    assert_eq!(editor.cursor(), 7);
    assert!(editor.handle_edit_key(KeyStroke::alt('f'), 80));
    assert_eq!(editor.cursor(), 9);

    // Alt+D kills next word; Alt+Backspace kills previous word.
    assert!(editor.handle_edit_key(KeyStroke::alt('d'), 80));
    assert_eq!(editor.expanded_text(), "foo.bar你好");
    assert!(editor.handle_edit_key(KeyStroke::new(KeyCode::Backspace, KeyModifiers::ALT), 80));
    assert_eq!(editor.expanded_text(), "foo.bar");

    // Reserved keys must decline so app layer handles them.
    assert!(!editor.handle_edit_key(KeyStroke::ctrl('f'), 80));
    assert!(!editor.handle_edit_key(KeyStroke::new(KeyCode::Left, KeyModifiers::ALT), 80));
    assert!(!editor.handle_edit_key(KeyStroke::new(KeyCode::Right, KeyModifiers::ALT), 80));
}

#[test]
fn atom_at_visual_pos_maps_wrapped_cjk_empty_and_past_eol_clicks() {
    let mut composer = Composer::new();
    composer.set_text("hello world\n\nab你好");
    // Width 8 wraps into: "hello ", "world", "", "ab你好".
    assert_eq!(composer.atom_at_visual_pos(8, 0, 0), 0);
    assert_eq!(composer.atom_at_visual_pos(8, 0, 5), 5);
    assert_eq!(composer.atom_at_visual_pos(8, 0, 20), 6);
    assert_eq!(composer.atom_at_visual_pos(8, 1, 0), 6);
    assert_eq!(composer.atom_at_visual_pos(8, 1, 3), 9);
    // Empty line between newlines maps to the second '\n' (index 12).
    assert_eq!(composer.atom_at_visual_pos(8, 2, 0), 12);
    assert_eq!(composer.atom_at_visual_pos(8, 2, 5), 12);
    // CJK wide char at col 2..4 on row 3 ("你" is atom 15).
    assert_eq!(composer.atom_at_visual_pos(8, 3, 2), 15);
    assert_eq!(composer.atom_at_visual_pos(8, 3, 3), 16);
    assert_eq!(
        composer.atom_at_visual_pos(8, 3, 20),
        composer.atoms().len()
    );
    // Out-of-range row clamps to last row.
    assert_eq!(composer.atom_at_visual_pos(8, 99, 0), 13);
}

#[test]
fn soft_wrap_hard_breaks_instead_of_overflowing_width_with_wide_cells() {
    use crate::width::display_width;

    let mut emoji = Editor::new();
    emoji.set_text(" 1234😀");
    let elayout = emoji.layout(5);
    for row in &elayout.rows {
        let w: usize = row.cells.iter().map(|c| display_width(&c.text)).sum();
        assert!(w <= 5, "row width {w} exceeded 5: {row:?}");
    }
    let erows: Vec<String> = elayout
        .rows
        .iter()
        .map(|row| row.cells.iter().map(|c| c.text.as_str()).collect())
        .collect();
    assert_eq!(erows, vec![" 1234", "😀"]);

    let mut mentioned = Editor::new();
    mentioned.insert_str(" 12");
    let at = mentioned.cursor();
    mentioned.replace_range_with_mention(
        at,
        at,
        MentionAtom {
            kind: TriggerKind::Subsession,
            id: "w1".to_string(),
            label: "abc".to_string(),
            insert_text: "@abc".to_string(),
        },
    );
    let mlayout = mentioned.layout(5);
    for row in &mlayout.rows {
        let w: usize = row.cells.iter().map(|c| display_width(&c.text)).sum();
        assert!(w <= 5, "row width {w} exceeded 5: {row:?}");
    }
}

#[test]
fn history_round_trips_paste_and_mention_atoms_across_prev_next() {
    let mut composer = Composer::new();
    composer.insert_str("/quit\nsecond\nline3\nline4\nline5");
    composer.insert_str(" ");
    let at = composer.cursor();
    composer.replace_range_with_mention(at, at, mention("child-1"));
    assert!(composer.starts_with_paste_atom());

    let submitted = composer.atoms().to_vec();
    composer.push_history_atoms(submitted.clone());
    composer.set_text("draft");

    assert!(composer.history_prev());
    assert!(
        composer.starts_with_paste_atom(),
        "recalled history entry must preserve leading Atom::Paste"
    );
    assert!(
        composer
            .atoms()
            .iter()
            .any(|atom| matches!(atom, Atom::Mention { id, .. } if id == "child-1")),
        "recalled history entry must preserve Atom::Mention"
    );
    assert!(composer.history_next());
    assert_eq!(composer.expanded_text(), "draft");

    // Draft paste atom also survives history_prev -> history_next.
    composer.set_text("");
    composer.insert_str("/exit\nl2\nl3\nl4\nl5");
    assert!(composer.starts_with_paste_atom());
    assert!(composer.history_prev());
    assert!(composer.history_next());
    assert!(composer.starts_with_paste_atom());
}
