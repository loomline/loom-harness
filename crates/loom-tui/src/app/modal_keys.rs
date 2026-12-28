//! Pure key and paste handling for each modal dialog.

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    InteractionKind, InteractionResolution, ModelSummary, PendingInteraction,
    PermissionModeDescriptor, PermissionModeRisk, SessionListEntry,
};

use crate::action::Action;
use crate::editor::Composer;
use crate::input::KeyStroke;

use super::effects::{Effect, SessionTarget};
use super::modals::{
    ApprovalChoice, CloseTabChoice, MODAL_SCROLL_PAGE, Modal, PickerMode, filter_models,
    filter_sessions, new_session_target,
};

/// Result of offering one key press to the topmost modal.
pub(crate) enum ModalKeyOutcome {
    /// Key was ignored or only mutated modal-local state.
    None,
    /// Keep the modal open and emit one effect.
    Effect(Effect),
    /// Pop the modal.
    Close,
    /// Pop the modal and emit one effect.
    CloseWith(Effect),
}

enum PickerAction {
    Stay,
    Close,
    CloseWith(Effect),
    Mode(PickerMode),
    ModeWith(PickerMode, Effect),
}

fn ctrl(key: KeyStroke) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
}

fn alt(key: KeyStroke) -> bool {
    key.modifiers.contains(KeyModifiers::ALT)
}

fn ctrl_alt(key: KeyStroke) -> bool {
    ctrl(key) || alt(key)
}

pub(crate) fn plain_char(key: KeyStroke) -> Option<char> {
    if ctrl_alt(key) {
        return None;
    }
    match key.code {
        KeyCode::Char(ch) if !ch.is_control() => Some(ch),
        _ => None,
    }
}

pub(crate) fn move_selection(selected: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let max = len as isize - 1;
    (selected as isize + delta).clamp(0, max) as usize
}

