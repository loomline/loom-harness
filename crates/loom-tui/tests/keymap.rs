use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyModifiers};
use loom_tui::{
    Action, BindingTarget, Context, KeyAction, KeyBinding, KeyMap, KeyStroke, KeymapError,
    default_action, default_keymap,
};

fn ctrl(ch: char) -> KeyStroke {
    KeyStroke::ctrl(ch)
}

#[test]
fn action_ids_are_unique_and_roundtrip() {
    let mut ids = BTreeSet::new();
    for action in Action::ALL {
        assert!(
            ids.insert(action.id()),
            "duplicate action id {}",
            action.id()
        );
        assert_eq!(Action::from_id(action.id()), Some(action.clone()));
        assert_eq!(action.to_string(), action.id());
    }
    assert_eq!(Action::from_id("not_an_action"), None);
    assert_eq!(Action::from_id("modal_cancel"), Some(Action::ModalCancel));
}

#[test]
fn context_ids_precedence_and_resolution_order() {
    let mut ids = BTreeSet::new();
    for context in Context::RESOLUTION_ORDER {
        assert!(ids.insert(context.id()));
        assert_eq!(Context::from_id(context.id()), Some(context));
    }
    assert_eq!(Context::from_id("missing"), None);
    for (index, context) in Context::RESOLUTION_ORDER.iter().enumerate() {
        assert_eq!(context.precedence(), index);
    }
    assert!(Context::Modal.precedence() < Context::Composer.precedence());
    assert!(Context::Composer.precedence() < Context::Global.precedence());
}

#[test]
fn default_bindings_match_legacy_default_action() {
    let keymap = default_keymap();
    assert!(keymap.validate().is_ok());
    let none = KeyModifiers::NONE;
    let cases = [
        (KeyStroke::new(KeyCode::Enter, none), KeyAction::Submit),
        (
            KeyStroke::new(KeyCode::Enter, KeyModifiers::ALT),
            KeyAction::FollowUp,
        ),
        (KeyStroke::new(KeyCode::Esc, none), KeyAction::Cancel),
        (ctrl('c'), KeyAction::ClearOrQuit),
        (ctrl('d'), KeyAction::Quit),
        (ctrl('o'), KeyAction::ToggleTools),
        (ctrl('t'), KeyAction::ToggleThinking),
        (ctrl('z'), KeyAction::Suspend),
        (KeyStroke::new(KeyCode::PageUp, none), KeyAction::ScrollUp),
        (
            KeyStroke::new(KeyCode::PageDown, none),
            KeyAction::ScrollDown,
        ),
        (KeyStroke::new(KeyCode::Home, none), KeyAction::ScrollTop),
        (KeyStroke::new(KeyCode::End, none), KeyAction::ScrollBottom),
        (KeyStroke::new(KeyCode::Up, none), KeyAction::HistoryPrev),
        (KeyStroke::new(KeyCode::Down, none), KeyAction::HistoryNext),
        (KeyStroke::new(KeyCode::Tab, none), KeyAction::Complete),
        (KeyStroke::new(KeyCode::F(1), none), KeyAction::Help),
        (ctrl('?'), KeyAction::Help),
        (ctrl('/'), KeyAction::Help),
    ];
    let contexts = [Context::Composer, Context::Transcript, Context::Global];
    for (stroke, legacy) in cases {
        assert_eq!(default_action(stroke), Some(legacy));
        let expected: Action = legacy.into();
        assert_eq!(keymap.resolve(&contexts, stroke), Some(expected.clone()));
        assert_eq!(KeyAction::from_action(expected), Some(legacy));
    }
    for stroke in [
        KeyStroke::char('?'),
        KeyStroke::char('a'),
        ctrl('x'),
        KeyStroke::new(KeyCode::Backspace, none),
    ] {
        assert_eq!(default_action(stroke), None);
        assert_eq!(keymap.resolve(&contexts, stroke), None);
    }
    assert_eq!(
        keymap.resolve(&contexts, KeyStroke::new(KeyCode::F(2), KeyModifiers::NONE)),
        Some(Action::EnterSelectMode)
    );
    assert_eq!(
        default_action(KeyStroke::new(KeyCode::F(2), KeyModifiers::NONE)),
        None
    );
    assert_eq!(
        keymap.resolve(&contexts, KeyStroke::new(KeyCode::F(4), KeyModifiers::NONE)),
        Some(Action::CopySelection)
    );
    assert_eq!(
        keymap.resolve(
            &contexts,
            KeyStroke::new(KeyCode::Enter, KeyModifiers::SHIFT)
        ),
        Some(Action::Newline)
    );
    assert_eq!(keymap.resolve(&contexts, ctrl('j')), Some(Action::Newline));
}

#[test]
fn context_precedence_overrides_lower_bindings() {
    let key = KeyStroke::char('x');
    let mut map = KeyMap::new();
    map.bind(Context::Global, key, Action::Help).unwrap();
    map.bind(Context::Composer, key, Action::FollowUp).unwrap();
    map.bind(Context::Palette, key, Action::PaletteAccept)
        .unwrap();
    map.bind(Context::Modal, key, Action::ModalConfirm).unwrap();

    assert_eq!(map.resolve(&[Context::Global], key), Some(Action::Help));
    assert_eq!(
        map.resolve(&[Context::Composer, Context::Global], key),
        Some(Action::FollowUp)
    );
    assert_eq!(
        map.resolve(&[Context::Palette, Context::Composer, Context::Global], key),
        Some(Action::PaletteAccept)
    );
    assert_eq!(
        map.resolve(&[Context::Global, Context::Composer, Context::Modal], key),
        Some(Action::ModalConfirm)
    );
    assert_eq!(
        map.resolve(&[Context::Composer, Context::Modal, Context::Global], key),
        Some(Action::ModalConfirm)
    );
}

