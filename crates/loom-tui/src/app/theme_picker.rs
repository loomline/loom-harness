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
        Some(Action::ModalCancel) => ModalKeyOutcome::CloseWithTheme(original_theme.clone()),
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
            Some(theme) => ModalKeyOutcome::CloseWithTheme(Some(theme.name.clone())),
            None => ModalKeyOutcome::CloseWithTheme(original_theme.clone()),
        },
        _ => ModalKeyOutcome::None,
    }
}
