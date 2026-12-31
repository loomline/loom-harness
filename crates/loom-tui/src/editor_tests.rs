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
    assert!(!composer.undo());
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
