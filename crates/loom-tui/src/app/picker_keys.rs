//! Pure key handling for picker, scroll-view, and close-tab confirmation modals.

#[path = "picker_fuzzy.rs"]
pub(crate) mod picker_fuzzy;

use crossterm::event::KeyCode;
use loom_app_client::{
    ModelSummary, PermissionModeDescriptor, PermissionModeRisk, SessionListEntry,
};

use crate::action::ModalAction;
use crate::editor::Composer;
use crate::input::KeyStroke;

use super::effects::{Effect, ForkChoice, SessionTarget};
use super::modal_keys::{
    ModalKeyOutcome, alt, ctrl, ctrl_alt, handle_single_line_key, move_selection, plain_char,
};
use super::modals::{
    CloseTabChoice, MODAL_SCROLL_PAGE, PickerMode, filter_models, filter_sessions,
    new_session_target, threaded_sessions,
};

enum PickerAction {
    Stay,
    Close,
    CloseWith(Effect),
    Mode(PickerMode),
    ModeWith(PickerMode, Box<Effect>),
}

fn visible_sessions(entries: &[SessionListEntry], filter: &Composer) -> Vec<SessionListEntry> {
    threaded_sessions(&filter_sessions(entries, &filter.expanded_text()))
        .into_iter()
        .map(|(entry, _)| entry)
        .collect()
}

fn selected_session(
    entries: &[SessionListEntry],
    filter: &Composer,
    selected: usize,
) -> Option<SessionListEntry> {
    visible_sessions(entries, filter).get(selected).cloned()
}

pub(super) struct SessionPickerKey {
    pub key: KeyStroke,
    pub action: Option<ModalAction>,
    pub width: usize,
}

