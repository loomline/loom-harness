//! Structured `AskUser` modal state, option/multi-select handling, multi-step
//! question wizard navigation, and interrupted-draft preservation.

use std::collections::BTreeSet;

use loom_app_client::{
    InteractionKind, InteractionResolution, PendingInteraction, UserInputQuestion,
};

use crate::action::Action;
use crate::editor::Composer;
use crate::input::KeyStroke;

use super::modal_keys::{ModalKeyOutcome, close_resolved, move_selection, plain_char};
use super::modals::Modal;
use super::state::AppState;

/// Per-step state inside a multi-question `AskUser` wizard.
#[derive(Debug, Clone)]
pub struct AskUserStepState {
    /// Highlighted row when browsing options (`0..options.len()` for options,
    /// `options.len()` for the `"Other"` row), or `None` when the free-text
    /// composer has focus.
    pub selected_option: Option<usize>,
    /// Selected option indices when `multi_select` is enabled.
    pub multi_selected: BTreeSet<usize>,
    /// Multiline free-text editor for this step.
    pub composer: Composer,
}

impl AskUserStepState {
    /// Build initial state for one question with `has_options`.
    pub fn new(has_options: bool) -> Self {
        Self {
            selected_option: has_options.then_some(0),
            multi_selected: BTreeSet::new(),
            composer: Composer::new(),
        }
    }

    /// Format this step's answer string (or `None` when unanswered).
    pub(crate) fn answer_value(
        &self,
        options: &[String],
        multi_select: bool,
    ) -> Option<serde_json::Value> {
        let free_text = self.composer.expanded_text();
        let trimmed = free_text.trim();
        if multi_select {
            let mut chosen: Vec<String> = self
                .multi_selected
                .iter()
                .filter_map(|&idx| options.get(idx).cloned())
                .collect();
            if !trimmed.is_empty() {
                chosen.push(free_text);
            }
            if chosen.is_empty() {
                None
            } else {
                Some(serde_json::Value::Array(
                    chosen.into_iter().map(serde_json::Value::String).collect(),
                ))
            }
        } else if let Some(idx) = self.selected_option {
            options.get(idx).cloned().map(serde_json::Value::String)
        } else if !trimmed.is_empty() {
            Some(serde_json::Value::String(free_text))
        } else {
            None
        }
    }
}

/// Wizard state when `InteractionKind::UserInput::questions` is non-empty.
#[derive(Debug, Clone)]
pub struct AskUserWizard {
    /// Current step index: `0..steps.len()` for questions, `steps.len()` for
    /// the final Review confirmation step.
    pub step: usize,
    /// Per-question state aligned with `InteractionKind::UserInput::questions`.
    pub steps: Vec<AskUserStepState>,
}

impl AskUserWizard {
    /// Build initial wizard state from `questions`.
    pub fn from_questions(questions: &[UserInputQuestion]) -> Self {
        Self {
            step: 0,
            steps: questions
                .iter()
                .map(|q| AskUserStepState::new(!q.options.is_empty()))
                .collect(),
        }
    }

    /// True when viewing the final Review step.
    pub fn is_review(&self) -> bool {
        self.step >= self.steps.len()
    }

    /// Build the structured JSON answer payload submitted from the Review step.
    pub fn build_answer_json(&self, questions: &[UserInputQuestion]) -> String {
        let answers: Vec<serde_json::Value> = questions
            .iter()
            .zip(self.steps.iter())
            .map(|(q, state)| {
                let answer = state
                    .answer_value(&q.options, q.multi_select)
                    .unwrap_or(serde_json::Value::Null);
                serde_json::json!({
                    "header": q.header,
                    "prompt": q.prompt,
                    "answer": answer,
                })
            })
            .collect();
        serde_json::json!({ "answers": answers }).to_string()
    }

    /// Extract any unsubmitted non-empty draft text across wizard steps.
    pub(crate) fn draft_text(&self, questions: &[UserInputQuestion]) -> Option<String> {
        let mut parts = Vec::new();
        for (q, step) in questions.iter().zip(self.steps.iter()) {
            let text = step.composer.expanded_text();
            if !text.trim().is_empty() {
                if q.header.trim().is_empty() {
                    parts.push(text);
                } else {
                    parts.push(format!("{}: {text}", q.header));
                }
            }
        }
        (!parts.is_empty()).then(|| parts.join("\n"))
    }
}

