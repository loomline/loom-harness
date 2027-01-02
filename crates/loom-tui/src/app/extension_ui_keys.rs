//! Key, paste, and submit handling for extension custom UI modals.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{ExtensionUiAction, UiAction};

use crate::action::ModalAction;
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
    pub actions: &'a [UiAction],
}

pub(crate) struct ExtensionUiKeyState<'a> {
    pub controls: &'a mut [ExtensionUiControlState],
    pub focus: &'a mut usize,
    pub selected_action: &'a mut usize,
    pub scroll: &'a mut usize,
    pub follow_focus: &'a mut bool,
    pub submitting: &'a mut bool,
    pub error: &'a mut Option<String>,
}

fn resolve_effect(
    bindings: ExtensionUiBindings<'_>,
    action: ExtensionUiAction,
    action_id: Option<String>,
    values: BTreeMap<String, serde_json::Value>,
) -> ModalKeyOutcome {
    ModalKeyOutcome::CloseWith(Effect::ExtensionUiResolve {
        session_id: bindings.session_id.to_string(),
        request_id: bindings.request_id.to_string(),
        action,
        action_id,
        values,
    })
}

fn current_action_id(actions: &[UiAction], selected_action: usize) -> Option<String> {
    actions
        .get(selected_action)
        .or_else(|| actions.first())
        .map(|action| action.id.clone())
}