fn single_line_paste(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

fn handle_single_line_key(composer: &mut Composer, key: KeyStroke, width: usize) -> bool {
    // Up/Down are list navigation in pickers, never single-line cursor moves.
    if matches!(key.code, KeyCode::Up | KeyCode::Down) {
        return false;
    }
    composer.handle_edit_key(key, width)
}

fn filter_line_count(contents: Option<&str>) -> usize {
    contents.map_or(0, |text| text.lines().count())
}

fn close_resolved(
    interaction: &PendingInteraction,
    resolution: InteractionResolution,
) -> ModalKeyOutcome {
    ModalKeyOutcome::CloseWith(Effect::ResolveInteraction {
        interaction_id: interaction.id.clone(),
        session_id: interaction.session_id.clone(),
        invocation_id: interaction.invocation_id.clone(),
        operation_id: interaction.operation_id.clone(),
        attempt: interaction.attempt,
        argument_digest: interaction.argument_digest.clone(),
        resolution,
    })
}

impl Modal {
    pub(crate) fn handle_key(
        &mut self,
        key: KeyStroke,
        action: Option<Action>,
        width: usize,
        approval_recorder: bool,
    ) -> ModalKeyOutcome {
        match self {
            Self::Approval {
                interaction,
                selected,
                feedback,
                scroll,
                cached_args,
            } => approval_key(
                interaction,
                selected,
                feedback,
                scroll,
                cached_args,
                approval_recorder,
                key,
                action,
                width,
            ),
            Self::AskUser {
                interaction,
                composer,
                selected_option,
            } => ask_user_key(interaction, composer, selected_option, key, action, width),
            Self::SessionPicker {
                entries,
                filter,
                selected,
                mode,
                current_session,
            } => session_picker_key(
                entries,
                filter,
                selected,
                mode,
                current_session.as_deref(),
                SessionPickerKey { key, action, width },
            ),
            Self::ModelPicker {
                models,
                selected,
                filter,
                ..
            } => model_picker_key(models, selected, filter, key, action, width),
            Self::ThinkingPicker {
                selected, options, ..
            } => thinking_picker_key(options, selected, action),
            Self::PermissionModePicker {
                modes,
                descriptors,
                current,
                selected,
                confirming,
            } => permission_mode_key(
                modes,
                descriptors,
                current.as_deref(),
                selected,
                confirming,
                key,
                action,
            ),
            Self::ForkPicker { choices, selected } => fork_picker_key(choices, selected, action),
            Self::TreePicker {
                tree,
                selected,
                collapsed,
                ..
            } => super::tree::tree_picker_key(tree.as_ref(), selected, collapsed, key, action),
            Self::Info { body, scroll, .. } => {
                let lines = filter_line_count(Some(body.as_str()));
                scroll_view_key(lines, scroll, action)
            }
            Self::CloseTabConfirm { selected } => close_tab_key(selected, action),
            Self::Subsessions(state) => {
                super::subsession_modal::subsessions_modal_key(state, key, action, width)
            }
            Self::Board(state) => super::board_modal::board_modal_key(state, key, action, width),
            Self::Artifacts(state) => super::artifact_modal::artifact_modal_key(state, key, action),
            Self::ExtensionUi {
                request_id,
                session_id,
                controls,
                focus,
                scroll,
                follow_focus,
                submitting,
                error,
                ..
            } => super::extension_ui_keys::extension_ui_key(
                super::extension_ui_keys::ExtensionUiBindings {
                    session_id,
                    request_id,
                },
                super::extension_ui_keys::ExtensionUiKeyState {
                    controls,
                    focus,
                    scroll,
                    follow_focus,
                    submitting,
                    error,
                },
                key,
                action,
                width,
            ),
        }
    }

    /// Route pasted text to the topmost modal's text input, when it has one.
    pub(crate) fn handle_paste(&mut self, text: &str) {
        match self {
            Self::Approval {
                feedback: Some(composer),
                ..
            } => {
                composer.insert_str(&single_line_paste(text));
            }
            Self::AskUser {
                composer,
                selected_option,
                ..
            } => {
                *selected_option = None;
                composer.insert_str(text);
            }
            Self::SessionPicker {
                filter,
                selected,
                mode,
                ..
            } => match mode {
                PickerMode::Browse => {
                    filter.insert_str(&single_line_paste(text));
                    *selected = 0;
                }
                PickerMode::Rename { name, .. } => name.insert_str(&single_line_paste(text)),
                PickerMode::ConfirmDelete { .. } => {}
            },
            Self::ModelPicker {
                filter, selected, ..
            } => {
                filter.insert_str(&single_line_paste(text));
                *selected = 0;
            }
            Self::Subsessions(state) => {
                if matches!(
                    state.mode,
                    super::subsession_modal::SubsessionsModalMode::List
                ) {
                    state.filter.insert_str(&single_line_paste(text));
                    state.selected = 0;
                }
            }
            Self::Board(state) => {
                if matches!(
                    state.mode,
                    super::board_modal::BoardModalMode::Search
                        | super::board_modal::BoardModalMode::Compose
                        | super::board_modal::BoardModalMode::FilterSender
                        | super::board_modal::BoardModalMode::FilterMention
                ) {
                    state.input.insert_str(&single_line_paste(text));
                }
            }
            Self::ExtensionUi {
                controls,
                focus,
                follow_focus,
                submitting,
                ..
            } if !*submitting => {
                super::extension_ui_keys::extension_ui_paste(controls, *focus, text);
                *follow_focus = true;
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn approval_key(
    interaction: &PendingInteraction,
    selected: &mut ApprovalChoice,
    feedback: &mut Option<Composer>,
    scroll: &mut usize,
    cached_args: &mut Option<(usize, Vec<String>)>,
    approval_recorder: bool,
    key: KeyStroke,
    action: Option<Action>,
    width: usize,
) -> ModalKeyOutcome {
    if let Some(composer) = feedback.as_mut() {
        match action {
            Some(Action::ModalCancel) => {
                *feedback = None;
                return ModalKeyOutcome::None;
            }
            Some(Action::ModalConfirm) => {
                let text = composer.expanded_text();
                let trimmed = text.trim();
                let reason = if trimmed.is_empty() {
                    "denied by user".to_string()
                } else {
                    trimmed.to_string()
                };
                return close_resolved(
                    interaction,
                    InteractionResolution::Denied {
                        reason: Some(reason),
                    },
                );
            }
            Some(Action::Cancel | Action::Submit | Action::FollowUp) => {
                return ModalKeyOutcome::None;
            }
            Some(_) | None => {}
        }
        handle_single_line_key(composer, key, width);
        return ModalKeyOutcome::None;
    }
    let allow_always = super::modals::allow_always_enabled(interaction, approval_recorder);
    let max_scroll = super::modals::cached_approval_arg_lines(interaction, width, cached_args)
        .len()
        .saturating_sub(1);
    match action {
        Some(Action::ModalPrev) => {
            *selected = selected.prev();
            if !allow_always && *selected == ApprovalChoice::ApproveAlways {
                *selected = ApprovalChoice::Approve;
            }
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalNext) => {
            *selected = selected.next();
            if !allow_always && *selected == ApprovalChoice::ApproveAlways {
                *selected = ApprovalChoice::Deny;
            }
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalUp) => {
            *scroll = scroll.saturating_sub(1).min(max_scroll);
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalDown) => {
            *scroll = scroll.saturating_add(1).min(max_scroll);
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalPageUp) => {
            *scroll = scroll.saturating_sub(MODAL_SCROLL_PAGE).min(max_scroll);
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalPageDown) => {
            *scroll = scroll.saturating_add(MODAL_SCROLL_PAGE).min(max_scroll);
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalTop) => {
            *scroll = 0;
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalBottom) => {
            *scroll = max_scroll;
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalCancel) => {
            return close_resolved(
                interaction,
                InteractionResolution::Denied {
                    reason: Some("denied by user".to_string()),
                },
            );
        }
        Some(Action::ModalConfirm) => {
            let resolution = match *selected {
                ApprovalChoice::Approve => InteractionResolution::Approved,
                ApprovalChoice::ApproveAlways if allow_always => {
                    InteractionResolution::ApprovedAlways
                }
                ApprovalChoice::ApproveAlways => InteractionResolution::Approved,
                ApprovalChoice::Deny => InteractionResolution::Denied {
                    reason: Some("denied by user".to_string()),
                },
            };
            return close_resolved(interaction, resolution);
        }
        Some(_) => return ModalKeyOutcome::None,
        None => {}
    }
    if let Some(ch) = plain_char(key) {
        match ch.to_ascii_lowercase() {
            'y' => return close_resolved(interaction, InteractionResolution::Approved),
            'a' if allow_always => {
                return close_resolved(interaction, InteractionResolution::ApprovedAlways);
            }
            'n' => {
                return close_resolved(
                    interaction,
                    InteractionResolution::Denied {
                        reason: Some("denied by user".to_string()),
                    },
                );
            }
            'f' => {
                *selected = ApprovalChoice::Deny;
                *feedback = Some(Composer::new());
                return ModalKeyOutcome::None;
            }
            'k' => {
                *scroll = scroll.saturating_sub(1).min(max_scroll);
                return ModalKeyOutcome::None;
            }
            'j' => {
                *scroll = scroll.saturating_add(1).min(max_scroll);
                return ModalKeyOutcome::None;
            }
            _ => {}
        }
    }
    ModalKeyOutcome::None
}

fn ask_user_options(interaction: &PendingInteraction) -> &[String] {
    match &interaction.kind {
        InteractionKind::UserInput { options, .. } => options,
        _ => &[],
    }
}

fn ask_user_key(
    interaction: &PendingInteraction,
    composer: &mut Composer,
    selected_option: &mut Option<usize>,
    key: KeyStroke,
    action: Option<Action>,
    width: usize,
) -> ModalKeyOutcome {
    if action == Some(Action::ModalCancel) {
        return close_resolved(
            interaction,
            InteractionResolution::Denied {
                reason: Some("cancelled".to_string()),
            },
        );
    }
    let options = ask_user_options(interaction);
    if !options.is_empty()
        && let Some(index) = *selected_option
    {
        match action {
            Some(Action::ModalUp) => {
                *selected_option = Some(move_selection(index, -1, options.len()));
                return ModalKeyOutcome::None;
            }
            Some(Action::ModalDown) => {
                *selected_option = Some(move_selection(index, 1, options.len()));
                return ModalKeyOutcome::None;
            }
            Some(Action::ModalConfirm) => {
                if let Some(answer) = options.get(index).cloned() {
                    return close_resolved(interaction, InteractionResolution::Answered { answer });
                }
            }
            _ => {}
        }
    }
    match action {
        Some(Action::ModalNewline) => {
            composer.newline();
            *selected_option = None;
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalConfirm) => {
            let answer = composer.expanded_text();
            if answer.trim().is_empty() {
                return ModalKeyOutcome::None;
            }
            return close_resolved(interaction, InteractionResolution::Answered { answer });
        }
        Some(Action::ModalUp | Action::ModalDown)
        | Some(Action::ModalPrev | Action::ModalNext)
        | Some(Action::ModalTop | Action::ModalBottom)
        | Some(Action::ModalPageUp | Action::ModalPageDown) => {
            if composer.handle_edit_key(key, width) {
                *selected_option = None;
            }
            return ModalKeyOutcome::None;
        }
        Some(Action::Cancel | Action::Submit | Action::FollowUp) => {
            return ModalKeyOutcome::None;
        }
        Some(_) | None => {}
    }
    if composer.handle_edit_key(key, width) {
        *selected_option = None;
    }
    ModalKeyOutcome::None
}

fn selected_session(
    entries: &[SessionListEntry],
    filter: &Composer,
    selected: usize,
) -> Option<SessionListEntry> {
    let filtered = filter_sessions(entries, &filter.expanded_text());
    filtered.get(selected).cloned()
}

struct SessionPickerKey {
    key: KeyStroke,
    action: Option<Action>,
    width: usize,
}

fn session_picker_key(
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
            Some(Action::ModalCancel) => PickerAction::Close,
            Some(Action::ModalConfirm) => {
                let filtered = filter_sessions(entries, &filter.expanded_text());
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
            Some(Action::ModalNewline) => match selected_session(entries, filter, *selected) {
                None => PickerAction::Stay,
                Some(entry) => PickerAction::CloseWith(Effect::OpenSessionInNewTab {
                    target: SessionTarget::Resume(entry.session_id),
                }),
            },
            Some(Action::ModalUp) => {
                let len = filter_sessions(entries, &filter.expanded_text()).len();
                *selected = move_selection(*selected, -1, len);
                PickerAction::Stay
            }
            Some(Action::ModalDown) => {
                let len = filter_sessions(entries, &filter.expanded_text()).len();
                *selected = move_selection(*selected, 1, len);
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
            Some(Action::ModalCancel) => PickerAction::Mode(PickerMode::Browse),
            Some(Action::ModalConfirm) => {
                let trimmed = name.expanded_text().trim().to_string();
                if trimmed.is_empty() {
                    PickerAction::Stay
                } else {
                    PickerAction::ModeWith(
                        PickerMode::Browse,
                        Effect::Rename {
                            session_id: session_id.clone(),
                            name: trimmed,
                        },
                    )
                }
            }
            Some(Action::ModalUp | Action::ModalDown) => PickerAction::Stay,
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
            let confirm = action == Some(Action::ModalConfirm)
                || matches!(letter, Some(ch) if ch.eq_ignore_ascii_case(&'y'));
            let cancel = action == Some(Action::ModalCancel)
                || matches!(letter, Some(ch) if ch.eq_ignore_ascii_case(&'n'));
            if confirm {
                PickerAction::ModeWith(
                    PickerMode::Browse,
                    Effect::DeleteSession(session_id.clone()),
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
            ModalKeyOutcome::Effect(effect)
        }
    }
}

fn model_picker_key(
    models: &[ModelSummary],
    selected: &mut usize,
    filter: &mut Composer,
    key: KeyStroke,
    action: Option<Action>,
    width: usize,
) -> ModalKeyOutcome {
    match action {
        Some(Action::ModalCancel) => ModalKeyOutcome::Close,
        Some(Action::ModalConfirm) => {
            let filtered = filter_models(models, &filter.expanded_text());
            match filtered.get(*selected) {
                Some(model) => ModalKeyOutcome::CloseWith(Effect::SetModel {
                    model: model.id.clone(),
                    provider: Some(model.provider.clone()),
                }),
                None => ModalKeyOutcome::None,
            }
        }
        Some(Action::ModalUp) => {
            let len = filter_models(models, &filter.expanded_text()).len();
            *selected = move_selection(*selected, -1, len);
            ModalKeyOutcome::None
        }
        Some(Action::ModalDown) => {
            let len = filter_models(models, &filter.expanded_text()).len();
            *selected = move_selection(*selected, 1, len);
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

fn thinking_picker_key(
    options: &[String],
    selected: &mut usize,
    action: Option<Action>,
) -> ModalKeyOutcome {
    match action {
        Some(Action::ModalCancel) => ModalKeyOutcome::Close,
        Some(Action::ModalUp) => {
            *selected = move_selection(*selected, -1, options.len());
            ModalKeyOutcome::None
        }
        Some(Action::ModalDown) => {
            *selected = move_selection(*selected, 1, options.len());
            ModalKeyOutcome::None
        }
        Some(Action::ModalConfirm) => match options.get(*selected) {
            Some(level) => ModalKeyOutcome::CloseWith(Effect::SetThinking(level.clone())),
            None => ModalKeyOutcome::None,
        },
        _ => ModalKeyOutcome::None,
    }
}

fn permission_mode_key(
    modes: &[String],
    descriptors: &[PermissionModeDescriptor],
    current: Option<&str>,
    selected: &mut usize,
    confirming: &mut Option<usize>,
    key: KeyStroke,
    action: Option<Action>,
) -> ModalKeyOutcome {
    if let Some(target_idx) = *confirming {
        match action {
            Some(Action::ModalCancel) => {
                *confirming = None;
                return ModalKeyOutcome::None;
            }
            Some(Action::ModalConfirm) => {
                return match modes.get(target_idx) {
                    Some(mode) => {
                        ModalKeyOutcome::CloseWith(Effect::SetPermissionMode(mode.clone()))
                    }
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
                        Some(mode) => {
                            ModalKeyOutcome::CloseWith(Effect::SetPermissionMode(mode.clone()))
                        }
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
        if descriptor.is_some_and(|d| d.disabled_reason.is_some()) {
            return ModalKeyOutcome::None;
        }
        let is_high_risk = descriptor.is_some_and(|d| d.risk == Some(PermissionModeRisk::High));
        if is_high_risk && current != Some(mode.as_str()) {
            *confirming = Some(idx);
            return ModalKeyOutcome::None;
        }
        ModalKeyOutcome::CloseWith(Effect::SetPermissionMode(mode.clone()))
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
        Some(Action::ModalCancel) => ModalKeyOutcome::Close,
        Some(Action::ModalUp) => {
            *selected = move_selection(*selected, -1, modes.len());
            ModalKeyOutcome::None
        }
        Some(Action::ModalDown) => {
            *selected = move_selection(*selected, 1, modes.len());
            ModalKeyOutcome::None
        }
        Some(Action::ModalConfirm) => activate(*selected, confirming),
        _ => ModalKeyOutcome::None,
    }
}

fn fork_picker_key(
    choices: &[super::effects::ForkChoice],
    selected: &mut usize,
    action: Option<Action>,
) -> ModalKeyOutcome {
    match action {
        Some(Action::ModalCancel) => ModalKeyOutcome::Close,
        Some(Action::ModalUp) => {
            *selected = move_selection(*selected, -1, choices.len());
            ModalKeyOutcome::None
        }
        Some(Action::ModalDown) => {
            *selected = move_selection(*selected, 1, choices.len());
            ModalKeyOutcome::None
        }
        Some(Action::ModalConfirm) => match choices.get(*selected) {
            Some(choice) => ModalKeyOutcome::CloseWith(Effect::Fork(choice.entry_id.clone())),
            None => ModalKeyOutcome::Close,
        },
        _ => ModalKeyOutcome::None,
    }
}

fn scroll_view_key(lines: usize, scroll: &mut usize, action: Option<Action>) -> ModalKeyOutcome {
    let max = lines.saturating_sub(1);
    match action {
        Some(Action::ModalCancel | Action::ModalConfirm) => ModalKeyOutcome::Close,
        Some(Action::ModalUp) => {
            *scroll = scroll.saturating_sub(1).min(max);
            ModalKeyOutcome::None
        }
        Some(Action::ModalDown) => {
            *scroll = scroll.saturating_add(1).min(max);
            ModalKeyOutcome::None
        }
        Some(Action::ModalPageUp) => {
            *scroll = scroll.saturating_sub(MODAL_SCROLL_PAGE).min(max);
            ModalKeyOutcome::None
        }
        Some(Action::ModalPageDown) => {
            *scroll = scroll.saturating_add(MODAL_SCROLL_PAGE).min(max);
            ModalKeyOutcome::None
        }
        Some(Action::ModalTop) => {
            *scroll = 0;
            ModalKeyOutcome::None
        }
        Some(Action::ModalBottom) => {
            *scroll = max;
            ModalKeyOutcome::None
        }
        _ => ModalKeyOutcome::None,
    }
}

fn close_tab_key(selected: &mut CloseTabChoice, action: Option<Action>) -> ModalKeyOutcome {
    match action {
        Some(Action::ModalCancel) => ModalKeyOutcome::Close,
        Some(Action::ModalPrev | Action::ModalUp) => {
            *selected = selected.prev();
            ModalKeyOutcome::None
        }
        Some(Action::ModalNext | Action::ModalDown) => {
            *selected = selected.next();
            ModalKeyOutcome::None
        }
        Some(Action::ModalConfirm) => {
            ModalKeyOutcome::CloseWith(Effect::CloseTab { choice: *selected })
        }
        _ => ModalKeyOutcome::None,
    }
}