/// Extracted single-question fields from an `InteractionKind::UserInput`.
fn user_input_fields(interaction: &PendingInteraction) -> (&[String], bool, &[UserInputQuestion]) {
    match &interaction.kind {
        InteractionKind::UserInput {
            options,
            multi_select,
            questions,
            ..
        } => (options.as_slice(), *multi_select, questions.as_slice()),
        _ => (&[], false, &[]),
    }
}

/// Format multi-select answer for a single question.
fn format_multi_select_answer(
    options: &[String],
    multi_selected: &BTreeSet<usize>,
    composer: &Composer,
) -> Option<String> {
    let mut chosen: Vec<String> = multi_selected
        .iter()
        .filter_map(|&idx| options.get(idx).cloned())
        .collect();
    let free = composer.expanded_text();
    if !free.trim().is_empty() {
        chosen.push(free);
    }
    if chosen.is_empty() {
        None
    } else {
        serde_json::to_string(&chosen).ok()
    }
}

/// Mutable single-question or wizard state for an `AskUser` modal.
pub(crate) struct AskUserKeyState<'a> {
    pub interaction: &'a PendingInteraction,
    pub composer: &'a mut Composer,
    pub selected_option: &'a mut Option<usize>,
    pub multi_selected: &'a mut BTreeSet<usize>,
    pub wizard: &'a mut Option<AskUserWizard>,
}

/// Handle key input for an `AskUser` modal (single question or wizard).
pub(crate) fn ask_user_key(
    state: AskUserKeyState<'_>,
    key: KeyStroke,
    action: Option<Action>,
    width: usize,
) -> ModalKeyOutcome {
    let AskUserKeyState {
        interaction,
        composer,
        selected_option,
        multi_selected,
        wizard,
    } = state;
    if action == Some(Action::ModalCancel) {
        return close_resolved(
            interaction,
            InteractionResolution::Denied {
                reason: Some("cancelled".to_string()),
            },
        );
    }
    let (options, multi_select, questions) = user_input_fields(interaction);
    if !questions.is_empty()
        && let Some(wiz) = wizard.as_mut()
    {
        return wizard_key(interaction, questions, wiz, key, action, width);
    }
    single_question_key(
        interaction,
        SingleQuestionInput {
            options,
            multi_select,
            composer,
            selected_option,
            multi_selected,
        },
        key,
        action,
        width,
    )
    .unwrap_or(ModalKeyOutcome::None)
}

struct SingleQuestionInput<'a> {
    options: &'a [String],
    multi_select: bool,
    composer: &'a mut Composer,
    selected_option: &'a mut Option<usize>,
    multi_selected: &'a mut BTreeSet<usize>,
}