#[test]
fn supports_multiple_bindings_and_explicit_unbinding() {
    let defaults = default_keymap();
    let help_keys: Vec<KeyStroke> = defaults
        .bindings_for_action(Action::Help)
        .map(|binding| binding.key)
        .collect();
    assert_eq!(help_keys.len(), 3);
    assert!(help_keys.contains(&KeyStroke::new(KeyCode::F(1), KeyModifiers::NONE)));
    assert!(help_keys.contains(&ctrl('?')));
    assert!(help_keys.contains(&ctrl('/')));

    let mut map = KeyMap::new();
    map.bind(Context::Global, KeyStroke::char('a'), Action::Help)
        .unwrap();
    map.bind(Context::Global, KeyStroke::char('b'), Action::Help)
        .unwrap();
    assert_eq!(
        map.resolve(&[Context::Global], KeyStroke::char('b')),
        Some(Action::Help)
    );

    map.bind(Context::Composer, KeyStroke::char('a'), Action::Submit)
        .unwrap();
    assert_eq!(
        map.resolve(&[Context::Composer, Context::Global], KeyStroke::char('a')),
        Some(Action::Submit)
    );
    // A higher-context tombstone shadows the lower binding.
    map.unbind(Context::Composer, KeyStroke::char('a'));
    assert_eq!(
        map.binding(Context::Composer, KeyStroke::char('a')),
        Some(BindingTarget::Unbind)
    );
    assert_eq!(map.action(Context::Composer, KeyStroke::char('a')), None);
    assert_eq!(
        map.resolve(&[Context::Composer, Context::Global], KeyStroke::char('a')),
        None
    );
    assert_eq!(
        map.resolve(&[Context::Global], KeyStroke::char('a')),
        Some(Action::Help)
    );

    // Clearing the tombstone restores lower-context resolution.
    map.clear_binding(Context::Composer, KeyStroke::char('a'));
    assert_eq!(
        map.resolve(&[Context::Composer, Context::Global], KeyStroke::char('a')),
        Some(Action::Help)
    );
}

#[test]
fn conflict_validation_is_deterministic() {
    let bindings = vec![
        KeyBinding::action(Context::Global, ctrl('c'), Action::ClearOrQuit),
        KeyBinding::action(Context::Global, ctrl('c'), Action::Quit),
        KeyBinding::action(Context::Composer, KeyStroke::char('x'), Action::Help),
        KeyBinding::action(Context::Composer, KeyStroke::char('x'), Action::Submit),
    ];
    let err = KeyMap::from_bindings(bindings.clone()).unwrap_err();
    match &err {
        KeymapError::Conflicts(conflicts) => {
            assert_eq!(conflicts.len(), 2);
            assert_eq!(conflicts[0].context, Context::Composer);
            assert_eq!(conflicts[1].context, Context::Global);
            assert_eq!(
                conflicts[0].targets,
                vec![
                    BindingTarget::Action(Action::Submit),
                    BindingTarget::Action(Action::Help),
                ]
            );
            assert_eq!(
                conflicts[1].targets,
                vec![
                    BindingTarget::Action(Action::ClearOrQuit),
                    BindingTarget::Action(Action::Quit),
                ]
            );
        }
    }
    let mut reversed = bindings;
    reversed.reverse();
    assert_eq!(KeyMap::from_bindings(reversed).unwrap_err(), err);

    // Identical duplicates are allowed and collapsed; cross-context keys are
    // independent scopes.
    let deduped = KeyMap::from_bindings(vec![
        KeyBinding::action(Context::Global, ctrl('c'), Action::Quit),
        KeyBinding::action(Context::Global, ctrl('c'), Action::Quit),
        KeyBinding::action(Context::Composer, ctrl('c'), Action::Submit),
    ])
    .unwrap();
    assert_eq!(deduped.bindings().len(), 2);

    // An action and an explicit unbind for the same scope+key conflict.
    let err = KeyMap::from_bindings(vec![
        KeyBinding::action(Context::Global, ctrl('c'), Action::Quit),
        KeyBinding::unbind(Context::Global, ctrl('c')),
    ])
    .unwrap_err();
    assert!(matches!(err, KeymapError::Conflicts(conflicts) if conflicts.len() == 1));
}

#[test]
fn strict_bind_rejects_conflicts_without_mutating() {
    let mut map = KeyMap::new();
    let key = ctrl('k');
    map.bind(Context::Global, key, Action::Quit).unwrap();
    let before = map.clone();
    let err = map.bind(Context::Global, key, Action::Help).unwrap_err();
    assert!(matches!(err, KeymapError::Conflicts(_)));
    assert_eq!(map, before);
    // Re-binding the same action is idempotent.
    map.bind(Context::Global, key, Action::Quit).unwrap();
    assert_eq!(map, before);
}