fn focus_count(controls: &[ExtensionUiControlState], actions: &[UiAction]) -> usize {
    controls.len() + usize::from(!actions.is_empty())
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

fn cycle_multi_select(controls: &mut [ExtensionUiControlState], focus: usize, delta: isize) {
    if let Some(ExtensionUiControlState::MultiSelect {
        options, cursor, ..
    }) = controls.get_mut(focus)
    {
        if options.is_empty() {
            *cursor = 0;
        } else {
            let len = options.len() as isize;
            *cursor = (*cursor as isize + delta).rem_euclid(len) as usize;
        }
    }
}

fn toggle_multi_select(controls: &mut [ExtensionUiControlState], focus: usize) {
    if let Some(ExtensionUiControlState::MultiSelect {
        options,
        selected,
        cursor,
        ..
    }) = controls.get_mut(focus)
    {
        if options.is_empty() {
            return;
        }
        let target = (*cursor).min(options.len() - 1);
        if let Some(pos) = selected.iter().position(|&idx| idx == target) {
            selected.remove(pos);
        } else {
            selected.push(target);
            selected.sort_unstable();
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

fn is_multi_select(controls: &[ExtensionUiControlState], focus: usize) -> bool {
    matches!(
        controls.get(focus),
        Some(ExtensionUiControlState::MultiSelect { .. })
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
    action: Option<ModalAction>,
    width: usize,
) -> ModalKeyOutcome {
    let ExtensionUiKeyState {
        controls,
        focus,
        selected_action,
        scroll,
        follow_focus,
        submitting,
        error,
    } = state;
    if action == Some(ModalAction::Cancel) {
        return resolve_effect(
            bindings,
            ExtensionUiAction::Cancelled,
            None,
            BTreeMap::new(),
        );
    }
    if *submitting {
        return ModalKeyOutcome::None;
    }
    if !bindings.actions.is_empty() && *selected_action >= bindings.actions.len() {
        *selected_action = 0;
    }
    let total_focus = focus_count(controls, bindings.actions);
    let on_action_bar = !bindings.actions.is_empty() && *focus == controls.len();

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
    // Ctrl+G opens the external editor for a focused non-secret input control.
    let open_editor = key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char('g' | 'G'));
    if open_editor
        && !on_action_bar
        && matches!(
            controls.get(*focus),
            Some(ExtensionUiControlState::Input { secret: false, .. })
        )
    {
        return ModalKeyOutcome::Effect(Effect::OpenExternalEditor);
    }
    // Ctrl+S submits immediately from any field using the selected action id (if any).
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
            action_id: current_action_id(bindings.actions, *selected_action),
            values: extension_ui_values(controls),
        });
    }
    if action == Some(ModalAction::Confirm) {
        if total_focus > 0 && *focus + 1 < total_focus {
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
            action_id: current_action_id(bindings.actions, *selected_action),
            values: extension_ui_values(controls),
        });
    }
    if action == Some(ModalAction::Newline) {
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
    if total_focus == 0 {
        *focus = 0;
    } else if *focus >= total_focus {
        *focus = total_focus - 1;
    }

    // Tab/Shift+Tab always move between controls (and the action bar), including while editing.
    if !ctrl_or_alt(key) && key.code == KeyCode::Tab {
        step_focus(focus, total_focus, 1);
        *follow_focus = true;
        return ModalKeyOutcome::None;
    }
    if key.code == KeyCode::BackTab {
        step_focus(focus, total_focus, -1);
        *follow_focus = true;
        return ModalKeyOutcome::None;
    }

    if on_action_bar {
        let len = bindings.actions.len() as isize;
        match action {
            Some(ModalAction::Prev | ModalAction::Up) => {
                *selected_action = (*selected_action as isize - 1).rem_euclid(len) as usize;
                return ModalKeyOutcome::None;
            }
            Some(ModalAction::Next | ModalAction::Down) => {
                *selected_action = (*selected_action as isize + 1).rem_euclid(len) as usize;
                return ModalKeyOutcome::None;
            }
            Some(
                ModalAction::PageUp
                | ModalAction::PageDown
                | ModalAction::Top
                | ModalAction::Bottom,
            ) => {}
            _ => {
                if action.is_none() && !ctrl_or_alt(key) && matches!(key.code, KeyCode::Char(' ')) {
                    *submitting = true;
                    *error = None;
                    return ModalKeyOutcome::Effect(Effect::ExtensionUiResolve {
                        session_id: bindings.session_id.to_string(),
                        request_id: bindings.request_id.to_string(),
                        action: ExtensionUiAction::Submitted,
                        action_id: current_action_id(bindings.actions, *selected_action),
                        values: extension_ui_values(controls),
                    });
                }
                return ModalKeyOutcome::None;
            }
        }
    } else if let Some(ExtensionUiControlState::Input { composer, .. }) = controls.get_mut(*focus) {
        if composer.handle_edit_key(key, width) {
            *follow_focus = true;
            return ModalKeyOutcome::None;
        }
        if !matches!(
            action,
            Some(
                ModalAction::PageUp
                    | ModalAction::PageDown
                    | ModalAction::Top
                    | ModalAction::Bottom
            )
        ) {
            return ModalKeyOutcome::None;
        }
    } else if !controls.is_empty() {
        let select = is_select(controls, *focus);
        let multi = is_multi_select(controls, *focus);
        let confirm = is_confirm(controls, *focus);
        match action {
            Some(ModalAction::Up) => {
                if select {
                    cycle_select(controls, *focus, -1);
                } else if multi {
                    cycle_multi_select(controls, *focus, -1);
                } else {
                    step_focus(focus, total_focus, -1);
                    *follow_focus = true;
                }
                return ModalKeyOutcome::None;
            }
            Some(ModalAction::Down) => {
                if select {
                    cycle_select(controls, *focus, 1);
                } else if multi {
                    cycle_multi_select(controls, *focus, 1);
                } else {
                    step_focus(focus, total_focus, 1);
                    *follow_focus = true;
                }
                return ModalKeyOutcome::None;
            }
            Some(ModalAction::Prev | ModalAction::Next) => {
                match key.code {
                    KeyCode::Left => {
                        if select {
                            cycle_select(controls, *focus, -1);
                        } else if multi {
                            cycle_multi_select(controls, *focus, -1);
                        } else if confirm {
                            toggle_confirm(controls, *focus);
                        } else {
                            step_focus(focus, total_focus, -1);
                            *follow_focus = true;
                        }
                    }
                    KeyCode::Right => {
                        if select {
                            cycle_select(controls, *focus, 1);
                        } else if multi {
                            cycle_multi_select(controls, *focus, 1);
                        } else if confirm {
                            toggle_confirm(controls, *focus);
                        } else {
                            step_focus(focus, total_focus, 1);
                            *follow_focus = true;
                        }
                    }
                    _ => {
                        step_focus(
                            focus,
                            total_focus,
                            if action == Some(ModalAction::Next) {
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
                ModalAction::PageUp
                | ModalAction::PageDown
                | ModalAction::Top
                | ModalAction::Bottom,
            ) => {}
            _ => {
                if action.is_none()
                    && !ctrl_or_alt(key)
                    && let KeyCode::Char(ch) = key.code
                {
                    if ch == ' ' {
                        if confirm {
                            toggle_confirm(controls, *focus);
                        } else if multi {
                            toggle_multi_select(controls, *focus);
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
            Some(ModalAction::Up | ModalAction::Prev) => {
                *scroll = scroll.saturating_sub(1);
                *follow_focus = false;
                return ModalKeyOutcome::None;
            }
            Some(ModalAction::Down | ModalAction::Next) => {
                *scroll = scroll.saturating_add(1);
                *follow_focus = false;
                return ModalKeyOutcome::None;
            }
            _ => {}
        }
    }

    match action {
        Some(ModalAction::Up) => {
            *scroll = scroll.saturating_sub(1);
            *follow_focus = false;
        }
        Some(ModalAction::Down) => {
            *scroll = scroll.saturating_add(1);
            *follow_focus = false;
        }
        Some(ModalAction::PageUp) => {
            *scroll = scroll.saturating_sub(MODAL_SCROLL_PAGE);
            *follow_focus = false;
        }
        Some(ModalAction::PageDown) => {
            *scroll = scroll.saturating_add(MODAL_SCROLL_PAGE);
            *follow_focus = false;
        }
        Some(ModalAction::Top) => {
            *scroll = 0;
            *follow_focus = false;
        }
        Some(ModalAction::Bottom) => {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::Composer;

    fn input_control(id: &str, secret: bool) -> ExtensionUiControlState {
        ExtensionUiControlState::Input {
            id: id.to_string(),
            composer: Composer::new(),
            secret,
            revealed: false,
            multiline: true,
        }
    }

    #[test]
    fn ctrl_g_opens_external_editor_only_for_non_secret_input() {
        let bindings = ExtensionUiBindings {
            session_id: "s1",
            request_id: "req-1",
            actions: &[],
        };
        let ctrl_g = KeyStroke::new(KeyCode::Char('g'), KeyModifiers::CONTROL);

        let mut non_secret = vec![input_control("notes", false)];
        let (mut focus, mut selected_action, mut scroll) = (0, 0, 0);
        let (mut follow_focus, mut submitting, mut error) = (true, false, None);
        let outcome = extension_ui_key(
            bindings,
            ExtensionUiKeyState {
                controls: &mut non_secret,
                focus: &mut focus,
                selected_action: &mut selected_action,
                scroll: &mut scroll,
                follow_focus: &mut follow_focus,
                submitting: &mut submitting,
                error: &mut error,
            },
            ctrl_g,
            None,
            80,
        );
        assert!(matches!(
            outcome,
            ModalKeyOutcome::Effect(Effect::OpenExternalEditor)
        ));

        let mut secret = vec![input_control("token", true)];
        let (mut focus, mut selected_action, mut scroll) = (0, 0, 0);
        let (mut follow_focus, mut submitting, mut error) = (true, false, None);
        let outcome = extension_ui_key(
            bindings,
            ExtensionUiKeyState {
                controls: &mut secret,
                focus: &mut focus,
                selected_action: &mut selected_action,
                scroll: &mut scroll,
                follow_focus: &mut follow_focus,
                submitting: &mut submitting,
                error: &mut error,
            },
            ctrl_g,
            None,
            80,
        );
        assert!(matches!(outcome, ModalKeyOutcome::None));
    }
}