fn single_question_key(
    interaction: &PendingInteraction,
    input: SingleQuestionInput<'_>,
    key: KeyStroke,
    action: Option<Action>,
    width: usize,
) -> Option<ModalKeyOutcome> {
    let SingleQuestionInput {
        options,
        multi_select,
        composer,
        selected_option,
        multi_selected,
    } = input;
    let row_count = if options.is_empty() {
        0
    } else {
        // Explicit "Other" row follows the option rows.
        options.len() + 1
    };
    let other_index = options.len();

    if !options.is_empty()
        && let Some(index) = *selected_option
    {
        // Digit hotkeys [1]-[9] select the matching option while browsing.
        if let Some(ch) = plain_char(key)
            && let Some(digit) = ch.to_digit(10)
            && (1..=9).contains(&digit)
        {
            let target = (digit - 1) as usize;
            if target < options.len() {
                if multi_select {
                    *selected_option = Some(target);
                    toggle_multi(multi_selected, target);
                    return Some(ModalKeyOutcome::None);
                }
                if let Some(answer) = options.get(target).cloned() {
                    return Some(close_resolved(
                        interaction,
                        InteractionResolution::Answered { answer },
                    ));
                }
            }
        }
        // Space toggles the highlighted checkbox in multi-select mode.
        if multi_select && plain_char(key) == Some(' ') && index < options.len() {
            toggle_multi(multi_selected, index);
            return Some(ModalKeyOutcome::None);
        }
        match action {
            Some(Action::ModalUp) => {
                *selected_option = Some(move_selection(index, -1, row_count));
                return Some(ModalKeyOutcome::None);
            }
            Some(Action::ModalDown) => {
                *selected_option = Some(move_selection(index, 1, row_count));
                return Some(ModalKeyOutcome::None);
            }
            Some(Action::ModalConfirm) => {
                if index == other_index {
                    *selected_option = None;
                    return Some(ModalKeyOutcome::None);
                }
                if multi_select {
                    if let Some(answer) =
                        format_multi_select_answer(options, multi_selected, composer)
                    {
                        return Some(close_resolved(
                            interaction,
                            InteractionResolution::Answered { answer },
                        ));
                    }
                    return Some(ModalKeyOutcome::None);
                }
                if let Some(answer) = options.get(index).cloned() {
                    return Some(close_resolved(
                        interaction,
                        InteractionResolution::Answered { answer },
                    ));
                }
            }
            _ => {}
        }
    }

    match action {
        Some(Action::ModalNewline) => {
            composer.newline();
            *selected_option = None;
            return Some(ModalKeyOutcome::None);
        }
        Some(Action::ModalConfirm) => {
            if multi_select {
                if let Some(answer) = format_multi_select_answer(options, multi_selected, composer)
                {
                    return Some(close_resolved(
                        interaction,
                        InteractionResolution::Answered { answer },
                    ));
                }
                return Some(ModalKeyOutcome::None);
            }
            let answer = composer.expanded_text();
            if answer.trim().is_empty() {
                return Some(ModalKeyOutcome::None);
            }
            return Some(close_resolved(
                interaction,
                InteractionResolution::Answered { answer },
            ));
        }
        Some(Action::ModalUp)
            if selected_option.is_none()
                && !options.is_empty()
                && composer.cursor_position(width.max(1)).0 == 0 =>
        {
            // Exit free-text focus back up to the "Other" row.
            *selected_option = Some(other_index);
            return Some(ModalKeyOutcome::None);
        }
        Some(Action::ModalUp | Action::ModalDown)
        | Some(Action::ModalPrev | Action::ModalNext)
        | Some(Action::ModalTop | Action::ModalBottom)
        | Some(Action::ModalPageUp | Action::ModalPageDown) => {
            if composer.handle_edit_key(key, width) {
                *selected_option = None;
            }
            return Some(ModalKeyOutcome::None);
        }
        Some(Action::Cancel | Action::Submit | Action::FollowUp) => {
            return Some(ModalKeyOutcome::None);
        }
        Some(_) | None => {}
    }
    if composer.handle_edit_key(key, width) {
        *selected_option = None;
    }
    Some(ModalKeyOutcome::None)
}

fn wizard_key(
    interaction: &PendingInteraction,
    questions: &[UserInputQuestion],
    wiz: &mut AskUserWizard,
    key: KeyStroke,
    action: Option<Action>,
    width: usize,
) -> ModalKeyOutcome {
    let total = questions.len();
    let is_tab_key = matches!(
        key.code,
        crossterm::event::KeyCode::Tab | crossterm::event::KeyCode::BackTab
    );
    let browsing_options = wiz.is_review()
        || wiz
            .steps
            .get(wiz.step)
            .is_some_and(|step| step.selected_option.is_some());
    if is_tab_key || browsing_options {
        match action {
            Some(Action::ModalPrev) => {
                wiz.step = wiz.step.saturating_sub(1);
                return ModalKeyOutcome::None;
            }
            Some(Action::ModalNext) => {
                wiz.step = (wiz.step + 1).min(total);
                return ModalKeyOutcome::None;
            }
            _ => {}
        }
    }

    if wiz.is_review() {
        if action == Some(Action::ModalConfirm) {
            let answer = wiz.build_answer_json(questions);
            return close_resolved(interaction, InteractionResolution::Answered { answer });
        }
        if action == Some(Action::ModalUp) && total > 0 {
            wiz.step = total - 1;
        }
        return ModalKeyOutcome::None;
    }

    let step_idx = wiz.step;
    let Some(q) = questions.get(step_idx) else {
        return ModalKeyOutcome::None;
    };
    let Some(step) = wiz.steps.get_mut(step_idx) else {
        return ModalKeyOutcome::None;
    };
    let options = q.options.as_slice();
    let multi_select = q.multi_select;
    let row_count = if options.is_empty() {
        0
    } else {
        options.len() + 1
    };
    let other_index = options.len();

    if !options.is_empty()
        && let Some(index) = step.selected_option
    {
        if let Some(ch) = plain_char(key)
            && let Some(digit) = ch.to_digit(10)
            && (1..=9).contains(&digit)
        {
            let target = (digit - 1) as usize;
            if target < options.len() {
                step.selected_option = Some(target);
                if multi_select {
                    toggle_multi(&mut step.multi_selected, target);
                } else {
                    wiz.step = (step_idx + 1).min(total);
                }
                return ModalKeyOutcome::None;
            }
        }
        if multi_select && plain_char(key) == Some(' ') && index < options.len() {
            toggle_multi(&mut step.multi_selected, index);
            return ModalKeyOutcome::None;
        }
        match action {
            Some(Action::ModalUp) => {
                step.selected_option = Some(move_selection(index, -1, row_count));
                return ModalKeyOutcome::None;
            }
            Some(Action::ModalDown) => {
                step.selected_option = Some(move_selection(index, 1, row_count));
                return ModalKeyOutcome::None;
            }
            Some(Action::ModalConfirm) => {
                if index == other_index {
                    step.selected_option = None;
                } else if !multi_select
                    || !step.multi_selected.is_empty()
                    || !step.composer.expanded_text().trim().is_empty()
                {
                    wiz.step = (step_idx + 1).min(total);
                }
                return ModalKeyOutcome::None;
            }
            _ => {}
        }
    }

    match action {
        Some(Action::ModalNewline) => {
            step.composer.newline();
            step.selected_option = None;
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalConfirm) => {
            let can_advance = if multi_select {
                !step.multi_selected.is_empty() || !step.composer.expanded_text().trim().is_empty()
            } else {
                !step.composer.expanded_text().trim().is_empty()
            };
            if can_advance {
                wiz.step = (step_idx + 1).min(total);
            }
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalUp)
            if step.selected_option.is_none()
                && !options.is_empty()
                && step.composer.cursor_position(width.max(1)).0 == 0 =>
        {
            step.selected_option = Some(other_index);
            return ModalKeyOutcome::None;
        }
        Some(Action::ModalUp | Action::ModalDown)
        | Some(Action::ModalPrev | Action::ModalNext)
        | Some(Action::ModalTop | Action::ModalBottom)
        | Some(Action::ModalPageUp | Action::ModalPageDown) => {
            if step.composer.handle_edit_key(key, width) {
                step.selected_option = None;
            }
            return ModalKeyOutcome::None;
        }
        Some(Action::Cancel | Action::Submit | Action::FollowUp) => {
            return ModalKeyOutcome::None;
        }
        Some(_) | None => {}
    }
    if step.composer.handle_edit_key(key, width) {
        step.selected_option = None;
    }
    ModalKeyOutcome::None
}

