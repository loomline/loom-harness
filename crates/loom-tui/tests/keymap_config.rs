use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyModifiers};
use loom_tui::{
    Action, BindingTarget, Context, KeyStroke, KeymapSettings, KeymapValue, default_keymap,
    is_reserved_key, key_label, keymap_report, parse_key,
};

fn settings(value: serde_json::Value) -> KeymapSettings {
    serde_json::from_value(value).expect("valid keymap settings shape")
}

fn bind(context: &str, action: &str, value: serde_json::Value) -> KeymapSettings {
    settings(serde_json::json!({ context: { action: value } }))
}

fn stroke(code: KeyCode, modifiers: KeyModifiers) -> KeyStroke {
    KeyStroke::new(code, modifiers)
}

#[test]
fn parser_covers_named_keys_modifiers_fkeys_and_punctuation() {
    let cases = [
        ("enter", KeyCode::Enter, KeyModifiers::NONE, "Enter"),
        ("ESC", KeyCode::Esc, KeyModifiers::NONE, "Esc"),
        ("tab", KeyCode::Tab, KeyModifiers::NONE, "Tab"),
        ("shift+tab", KeyCode::BackTab, KeyModifiers::NONE, "BackTab"),
        ("backtab", KeyCode::BackTab, KeyModifiers::NONE, "BackTab"),
        ("space", KeyCode::Char(' '), KeyModifiers::NONE, "Space"),
        ("up", KeyCode::Up, KeyModifiers::NONE, "Up"),
        ("down", KeyCode::Down, KeyModifiers::NONE, "Down"),
        ("left", KeyCode::Left, KeyModifiers::NONE, "Left"),
        ("right", KeyCode::Right, KeyModifiers::NONE, "Right"),
        ("home", KeyCode::Home, KeyModifiers::NONE, "Home"),
        ("end", KeyCode::End, KeyModifiers::NONE, "End"),
        ("pageup", KeyCode::PageUp, KeyModifiers::NONE, "PageUp"),
        (
            "pagedown",
            KeyCode::PageDown,
            KeyModifiers::NONE,
            "PageDown",
        ),
        (
            "backspace",
            KeyCode::Backspace,
            KeyModifiers::NONE,
            "Backspace",
        ),
        ("delete", KeyCode::Delete, KeyModifiers::NONE, "Delete"),
        ("insert", KeyCode::Insert, KeyModifiers::NONE, "Insert"),
        (
            "ctrl+o",
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
            "Ctrl+O",
        ),
        (
            "CTRL+SHIFT+O",
            KeyCode::Char('O'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            "Ctrl+Shift+O",
        ),
        ("Alt+Enter", KeyCode::Enter, KeyModifiers::ALT, "Alt+Enter"),
        (
            "super+k",
            KeyCode::Char('k'),
            KeyModifiers::SUPER,
            "Super+K",
        ),
        ("f1", KeyCode::F(1), KeyModifiers::NONE, "F1"),
        ("F24", KeyCode::F(24), KeyModifiers::NONE, "F24"),
        ("a", KeyCode::Char('a'), KeyModifiers::NONE, "a"),
        ("A", KeyCode::Char('A'), KeyModifiers::SHIFT, "Shift+A"),
        ("1", KeyCode::Char('1'), KeyModifiers::NONE, "1"),
        ("?", KeyCode::Char('?'), KeyModifiers::NONE, "?"),
        ("/", KeyCode::Char('/'), KeyModifiers::NONE, "/"),
        ("+", KeyCode::Char('+'), KeyModifiers::NONE, "+"),
        (
            "ctrl++",
            KeyCode::Char('+'),
            KeyModifiers::CONTROL,
            "Ctrl++",
        ),
        (
            "ctrl+alt+shift+super+x",
            KeyCode::Char('X'),
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT | KeyModifiers::SUPER,
            "Ctrl+Alt+Shift+Super+X",
        ),
    ];
    for (input, code, modifiers, label) in cases {
        let parsed = parse_key(input).unwrap_or_else(|error| panic!("{input}: {error}"));
        assert_eq!(parsed, stroke(code, modifiers), "{input}");
        assert_eq!(key_label(parsed), label, "{input}");
        let reparsed = parse_key(label).unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(reparsed, parsed, "{input} label round trip");
    }
}

#[test]
fn parser_rejects_malformed_keys_and_chords() {
    let cases = [
        "",
        "   ",
        "ctrl+",
        "ctrl+ctrl+a",
        "hyper+a",
        "ctrl+a+b",
        "ctrl+a enter",
        "ctrl+a enter+b",
        "f0",
        "f25",
        "bogus",
        "ctrl+ab",
        "+a",
        "++",
        "ctrl + a",
    ];
    for input in cases {
        assert!(parse_key(input).is_err(), "expected error for {input:?}");
    }
}

#[test]
fn reserved_keys_are_identified() {
    assert!(is_reserved_key(stroke(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(is_reserved_key(stroke(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL
    )));
    assert!(is_reserved_key(stroke(
        KeyCode::Char('d'),
        KeyModifiers::CONTROL
    )));
    assert!(is_reserved_key(stroke(
        KeyCode::Char('z'),
        KeyModifiers::CONTROL
    )));
    assert!(!is_reserved_key(stroke(KeyCode::Esc, KeyModifiers::ALT)));
    assert!(!is_reserved_key(stroke(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT
    )));
    assert!(!is_reserved_key(stroke(
        KeyCode::Char('o'),
        KeyModifiers::CONTROL
    )));
}

#[test]
fn default_settings_resolve_to_default_keymap() {
    assert_eq!(
        KeymapSettings::default()
            .resolve()
            .expect("defaults resolve"),
        default_keymap()
    );
}

#[test]
fn override_replaces_default_keys_for_action_in_context() {
    let resolved = bind("global", "help", serde_json::json!(["f5"]))
        .resolve()
        .expect("resolves");
    assert_eq!(
        resolved.resolve(
            &[Context::Global, Context::Composer, Context::Transcript],
            stroke(KeyCode::F(5), KeyModifiers::NONE)
        ),
        Some(Action::Help)
    );
    assert_eq!(
        resolved.resolve(
            &[Context::Global, Context::Composer, Context::Transcript],
            stroke(KeyCode::F(1), KeyModifiers::NONE)
        ),
        None
    );
    assert_eq!(
        resolved.resolve(
            &[Context::Global],
            stroke(KeyCode::Char('?'), KeyModifiers::CONTROL)
        ),
        None
    );
}

#[test]
fn override_accepts_single_key_multiple_keys_and_aliases() {
    let resolved = settings(serde_json::json!({
        "global": {
            "toggle_tools": "ctrl+k",
            "toggle_thinking": ["ctrl+shift+t", "alt+t"],
        },
        "composer": {
            "submit": ["enter", "ctrl+s"],
        },
    }))
    .resolve()
    .expect("resolves");
    let main = [Context::Composer, Context::Transcript, Context::Global];
    assert_eq!(
        resolved.resolve(&main, stroke(KeyCode::Char('k'), KeyModifiers::CONTROL)),
        Some(Action::ToggleTools)
    );
    assert_eq!(
        resolved.resolve(&main, stroke(KeyCode::Char('o'), KeyModifiers::CONTROL)),
        None
    );
    for key in [
        stroke(
            KeyCode::Char('T'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        stroke(KeyCode::Char('t'), KeyModifiers::ALT),
    ] {
        assert_eq!(
            resolved.resolve(&[Context::Global], key),
            Some(Action::ToggleThinking)
        );
    }
    assert_eq!(
        resolved.resolve(&main, stroke(KeyCode::Enter, KeyModifiers::NONE)),
        Some(Action::Submit)
    );
    assert_eq!(
        resolved.resolve(&main, stroke(KeyCode::Char('s'), KeyModifiers::CONTROL)),
        Some(Action::Submit)
    );
}

#[test]
fn empty_array_disables_action_and_leaves_unbind_tombstones() {
    let resolved = settings(serde_json::json!({
        "composer": {"submit": [], "history_prev": []},
        "global": {"help": "up"},
    }))
    .resolve()
    .expect("resolves");
    let enter = stroke(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        resolved.binding(Context::Composer, enter),
        Some(BindingTarget::Unbind)
    );
    assert_eq!(
        resolved.resolve(&[Context::Composer, Context::Global], enter),
        None
    );
    let up = stroke(KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(
        resolved.resolve(&[Context::Composer, Context::Global], up),
        None,
        "composer tombstone must stop fallthrough to global"
    );
    assert_eq!(resolved.resolve(&[Context::Global], up), Some(Action::Help));
}

#[test]
fn conflicts_report_config_path() {
    let error = settings(serde_json::json!({
        "global": {
            "toggle_tools": "ctrl+k",
            "toggle_thinking": "ctrl+k",
        },
    }))
    .resolve()
    .expect_err("conflict");
    assert_eq!(
        error.path.as_deref(),
        Some("ui.keymap.global.toggle_thinking")
    );
    let message = error.to_string();
    assert!(
        message.contains("ui.keymap.global.toggle_thinking"),
        "{message}"
    );
    assert!(message.contains("keymap conflict"), "{message}");
    assert!(message.contains("Ctrl+K"), "{message}");

    let error = bind("composer", "toggle_tools", serde_json::json!("enter"))
        .resolve()
        .expect_err("default conflict");
    assert_eq!(
        error.path.as_deref(),
        Some("ui.keymap.composer.toggle_tools")
    );
    assert!(error.to_string().contains("submit"), "{error}");
}

#[test]
fn moving_a_default_action_away_lets_another_action_claim_its_key() {
    let resolved = settings(serde_json::json!({
        "global": {
            "help": "f2",
            "toggle_tools": "f1",
        },
    }))
    .resolve()
    .expect("no conflict after help moves");
    assert_eq!(
        resolved.resolve(
            &[Context::Global],
            stroke(KeyCode::F(1), KeyModifiers::NONE)
        ),
        Some(Action::ToggleTools)
    );
    assert_eq!(
        resolved.resolve(
            &[Context::Global],
            stroke(KeyCode::F(2), KeyModifiers::NONE)
        ),
        Some(Action::Help)
    );
}

#[test]
fn unknown_contexts_actions_and_malformed_keys_report_config_path() {
    let error = bind("bogus", "help", serde_json::json!("f2"))
        .resolve()
        .expect_err("unknown context");
    assert_eq!(error.path.as_deref(), Some("ui.keymap.bogus"));
    assert!(error.to_string().contains("unknown keymap context"));

    let error = bind("global", "bogus", serde_json::json!("f2"))
        .resolve()
        .expect_err("unknown action");
    assert_eq!(error.path.as_deref(), Some("ui.keymap.global.bogus"));
    assert!(error.to_string().contains("unknown keymap action"));

    let error = bind("global", "help", serde_json::json!("f2 f3"))
        .resolve()
        .expect_err("malformed key");
    assert_eq!(error.path.as_deref(), Some("ui.keymap.global.help"));
    assert!(error.to_string().contains("single key combination"));

    let error = bind("global", "help", serde_json::json!(""))
        .resolve()
        .expect_err("empty key value");
    assert_eq!(error.path.as_deref(), Some("ui.keymap.global.help"));
    assert!(error.to_string().contains("empty key binding"));

    let error = bind("global", "help", serde_json::json!(["f2", "ctrl+"]))
        .resolve()
        .expect_err("malformed key in list");
    assert_eq!(error.path.as_deref(), Some("ui.keymap.global.help"));
}

#[test]
fn reserved_keys_cannot_be_rebound_or_unbound() {
    let error = bind("global", "help", serde_json::json!("ctrl+c"))
        .resolve()
        .expect_err("reserved rebound");
    assert_eq!(error.path.as_deref(), Some("ui.keymap.global.help"));
    let message = error.to_string();
    assert!(message.contains("reserved key `Ctrl+C`"), "{message}");

    let error = bind("global", "clear_or_quit", serde_json::json!([]))
        .resolve()
        .expect_err("reserved disabled");
    assert_eq!(
        error.path.as_deref(),
        Some("ui.keymap.global.clear_or_quit")
    );
    assert!(error.to_string().contains("reserved key `Ctrl+C`"));

    let error = bind("global", "clear_or_quit", serde_json::json!("ctrl+k"))
        .resolve()
        .expect_err("reserved replaced");
    assert_eq!(
        error.path.as_deref(),
        Some("ui.keymap.global.clear_or_quit")
    );
    assert!(error.to_string().contains("reserved key `Ctrl+C`"));

    let error = bind("global", "quit", serde_json::json!("ctrl+z"))
        .resolve()
        .expect_err("reserved ctrl+z");
    assert_eq!(error.path.as_deref(), Some("ui.keymap.global.quit"));
    assert!(error.to_string().contains("reserved key `Ctrl+Z`"));

    let error = bind("global", "help", serde_json::json!("esc"))
        .resolve()
        .expect_err("reserved esc");
    assert_eq!(error.path.as_deref(), Some("ui.keymap.global.help"));
    assert!(error.to_string().contains("reserved key `Esc`"));

    let error = bind("modal", "modal_cancel", serde_json::json!([]))
        .resolve()
        .expect_err("reserved modal esc disabled");
    assert_eq!(error.path.as_deref(), Some("ui.keymap.modal.modal_cancel"));

    let error = bind("palette", "palette_dismiss", serde_json::json!("ctrl+d"))
        .resolve()
        .expect_err("reserved ctrl+d");
    assert_eq!(
        error.path.as_deref(),
        Some("ui.keymap.palette.palette_dismiss")
    );

    let same = bind("global", "cancel", serde_json::json!("esc"))
        .resolve()
        .expect("keeping a reserved key on its default action is allowed");
    assert_eq!(
        same.resolve(&[Context::Global], stroke(KeyCode::Esc, KeyModifiers::NONE)),
        Some(Action::Cancel)
    );
}

#[test]
fn report_groups_effective_bindings_and_shows_tombstones() {
    let resolved = settings(serde_json::json!({
        "global": {"help": "f2", "toggle_tools": "ctrl+k"},
        "composer": {"submit": []},
        "vim": {"submit": "enter"},
    }))
    .resolve()
    .expect("resolves");
    let report = keymap_report(&resolved);
    assert!(report.contains("[global]"), "{report}");
    assert!(report.contains("help: F2"), "{report}");
    assert!(report.contains("toggle_tools: Ctrl+K"), "{report}");
    assert!(report.contains("clear_or_quit: Ctrl+C"), "{report}");
    assert!(report.contains("[composer]"), "{report}");
    assert!(
        report.contains("submit: (disabled) [unbound Enter]"),
        "{report}"
    );
    assert!(report.contains("[modal]"), "{report}");
    assert!(report.contains("modal_cancel: Ctrl+C, Esc"), "{report}");
    assert!(report.contains("[vim]"), "{report}");
    assert!(report.contains("submit: Enter"), "{report}");
    assert!(!report.contains("Char("), "{report}");
    assert!(!report.contains("F(2)"), "{report}");
}

#[test]
fn settings_serialize_raw_contexts_for_config_round_trip() {
    let raw = serde_json::json!({
        "global": {"help": ["f2", "f3"]},
        "composer": {"submit": []},
    });
    let parsed: KeymapSettings = serde_json::from_value(raw.clone()).expect("parse raw");
    assert!(!parsed.is_empty());
    assert_eq!(
        parsed.contexts["composer"]["submit"],
        KeymapValue::Multiple(Vec::new())
    );
    let round_trip = serde_json::to_value(&parsed).expect("serialize raw");
    assert_eq!(round_trip, raw);
    assert!(KeymapSettings::default().is_empty());
    let empty: KeymapSettings = serde_json::from_value(serde_json::json!({})).expect("empty");
    assert!(empty.is_empty());
    let map: BTreeMap<String, BTreeMap<String, KeymapValue>> = BTreeMap::new();
    assert_eq!(KeymapSettings { contexts: map }, empty);
}

#[test]
fn transcript_search_action_and_context_are_configurable_and_reported() {
    let default = default_keymap();
    assert_eq!(
        default.resolve(
            &[Context::Global],
            stroke(KeyCode::Char('f'), KeyModifiers::CONTROL)
        ),
        Some(Action::FindInTranscript)
    );
    assert_eq!(
        default.resolve(
            &[Context::Search, Context::Global],
            stroke(KeyCode::Enter, KeyModifiers::NONE)
        ),
        Some(Action::FindNext)
    );
    assert_eq!(
        default.resolve(
            &[Context::Search, Context::Global],
            stroke(KeyCode::Enter, KeyModifiers::SHIFT)
        ),
        Some(Action::FindPrevious)
    );
    let report = keymap_report(&default);
    assert!(report.contains("[search]"), "{report}");
    assert!(
        report
            .lines()
            .any(|line| line.contains("find_next:") && line.contains("Enter")),
        "{report}"
    );
    assert!(
        report
            .lines()
            .any(|line| line.contains("find_previous:") && line.contains("Shift+Enter")),
        "{report}"
    );
    assert!(report.contains("find_in_transcript: Ctrl+F"), "{report}");

    let resolved = settings(serde_json::json!({
        "global": {"find_in_transcript": "f3"},
        "search": {"find_next": "f4", "find_previous": "f5"},
    }))
    .resolve()
    .expect("search bindings resolve");
    assert_eq!(
        resolved.resolve(
            &[Context::Global],
            stroke(KeyCode::F(3), KeyModifiers::NONE)
        ),
        Some(Action::FindInTranscript)
    );
    assert_eq!(
        resolved.resolve(
            &[Context::Search],
            stroke(KeyCode::F(4), KeyModifiers::NONE)
        ),
        Some(Action::FindNext)
    );
    assert_eq!(
        resolved.resolve(
            &[Context::Search],
            stroke(KeyCode::F(5), KeyModifiers::NONE)
        ),
        Some(Action::FindPrevious)
    );
    let custom = keymap_report(&resolved);
    assert!(custom.contains("find_in_transcript: F3"), "{custom}");
    assert!(custom.contains("find_next: F4"), "{custom}");
}

#[test]
fn selection_actions_are_configurable_and_reported() {
    let default = default_keymap();
    assert_eq!(
        default.resolve(
            &[Context::Transcript, Context::Global],
            stroke(KeyCode::F(2), KeyModifiers::NONE)
        ),
        Some(Action::EnterSelectMode)
    );
    assert_eq!(
        default.resolve(
            &[Context::Transcript, Context::Global],
            stroke(KeyCode::F(4), KeyModifiers::NONE)
        ),
        Some(Action::CopySelection)
    );
    let report = keymap_report(&default);
    assert!(report.contains("[transcript]"), "{report}");
    assert!(
        report
            .lines()
            .any(|line| line.contains("enter_select_mode:") && line.contains("F2")),
        "{report}"
    );
    assert!(
        report
            .lines()
            .any(|line| line.contains("copy_selection:") && line.contains("F4")),
        "{report}"
    );

    let resolved = settings(serde_json::json!({
        "transcript": {
            "enter_select_mode": "f6",
            "copy_selection": ["f7", "f8"],
            "scroll_up": [],
        },
    }))
    .resolve()
    .expect("selection bindings resolve");
    assert_eq!(
        resolved.resolve(
            &[Context::Transcript, Context::Global],
            stroke(KeyCode::F(6), KeyModifiers::NONE)
        ),
        Some(Action::EnterSelectMode)
    );
    assert_eq!(
        resolved.resolve(
            &[Context::Transcript, Context::Global],
            stroke(KeyCode::F(2), KeyModifiers::NONE)
        ),
        None
    );
    assert_eq!(
        resolved.resolve(
            &[Context::Transcript, Context::Global],
            stroke(KeyCode::F(7), KeyModifiers::NONE)
        ),
        Some(Action::CopySelection)
    );
    assert_eq!(
        resolved.resolve(
            &[Context::Transcript, Context::Global],
            stroke(KeyCode::F(8), KeyModifiers::NONE)
        ),
        Some(Action::CopySelection)
    );
    assert_eq!(
        resolved.resolve(
            &[Context::Transcript, Context::Global],
            stroke(KeyCode::PageUp, KeyModifiers::NONE)
        ),
        None
    );
    let custom = keymap_report(&resolved);
    assert!(custom.contains("enter_select_mode: F6"), "{custom}");
    assert!(custom.contains("copy_selection: F7, F8"), "{custom}");
    assert!(
        custom
            .lines()
            .any(|line| line.contains("scroll_up:") && line.contains("(disabled)")),
        "{custom}"
    );

    let conflict = bind("transcript", "copy_selection", serde_json::json!("f2"))
        .resolve()
        .expect_err("F2 is bound to enter_select_mode");
    assert_eq!(
        conflict.path.as_deref(),
        Some("ui.keymap.transcript.copy_selection")
    );
}
