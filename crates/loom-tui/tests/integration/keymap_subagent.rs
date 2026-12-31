use crossterm::event::{KeyCode, KeyModifiers};
use loom_tui::{Action, Context, KeyStroke, KeymapSettings, default_keymap, keymap_report};

fn stroke(code: KeyCode, modifiers: KeyModifiers) -> KeyStroke {
    KeyStroke::new(code, modifiers)
}

fn settings(value: serde_json::Value) -> KeymapSettings {
    serde_json::from_value(value).expect("valid keymap settings shape")
}

#[test]
fn default_keymap_binds_alt_o_and_keeps_ctrl_o_for_toggle_tools() {
    let keymap = default_keymap();
    assert!(keymap.validate().is_ok());
    let alt_o = stroke(KeyCode::Char('o'), KeyModifiers::ALT);
    for contexts in [
        &[Context::Global][..],
        &[Context::Composer, Context::Global][..],
        &[Context::Transcript, Context::Global][..],
    ] {
        assert_eq!(
            keymap.resolve(contexts, alt_o),
            Some(Action::ToggleChildPanel)
        );
    }
    assert_eq!(
        keymap.resolve(
            &[Context::Global],
            stroke(KeyCode::Char('o'), KeyModifiers::CONTROL)
        ),
        Some(Action::ToggleTools)
    );
    assert_eq!(
        Action::from_id("toggle_child_panel"),
        Some(Action::ToggleChildPanel)
    );
    assert!(Action::ALL.contains(&Action::ToggleChildPanel));
}

#[test]
fn toggle_child_panel_is_remappable_through_keymap_settings() {
    let raw = serde_json::json!({
        "global": {"toggle_child_panel": "f6"}
    });
    let parsed = settings(raw.clone());
    assert_eq!(
        serde_json::to_value(&parsed).expect("serialize"),
        raw,
        "action name must round-trip through config serialization"
    );
    let resolved = parsed.resolve().expect("resolves");
    let lists = [
        &[Context::Global][..],
        &[Context::Composer, Context::Global][..],
        &[Context::Transcript, Context::Global][..],
    ];
    for contexts in lists {
        assert_eq!(
            resolved.resolve(contexts, stroke(KeyCode::F(6), KeyModifiers::NONE)),
            Some(Action::ToggleChildPanel)
        );
        assert_eq!(
            resolved.resolve(contexts, stroke(KeyCode::Char('o'), KeyModifiers::ALT)),
            None
        );
    }
    assert_eq!(
        resolved.resolve(
            &[Context::Global],
            stroke(KeyCode::Char('o'), KeyModifiers::CONTROL)
        ),
        Some(Action::ToggleTools)
    );
}

#[test]
fn keymap_report_lists_the_toggle_child_panel_binding() {
    let report = keymap_report(&default_keymap());
    assert!(
        report
            .lines()
            .any(|line| line.contains("toggle_child_panel:") && line.contains("Alt+O")),
        "{report}"
    );
    let resolved = settings(serde_json::json!({
        "global": {"toggle_child_panel": []}
    }))
    .resolve()
    .expect("unbind resolves");
    let report = keymap_report(&resolved);
    assert!(
        report
            .lines()
            .any(|line| line.contains("toggle_child_panel: (disabled)")),
        "{report}"
    );
}