/// Route pasted text to the active `AskUser` composer (single question or current wizard step).
pub(crate) fn ask_user_paste(
    composer: &mut Composer,
    selected_option: &mut Option<usize>,
    wizard: &mut Option<AskUserWizard>,
    text: &str,
) {
    if let Some(wiz) = wizard.as_mut() {
        if let Some(step) = wiz.steps.get_mut(wiz.step) {
            step.selected_option = None;
            step.composer.insert_str(text);
        }
        return;
    }
    *selected_option = None;
    composer.insert_str(text);
}

fn toggle_multi(set: &mut BTreeSet<usize>, idx: usize) {
    if !set.remove(&idx) {
        set.insert(idx);
    }
}

/// Extract unsubmitted non-empty draft text from an `AskUser` modal.
pub(crate) fn ask_user_draft(modal: &Modal) -> Option<(String, String)> {
    let Modal::AskUser {
        interaction,
        composer,
        wizard,
        ..
    } = modal
    else {
        return None;
    };
    let draft = if let Some(wiz) = wizard {
        let questions = match &interaction.kind {
            InteractionKind::UserInput { questions, .. } => questions.as_slice(),
            _ => &[],
        };
        wiz.draft_text(questions)
    } else {
        let text = composer.expanded_text();
        (!text.trim().is_empty()).then_some(text)
    }?;
    Some((interaction.id.clone(), draft))
}

impl AppState {
    /// Save unsubmitted draft text when an `AskUser` modal is cancelled or
    /// interrupted so typed answers are never lost.
    pub(crate) fn preserve_ask_user_draft(&mut self, modal: &Modal) {
        let Some((interaction_id, draft)) = ask_user_draft(modal) else {
            return;
        };
        self.ask_user_drafts.insert(interaction_id, draft.clone());
        if self.composer.is_empty() {
            self.composer.set_text(&draft);
            self.vim.reconcile(self.composer.editor_mut());
            self.sync_palette();
        }
        self.status_hint = Some("ask-user draft preserved".to_string());
    }

    /// Remove any saved draft for `interaction_id` once answered.
    pub(crate) fn clear_ask_user_draft(&mut self, interaction_id: &str) {
        self.ask_user_drafts.remove(interaction_id);
    }
}
