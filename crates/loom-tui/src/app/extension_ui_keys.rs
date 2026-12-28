//! Key, paste, and submit handling for extension custom UI modals.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::ExtensionUiAction;

use crate::action::Action;
use crate::input::KeyStroke;

use super::effects::Effect;
use super::extension_ui::{ExtensionUiControlState, extension_ui_values};
use super::modal_keys::ModalKeyOutcome;
use super::modals::MODAL_SCROLL_PAGE;

fn ctrl_or_alt(key: KeyStroke) -> bool {
    key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

#[derive(Clone, Copy)]
pub(crate) struct ExtensionUiBindings<'a> {
    pub session_id: &'a str,
    pub request_id: &'a str,
}

pub(crate) struct ExtensionUiKeyState<'a> {
    pub controls: &'a mut [ExtensionUiControlState],
    pub focus: &'a mut usize,
    pub scroll: &'a mut usize,
    pub follow_focus: &'a mut bool,
    pub submitting: &'a mut bool,
    pub error: &'a mut Option<String>,
}

fn resolve_effect(
    bindings: ExtensionUiBindings<'_>,
    action: ExtensionUiAction,
    values: BTreeMap<String, serde_json::Value>,
) -> ModalKeyOutcome {
    ModalKeyOutcome::CloseWith(Effect::ExtensionUiResolve {
        session_id: bindings.session_id.to_string(),
        request_id: bindings.request_id.to_string(),
        action,
        values,
    })
}

fn step_focus(focus: &mut usize, len: usize, delta: isize) {
    if len == 0 {
        *focus = 0;
        return;
    }
    let current = (*focus).min(len - 1) as isize;
    *focus = (current + delta).rem_euclid(len as isize) as usize;
}

fn cycle_select(controls: &mut [ExtensionUiControlState], focus: usize, delta: isize) {
    if let Some(ExtensionUiControlState::Select {
        options, selected, ..
    }) = controls.get_mut(focus)
    {
        if options.is_empty() {
            *selected = 0;
        } else {
            let len = options.len() as isize;
            *selected = (*selected as isize + delta).rem_euclid(len) as usize;
        }
    }
}

fn toggle_confirm(controls: &mut [ExtensionUiControlState], focus: usize) {
    if let Some(ExtensionUiControlState::Confirm { value, .. }) = controls.get_mut(focus) {
        *value = !*value;
    }
}

fn set_confirm(controls: &mut [ExtensionUiControlState], focus: usize, value: bool) {
    if let Some(ExtensionUiControlState::Confirm { value: current, .. }) = controls.get_mut(focus) {
        *current = value;
    }
}

fn is_select(controls: &[ExtensionUiControlState], focus: usize) -> bool {
    matches!(
        controls.get(focus),
        Some(ExtensionUiControlState::Select { .. })
    )
}

fn is_confirm(controls: &[ExtensionUiControlState], focus: usize) -> bool {
    matches!(
        controls.get(focus),
        Some(ExtensionUiControlState::Confirm { .. })
    )
}

