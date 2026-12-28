//! Live-preview theme picker helpers and key handling.

use loom_app_client::ThemeDescriptor;
use serde_json::json;

use crate::action::Action;

use super::modal_keys::{ModalKeyOutcome, move_selection};

/// Resolve `theme_name` against advertised descriptors (falling back to built-in
/// `dark`/`light` when `themes` is empty), preserving `fallback.color_depth`.
pub(crate) fn resolve_effective_theme(
    theme_name: Option<&str>,
    themes: &[ThemeDescriptor],
    fallback: crate::theme::Theme,
) -> crate::theme::Theme {
    let builtin;
    let descriptors = if themes.is_empty() {
        builtin = effective_theme_list(&[]);
        builtin.as_slice()
    } else {
        themes
    };
    crate::theme::resolve_theme_descriptor(theme_name, descriptors, fallback)
        .adapt_for_color_depth(fallback.color_depth)
}

/// Effective list of selectable themes: server-advertised descriptors when
/// present, or built-in `dark` and `light` entries otherwise.
pub(crate) fn effective_theme_list(themes: &[ThemeDescriptor]) -> Vec<ThemeDescriptor> {
    if !themes.is_empty() {
        return themes.to_vec();
    }
    vec![
        ThemeDescriptor {
            name: "dark".to_string(),
            description: Some("Built-in dark palette".to_string()),
            data: json!({ "base": "dark" }),
        },
        ThemeDescriptor {
            name: "light".to_string(),
            description: Some("Built-in light palette".to_string()),
            data: json!({ "base": "light" }),
        },
    ]
}

pub(crate) fn theme_picker_key(
    themes: &[ThemeDescriptor],
    selected: &mut usize,
    original_theme: &Option<String>,
    action: Option<Action>,
) -> ModalKeyOutcome {
    match action {
        Some(Action::ModalCancel) => ModalKeyOutcome::CloseWithTheme {
            name: original_theme.clone(),
            confirmed: false,
        },
        Some(Action::ModalUp) => {
            let next = move_selection(*selected, -1, themes.len());
            *selected = next;
            ModalKeyOutcome::PreviewTheme(themes.get(next).map(|t| t.name.clone()))
        }
        Some(Action::ModalDown) => {
            let next = move_selection(*selected, 1, themes.len());
            *selected = next;
            ModalKeyOutcome::PreviewTheme(themes.get(next).map(|t| t.name.clone()))
        }
        Some(Action::ModalConfirm) => match themes.get(*selected) {
            Some(theme) => ModalKeyOutcome::CloseWithTheme {
                name: Some(theme.name.clone()),
                confirmed: true,
            },
            None => ModalKeyOutcome::CloseWithTheme {
                name: original_theme.clone(),
                confirmed: false,
            },
        },
        _ => ModalKeyOutcome::None,
    }
}

#[cfg(test)]
mod tests {
    use crate::app::AppState;
    use crate::input::{KeyStroke, TermInput};
    use crossterm::event::{KeyCode, KeyModifiers};
    use loom_app_client::{SessionInfo, SessionStatus, Snapshot};

    fn test_state() -> AppState {
        AppState::from_snapshot(&Snapshot {
            session_id: "s-theme".to_string(),
            log_epoch: 1,
            seq: 0,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
            messages: Vec::new(),
            history_cursor: None,
            pending_interactions: Vec::new(),
            pending_ui_prompt_count: 0,
            pending_extension_ui: Vec::new(),
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        })
    }

    #[test]
    fn theme_picker_cancel_does_not_mark_preferences_dirty_or_set_hint() {
        let mut state = test_state();
        state.set_theme_name(Some("dark".to_string()));
        state.submit_command("/theme");
        state.handle_term(TermInput::Key(KeyStroke::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        )));
        assert_eq!(state.theme_name.as_deref(), Some("light"));

        // Cancel reverts theme without dirtying prefs or flashing a hint.
        state.handle_term(TermInput::Key(KeyStroke::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        )));
        assert_eq!(state.theme_name.as_deref(), Some("dark"));
        assert!(!state.take_preferences_dirty());
        assert_eq!(state.status_hint, None);

        // Confirm marks prefs dirty and sets status hint.
        state.submit_command("/theme");
        state.handle_term(TermInput::Key(KeyStroke::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        )));
        state.handle_term(TermInput::Key(KeyStroke::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(state.theme_name.as_deref(), Some("light"));
        assert!(state.take_preferences_dirty());
        assert_eq!(state.status_hint.as_deref(), Some("theme: light"));
    }
}