pub(super) fn session_picker_key(
    entries: &[SessionListEntry],
    filter: &mut Composer,
    selected: &mut usize,
    mode: &mut PickerMode,
    current_session: Option<&str>,
    input: SessionPickerKey,
) -> ModalKeyOutcome {
    let SessionPickerKey { key, action, width } = input;
    let picker_action = match mode {
        PickerMode::Browse => match action {
            Some(ModalAction::Cancel) => PickerAction::Close,
            Some(ModalAction::Confirm) => {
                let filtered = visible_sessions(entries, filter);
                match filtered.get(*selected) {
                    None => PickerAction::Stay,
                    Some(entry) if current_session == Some(entry.session_id.as_str()) => {
                        PickerAction::Close
                    }
                    Some(entry) => PickerAction::CloseWith(Effect::OpenSession {
                        target: SessionTarget::Resume(entry.session_id.clone()),
                    }),
                }
            }
            Some(ModalAction::Newline) => match selected_session(entries, filter, *selected) {
                None => PickerAction::Stay,
                Some(entry) => PickerAction::CloseWith(Effect::OpenSessionInNewTab {
                    target: SessionTarget::Resume(entry.session_id),
                }),
            },
            Some(ModalAction::Up) => {
                let len = visible_sessions(entries, filter).len();
                *selected = move_selection(*selected, -1, len);
                PickerAction::Stay
            }
            Some(ModalAction::Down) => {
                let len = visible_sessions(entries, filter).len();
                *selected = move_selection(*selected, 1, len);
                PickerAction::Stay
            }
            Some(ModalAction::PageUp) => {
                let len = visible_sessions(entries, filter).len();
                *selected = move_selection(*selected, -(MODAL_SCROLL_PAGE as isize), len);
                PickerAction::Stay
            }
            Some(ModalAction::PageDown) => {
                let len = visible_sessions(entries, filter).len();
                *selected = move_selection(*selected, MODAL_SCROLL_PAGE as isize, len);
                PickerAction::Stay
            }
            Some(ModalAction::Top) => {
                *selected = 0;
                PickerAction::Stay
            }
            Some(ModalAction::Bottom) => {
                let len = visible_sessions(entries, filter).len();
                *selected = len.saturating_sub(1);
                PickerAction::Stay
            }
            _ => {
                // Single-letter shortcuts (r/d/n) apply while the filter is
                // empty; with a filter typed, Ctrl+R/D/N stay available so the
                // filter can contain those letters.
                let filter_empty = filter.is_empty();
                let shortcut = if action.is_none() {
                    match key.code {
                        KeyCode::Char(ch) if ctrl(key) && !alt(key) => {
                            let lower = ch.to_ascii_lowercase();
                            matches!(lower, 'r' | 'd' | 'n').then_some(lower)
                        }
                        KeyCode::Char(ch) if !ctrl_alt(key) && filter_empty => {
                            let lower = ch.to_ascii_lowercase();
                            matches!(lower, 'r' | 'd' | 'n').then_some(lower)
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(shortcut) = shortcut {
                    match shortcut {
                        'n' => PickerAction::CloseWith(Effect::OpenSession {
                            target: new_session_target(),
                        }),
                        'r' => match selected_session(entries, filter, *selected) {
                            None => PickerAction::Stay,
                            Some(entry) => {
                                let mut name = Composer::new();
                                name.set_text(entry.name.as_deref().unwrap_or(""));
                                PickerAction::Mode(PickerMode::Rename {
                                    session_id: entry.session_id,
                                    name,
                                })
                            }
                        },
                        'd' => match selected_session(entries, filter, *selected) {
                            None => PickerAction::Stay,
                            Some(entry) => PickerAction::Mode(PickerMode::ConfirmDelete {
                                session_id: entry.session_id,
                            }),
                        },
                        _ => PickerAction::Stay,
                    }
                } else {
                    let before = filter.expanded_text();
                    if handle_single_line_key(filter, key, width)
                        && filter.expanded_text() != before
                    {
                        *selected = 0;
                    }
                    PickerAction::Stay
                }
            }
        },
        PickerMode::Rename { session_id, name } => match action {
            Some(ModalAction::Cancel) => PickerAction::Mode(PickerMode::Browse),
            Some(ModalAction::Confirm) => {
                let trimmed = name.expanded_text().trim().to_string();
                if trimmed.is_empty() {
                    PickerAction::Stay
                } else {
                    PickerAction::ModeWith(
                        PickerMode::Browse,
                        Box::new(Effect::Rename {
                            session_id: session_id.clone(),
                            name: trimmed,
                        }),
                    )
                }
            }
            Some(ModalAction::Up | ModalAction::Down) => PickerAction::Stay,
            _ => {
                handle_single_line_key(name, key, width);
                PickerAction::Stay
            }
        },
        PickerMode::ConfirmDelete { session_id } => {
            let letter = if action.is_none() {
                plain_char(key)
            } else {
                None
            };
            let confirm = action == Some(ModalAction::Confirm)
                || matches!(letter, Some(ch) if ch.eq_ignore_ascii_case(&'y'));
            let cancel = action == Some(ModalAction::Cancel)
                || matches!(letter, Some(ch) if ch.eq_ignore_ascii_case(&'n'));
            if confirm {
                PickerAction::ModeWith(
                    PickerMode::Browse,
                    Box::new(Effect::DeleteSession(session_id.clone())),
                )
            } else if cancel {
                PickerAction::Mode(PickerMode::Browse)
            } else {
                PickerAction::Stay
            }
        }
    };

    match picker_action {
        PickerAction::Stay => ModalKeyOutcome::None,
        PickerAction::Close => ModalKeyOutcome::Close,
        PickerAction::CloseWith(effect) => ModalKeyOutcome::CloseWith(effect),
        PickerAction::Mode(new_mode) => {
            *mode = new_mode;
            ModalKeyOutcome::None
        }
        PickerAction::ModeWith(new_mode, effect) => {
            *mode = new_mode;
            ModalKeyOutcome::Effect(*effect)
        }
    }
}

pub(super) fn model_picker_key(
    models: &[ModelSummary],
    selected: &mut usize,
    filter: &mut Composer,
    key: KeyStroke,
    action: Option<ModalAction>,
    width: usize,
) -> ModalKeyOutcome {
    match action {
        Some(ModalAction::Cancel) => ModalKeyOutcome::Close,
        Some(ModalAction::Confirm) => {
            let filtered = filter_models(models, &filter.expanded_text());
            match filtered.get(*selected) {
                Some(model) => ModalKeyOutcome::CloseWith(Effect::SetModel {
                    model: model.id.clone(),
                    provider: Some(model.provider.clone()),
                }),
                None => ModalKeyOutcome::None,
            }
        }
        Some(ModalAction::Up) => {
            let len = filter_models(models, &filter.expanded_text()).len();
            *selected = move_selection(*selected, -1, len);
            ModalKeyOutcome::None
        }
        Some(ModalAction::Down) => {
            let len = filter_models(models, &filter.expanded_text()).len();
            *selected = move_selection(*selected, 1, len);
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageUp) => {
            let len = filter_models(models, &filter.expanded_text()).len();
            *selected = move_selection(*selected, -(MODAL_SCROLL_PAGE as isize), len);
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageDown) => {
            let len = filter_models(models, &filter.expanded_text()).len();
            *selected = move_selection(*selected, MODAL_SCROLL_PAGE as isize, len);
            ModalKeyOutcome::None
        }
        Some(ModalAction::Top) => {
            *selected = 0;
            ModalKeyOutcome::None
        }
        Some(ModalAction::Bottom) => {
            let len = filter_models(models, &filter.expanded_text()).len();
            *selected = len.saturating_sub(1);
            ModalKeyOutcome::None
        }
        _ => {
            let before = filter.expanded_text();
            if handle_single_line_key(filter, key, width) && filter.expanded_text() != before {
                *selected = 0;
            }
            ModalKeyOutcome::None
        }
    }
}

pub(super) fn thinking_picker_key(
    options: &[String],
    selected: &mut usize,
    action: Option<ModalAction>,
) -> ModalKeyOutcome {
    match action {
        Some(ModalAction::Cancel) => ModalKeyOutcome::Close,
        Some(ModalAction::Up) => {
            *selected = move_selection(*selected, -1, options.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::Down) => {
            *selected = move_selection(*selected, 1, options.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageUp) => {
            *selected = move_selection(*selected, -(MODAL_SCROLL_PAGE as isize), options.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageDown) => {
            *selected = move_selection(*selected, MODAL_SCROLL_PAGE as isize, options.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::Top) => {
            *selected = 0;
            ModalKeyOutcome::None
        }
        Some(ModalAction::Bottom) => {
            *selected = options.len().saturating_sub(1);
            ModalKeyOutcome::None
        }
        Some(ModalAction::Confirm) => match options.get(*selected) {
            Some(level) => ModalKeyOutcome::CloseWith(Effect::SetThinking(level.clone())),
            None => ModalKeyOutcome::None,
        },
        _ => ModalKeyOutcome::None,
    }
}

pub(super) fn permission_mode_key(
    modes: &[String],
    descriptors: &[PermissionModeDescriptor],
    current: Option<&str>,
    selected: &mut usize,
    confirming: &mut Option<usize>,
    key: KeyStroke,
    action: Option<ModalAction>,
) -> ModalKeyOutcome {
    if let Some(target_idx) = *confirming {
        match action {
            Some(ModalAction::Cancel) => {
                *confirming = None;
                return ModalKeyOutcome::None;
            }
            Some(ModalAction::Confirm) => {
                return match modes.get(target_idx) {
                    Some(mode) => ModalKeyOutcome::CloseWith(Effect::SetPermissionMode {
                        mode: mode.clone(),
                        quick_switch_id: None,
                    }),
                    None => {
                        *confirming = None;
                        ModalKeyOutcome::None
                    }
                };
            }
            _ => {}
        }
        if let Some(ch) = plain_char(key) {
            match ch.to_ascii_lowercase() {
                'y' => {
                    return match modes.get(target_idx) {
                        Some(mode) => ModalKeyOutcome::CloseWith(Effect::SetPermissionMode {
                            mode: mode.clone(),
                            quick_switch_id: None,
                        }),
                        None => {
                            *confirming = None;
                            ModalKeyOutcome::None
                        }
                    };
                }
                'n' => {
                    *confirming = None;
                    return ModalKeyOutcome::None;
                }
                _ => {}
            }
        }
        return ModalKeyOutcome::None;
    }

    let activate = |idx: usize, confirming: &mut Option<usize>| -> ModalKeyOutcome {
        let Some(mode) = modes.get(idx) else {
            return ModalKeyOutcome::None;
        };
        let descriptor = descriptors.iter().find(|d| d.id == *mode);
        if let Some(reason) = descriptor.and_then(|d| d.disabled_reason.as_deref()) {
            return ModalKeyOutcome::Warning(format!(
                "permission mode `{mode}` is disabled: {reason}"
            ));
        }
        let is_high_risk = descriptor.is_some_and(|d| d.risk == Some(PermissionModeRisk::High));
        if is_high_risk && current != Some(mode.as_str()) {
            *confirming = Some(idx);
            return ModalKeyOutcome::None;
        }
        ModalKeyOutcome::CloseWith(Effect::SetPermissionMode {
            mode: mode.clone(),
            quick_switch_id: None,
        })
    };

    if let Some(ch) = plain_char(key)
        && let Some(digit) = ch.to_digit(10)
        && (1..=9).contains(&digit)
    {
        let idx = (digit - 1) as usize;
        if idx < modes.len() {
            *selected = idx;
            return activate(idx, confirming);
        }
    }

    match action {
        Some(ModalAction::Cancel) => ModalKeyOutcome::Close,
        Some(ModalAction::Up) => {
            *selected = move_selection(*selected, -1, modes.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::Down) => {
            *selected = move_selection(*selected, 1, modes.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageUp) => {
            *selected = move_selection(*selected, -(MODAL_SCROLL_PAGE as isize), modes.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageDown) => {
            *selected = move_selection(*selected, MODAL_SCROLL_PAGE as isize, modes.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::Top) => {
            *selected = 0;
            ModalKeyOutcome::None
        }
        Some(ModalAction::Bottom) => {
            *selected = modes.len().saturating_sub(1);
            ModalKeyOutcome::None
        }
        Some(ModalAction::Confirm) => activate(*selected, confirming),
        _ => ModalKeyOutcome::None,
    }
}

pub(super) fn fork_picker_key(
    choices: &[ForkChoice],
    selected: &mut usize,
    action: Option<ModalAction>,
) -> ModalKeyOutcome {
    match action {
        Some(ModalAction::Cancel) => ModalKeyOutcome::Close,
        Some(ModalAction::Up) => {
            *selected = move_selection(*selected, -1, choices.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::Down) => {
            *selected = move_selection(*selected, 1, choices.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageUp) => {
            *selected = move_selection(*selected, -(MODAL_SCROLL_PAGE as isize), choices.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageDown) => {
            *selected = move_selection(*selected, MODAL_SCROLL_PAGE as isize, choices.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::Top) => {
            *selected = 0;
            ModalKeyOutcome::None
        }
        Some(ModalAction::Bottom) => {
            *selected = choices.len().saturating_sub(1);
            ModalKeyOutcome::None
        }
        Some(ModalAction::Confirm) => match choices.get(*selected) {
            Some(choice) => ModalKeyOutcome::CloseWith(Effect::Fork(choice.entry_id.clone())),
            None => ModalKeyOutcome::Close,
        },
        _ => ModalKeyOutcome::None,
    }
}

pub(super) fn scroll_view_key(
    lines: usize,
    scroll: &mut usize,
    action: Option<ModalAction>,
) -> ModalKeyOutcome {
    let max = lines.saturating_sub(1);
    match action {
        Some(ModalAction::Cancel | ModalAction::Confirm) => ModalKeyOutcome::Close,
        Some(ModalAction::Up) => {
            *scroll = scroll.saturating_sub(1).min(max);
            ModalKeyOutcome::None
        }
        Some(ModalAction::Down) => {
            *scroll = scroll.saturating_add(1).min(max);
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageUp) => {
            *scroll = scroll.saturating_sub(MODAL_SCROLL_PAGE).min(max);
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageDown) => {
            *scroll = scroll.saturating_add(MODAL_SCROLL_PAGE).min(max);
            ModalKeyOutcome::None
        }
        Some(ModalAction::Top) => {
            *scroll = 0;
            ModalKeyOutcome::None
        }
        Some(ModalAction::Bottom) => {
            *scroll = max;
            ModalKeyOutcome::None
        }
        _ => ModalKeyOutcome::None,
    }
}

pub(super) fn close_tab_key(
    selected: &mut CloseTabChoice,
    key: KeyStroke,
    action: Option<ModalAction>,
) -> ModalKeyOutcome {
    match action {
        Some(ModalAction::Cancel) => ModalKeyOutcome::Close,
        Some(ModalAction::Prev | ModalAction::Up) => {
            *selected = selected.prev();
            ModalKeyOutcome::None
        }
        Some(ModalAction::Next | ModalAction::Down) => {
            *selected = selected.next();
            ModalKeyOutcome::None
        }
        Some(ModalAction::Confirm) => {
            ModalKeyOutcome::CloseWith(Effect::CloseTab { choice: *selected })
        }
        _ => {
            if let Some(ch) = plain_char(key) {
                match ch.to_ascii_lowercase() {
                    'c' => {
                        return ModalKeyOutcome::CloseWith(Effect::CloseTab {
                            choice: CloseTabChoice::CancelRunAndClose,
                        });
                    }
                    'l' => {
                        return ModalKeyOutcome::CloseWith(Effect::CloseTab {
                            choice: CloseTabChoice::LeaveRunning,
                        });
                    }
                    _ => {}
                }
            }
            ModalKeyOutcome::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    #[test]
    fn pickers_support_page_and_boundary_navigation() {
        let models: Vec<ModelSummary> = (0..25)
            .map(|i| ModelSummary {
                id: format!("m-{i}"),
                provider: "p".to_string(),
                api: None,
                context_window: 1000,
                max_output_tokens: 256,
                capabilities: None,
                pricing: None,
                base_url_override: None,
                context_window_overridden: None,
            })
            .collect();
        let mut filter = Composer::new();
        let mut selected = 0;
        let key = KeyStroke::new(KeyCode::Null, KeyModifiers::NONE);
        model_picker_key(
            &models,
            &mut selected,
            &mut filter,
            key,
            Some(ModalAction::PageDown),
            40,
        );
        assert_eq!(selected, MODAL_SCROLL_PAGE);
        model_picker_key(
            &models,
            &mut selected,
            &mut filter,
            key,
            Some(ModalAction::Bottom),
            40,
        );
        assert_eq!(selected, 24);
        model_picker_key(
            &models,
            &mut selected,
            &mut filter,
            key,
            Some(ModalAction::PageUp),
            40,
        );
        assert_eq!(selected, 24 - MODAL_SCROLL_PAGE);
        model_picker_key(
            &models,
            &mut selected,
            &mut filter,
            key,
            Some(ModalAction::Top),
            40,
        );
        assert_eq!(selected, 0);

        let options: Vec<String> = (0..20).map(|i| format!("opt-{i}")).collect();
        selected = 0;
        thinking_picker_key(&options, &mut selected, Some(ModalAction::PageDown));
        assert_eq!(selected, MODAL_SCROLL_PAGE);
        thinking_picker_key(&options, &mut selected, Some(ModalAction::Bottom));
        assert_eq!(selected, 19);
        thinking_picker_key(&options, &mut selected, Some(ModalAction::PageUp));
        assert_eq!(selected, 19 - MODAL_SCROLL_PAGE);
        thinking_picker_key(&options, &mut selected, Some(ModalAction::Top));
        assert_eq!(selected, 0);

        selected = 0;
        let mut confirming = None;
        permission_mode_key(
            &options,
            &[],
            None,
            &mut selected,
            &mut confirming,
            key,
            Some(ModalAction::PageDown),
        );
        assert_eq!(selected, MODAL_SCROLL_PAGE);
        permission_mode_key(
            &options,
            &[],
            None,
            &mut selected,
            &mut confirming,
            key,
            Some(ModalAction::Bottom),
        );
        assert_eq!(selected, 19);
        permission_mode_key(
            &options,
            &[],
            None,
            &mut selected,
            &mut confirming,
            key,
            Some(ModalAction::PageUp),
        );
        assert_eq!(selected, 19 - MODAL_SCROLL_PAGE);
        permission_mode_key(
            &options,
            &[],
            None,
            &mut selected,
            &mut confirming,
            key,
            Some(ModalAction::Top),
        );
        assert_eq!(selected, 0);
    }
}