pub(crate) fn extension_ui_key(
    bindings: ExtensionUiBindings<'_>,
    state: ExtensionUiKeyState<'_>,
    key: KeyStroke,
    action: Option<Action>,
    width: usize,
) -> ModalKeyOutcome {
    let ExtensionUiKeyState {
        controls,
        focus,
        scroll,
        follow_focus,
        submitting,
        error,
    } = state;
    if action == Some(Action::ModalCancel) {
        return resolve_effect(bindings, ExtensionUiAction::Cancelled, BTreeMap::new());
    }
    if *submitting {
        return ModalKeyOutcome::None;
    }
    // Alt+R toggles reveal/mask on a focused secret input.
    if key.modifiers.contains(KeyModifiers::ALT)
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('r' | 'R'))
        && let Some(ExtensionUiControlState::Input {
            secret: true,
            revealed,
            ..
        }) = controls.get_mut(*focus)
    {
        *revealed = !*revealed;
        return ModalKeyOutcome::None;
    }
    // Ctrl+S submits immediately from any field.
    let explicit_submit = key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char('s' | 'S'));
    if explicit_submit {
        *submitting = true;
        *error = None;
        return ModalKeyOutcome::Effect(Effect::ExtensionUiResolve {
            session_id: bindings.session_id.to_string(),
            request_id: bindings.request_id.to_string(),
            action: ExtensionUiAction::Submitted,
            values: extension_ui_values(controls),
        });
    }
    if action == Some(Action::ModalConfirm) {
        if !controls.is_empty() && *focus + 1 < controls.len() {
            *focus += 1;
            *follow_focus = true;
            return ModalKeyOutcome::None;
        }
        *submitting = true;
        *error = None;
        return ModalKeyOutcome::Effect(Effect::ExtensionUiResolve {
            session_id: bindings.session_id.to_string(),
            request_id: bindings.request_id.to_string(),
            action: ExtensionUiAction::Submitted,
            values: extension_ui_values(controls),
        });
    }
    if action == Some(Action::ModalNewline) {
        if let Some(ExtensionUiControlState::Input {
            composer,
            multiline: true,
            ..
        }) = controls.get_mut(*focus)
        {
            composer.newline();
            *follow_focus = true;
        }
        return ModalKeyOutcome::None;
    }
    if controls.is_empty() {
        *focus = 0;
    } else if *focus >= controls.len() {
        *focus = controls.len() - 1;
    }

    // Tab/Shift+Tab always move between controls, including while editing.
    if !ctrl_or_alt(key) && key.code == KeyCode::Tab {
        step_focus(focus, controls.len(), 1);
        *follow_focus = true;
        return ModalKeyOutcome::None;
    }
    if key.code == KeyCode::BackTab {
        step_focus(focus, controls.len(), -1);
        *follow_focus = true;
        return ModalKeyOutcome::None;
    }

    if let Some(ExtensionUiControlState::Input { composer, .. }) = controls.get_mut(*focus) {
        if composer.handle_edit_key(key, width) {
            *follow_focus = true;
            return ModalKeyOutcome::None;
        }
        if !matches!(
            action,
            Some(
                Action::ModalPageUp
                    | Action::ModalPageDown
                    | Action::ModalTop
                    | Action::ModalBottom
            )
        ) {
            return ModalKeyOutcome::None;
        }
    } else if !controls.is_empty() {
        let select = is_select(controls, *focus);
        let confirm = is_confirm(controls, *focus);
        match action {
            Some(Action::ModalUp) => {
                if select {
                    cycle_select(controls, *focus, -1);
                } else {
                    step_focus(focus, controls.len(), -1);
                    *follow_focus = true;
                }
                return ModalKeyOutcome::None;
            }
            Some(Action::ModalDown) => {
                if select {
                    cycle_select(controls, *focus, 1);
                } else {
                    step_focus(focus, controls.len(), 1);
                    *follow_focus = true;
                }
                return ModalKeyOutcome::None;
            }
            Some(Action::ModalPrev | Action::ModalNext) => {
                match key.code {
                    KeyCode::Left => {
                        if select {
                            cycle_select(controls, *focus, -1);
                        } else if confirm {
                            toggle_confirm(controls, *focus);
                        } else {
                            step_focus(focus, controls.len(), -1);
                            *follow_focus = true;
                        }
                    }
                    KeyCode::Right => {
                        if select {
                            cycle_select(controls, *focus, 1);
                        } else if confirm {
                            toggle_confirm(controls, *focus);
                        } else {
                            step_focus(focus, controls.len(), 1);
                            *follow_focus = true;
                        }
                    }
                    _ => {
                        step_focus(
                            focus,
                            controls.len(),
                            if action == Some(Action::ModalNext) {
                                1
                            } else {
                                -1
                            },
                        );
                        *follow_focus = true;
                    }
                }
                return ModalKeyOutcome::None;
            }
            Some(
                Action::ModalPageUp
                | Action::ModalPageDown
                | Action::ModalTop
                | Action::ModalBottom,
            ) => {}
            _ => {
                if action.is_none()
                    && !ctrl_or_alt(key)
                    && let KeyCode::Char(ch) = key.code
                {
                    if ch == ' ' {
                        if confirm {
                            toggle_confirm(controls, *focus);
                        } else if select {
                            cycle_select(controls, *focus, 1);
                        }
                        return ModalKeyOutcome::None;
                    }
                    if confirm && ch.eq_ignore_ascii_case(&'y') {
                        set_confirm(controls, *focus, true);
                        return ModalKeyOutcome::None;
                    }
                    if confirm && ch.eq_ignore_ascii_case(&'n') {
                        set_confirm(controls, *focus, false);
                        return ModalKeyOutcome::None;
                    }
                }
            }
        }
    } else {
        match action {
            Some(Action::ModalUp | Action::ModalPrev) => {
                *scroll = scroll.saturating_sub(1);
                *follow_focus = false;
                return ModalKeyOutcome::None;
            }
            Some(Action::ModalDown | Action::ModalNext) => {
                *scroll = scroll.saturating_add(1);
                *follow_focus = false;
                return ModalKeyOutcome::None;
            }
            _ => {}
        }
    }

    match action {
        Some(Action::ModalUp) => {
            *scroll = scroll.saturating_sub(1);
            *follow_focus = false;
        }
        Some(Action::ModalDown) => {
            *scroll = scroll.saturating_add(1);
            *follow_focus = false;
        }
        Some(Action::ModalPageUp) => {
            *scroll = scroll.saturating_sub(MODAL_SCROLL_PAGE);
            *follow_focus = false;
        }
        Some(Action::ModalPageDown) => {
            *scroll = scroll.saturating_add(MODAL_SCROLL_PAGE);
            *follow_focus = false;
        }
        Some(Action::ModalTop) => {
            *scroll = 0;
            *follow_focus = false;
        }
        Some(Action::ModalBottom) => {
            *scroll = usize::MAX;
            *follow_focus = false;
        }
        _ => {}
    }
    ModalKeyOutcome::None
}

/// Insert pasted text into the focused input, keeping single-line inputs flat.
pub(crate) fn extension_ui_paste(
    controls: &mut [ExtensionUiControlState],
    focus: usize,
    text: &str,
) {
    if let Some(ExtensionUiControlState::Input {
        composer,
        multiline,
        ..
    }) = controls.get_mut(focus)
    {
        if *multiline {
            composer.insert_str(text);
        } else {
            composer.insert_str(&text.replace(['\n', '\r'], " "));
        }
    }
}
