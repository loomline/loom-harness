//! Rendering for `Modal::AskUser`: option descriptions, multi-select
//! checkboxes, explicit `"Other"` row, and multi-question wizard with Review.

use std::collections::BTreeSet;

use loom_app_client::{InteractionKind, PendingInteraction, UserInputQuestion};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::AskUserWizard;
use crate::editor::Composer;
use crate::theme::Theme;
use crate::width::{display_width, sanitize_text, truncate_with_ellipsis, wrap_text};

use super::composer::composer_window;
use super::format::sanitize_inline;
use super::modal::{CursorSpec, ModalView, title_with_queue};

const HINTS_ASK_USER: &str =
    "↑/↓ choose · type for free text · Enter submit · Alt+Enter newline · Esc cancel";
const HINTS_ASK_USER_MULTI: &str =
    "↑/↓ choose · Space toggle · 1-9 toggle · Enter submit · Esc cancel";
const HINTS_ASK_USER_WIZARD: &str = "Tab/Shift+Tab step · ↑/↓ choose · Enter next · Esc cancel";
const HINTS_ASK_USER_REVIEW: &str = "Enter submit all · Shift+Tab back · Esc cancel";

fn line_with_style(text: String, style: Style) -> Line<'static> {
    Line::from(Span::styled(text, style))
}

fn wrap_text_line(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    wrap_text(&sanitize_text(text), width.max(1))
        .into_iter()
        .map(|row| line_with_style(row, style))
        .collect()
}

pub(super) struct AskUserViewArgs<'a> {
    pub interaction: &'a PendingInteraction,
    pub composer: &'a Composer,
    pub selected_option: Option<usize>,
    pub multi_selected: &'a BTreeSet<usize>,
    pub wizard: Option<&'a AskUserWizard>,
    pub queue_position: Option<(usize, usize)>,
}

struct OptionListArgs<'a> {
    options: &'a [String],
    option_descriptions: &'a [String],
    multi_select: bool,
    selected_option: Option<usize>,
    multi_selected: &'a BTreeSet<usize>,
}

fn push_options(
    lines: &mut Vec<Line<'static>>,
    args: OptionListArgs<'_>,
    width: usize,
    theme: &Theme,
) {
    let OptionListArgs {
        options,
        option_descriptions,
        multi_select,
        selected_option,
        multi_selected,
    } = args;
    let other_index = options.len();
    for (index, option) in options.iter().enumerate() {
        let selected = selected_option == Some(index);
        let marker = if selected { "› " } else { "  " };
        let label = if multi_select {
            let check = if multi_selected.contains(&index) {
                "[x]"
            } else {
                "[ ]"
            };
            format!(
                "{marker}{check} [{}] {}",
                index + 1,
                sanitize_inline(option)
            )
        } else {
            format!("{marker}[{}] {}", index + 1, sanitize_inline(option))
        };
        if selected {
            let truncated = truncate_with_ellipsis(&label, width);
            let used = display_width(&truncated);
            let mut spans = vec![Span::styled(truncated, theme.selection)];
            if used < width {
                spans.push(Span::styled(" ".repeat(width - used), theme.selection));
            }
            lines.push(Line::from(spans));
        } else {
            lines.push(line_with_style(
                truncate_with_ellipsis(&label, width),
                theme.dim,
            ));
        }
        if let Some(desc) = option_descriptions
            .get(index)
            .map(String::as_str)
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            let indent = if multi_select { "        " } else { "      " };
            lines.extend(wrap_text_line(
                &format!("{indent}{}", sanitize_inline(desc)),
                width,
                theme.dim,
            ));
        }
    }
    // Explicit "Other" row lets users explicitly switch focus into free text.
    let other_selected = selected_option == Some(other_index);
    let other_text = if other_selected {
        "› Other"
    } else {
        "  Other"
    };
    if other_selected {
        let truncated = truncate_with_ellipsis(other_text, width);
        let used = display_width(&truncated);
        let mut spans = vec![Span::styled(truncated, theme.selection)];
        if used < width {
            spans.push(Span::styled(" ".repeat(width - used), theme.selection));
        }
        lines.push(Line::from(spans));
    } else {
        lines.push(line_with_style(
            truncate_with_ellipsis(other_text, width),
            theme.dim,
        ));
    }
    if selected_option.is_none() {
        lines.push(line_with_style(
            truncate_with_ellipsis("typing switches to free text", width),
            theme.dim,
        ));
    }
}

fn push_composer_section(
    lines: &mut Vec<Line<'static>>,
    top: Vec<Line<'static>>,
    composer: &Composer,
    focused: bool,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> Option<CursorSpec> {
    let mut cursor = None;
    let composer_cap = 4.min(body_cap.saturating_sub(1));
    if composer_cap == 0 {
        lines.extend(top.into_iter().take(body_cap));
        return None;
    }
    let rendered = composer.render(width, theme);
    let (offset, rows) = composer_window(
        rendered.lines.len(),
        rendered.cursor_row as usize,
        composer_cap,
    );
    let reserved = 1 + rows;
    let top_budget = body_cap.saturating_sub(reserved);
    let mut top = top;
    if top.len() > top_budget {
        top.truncate(top_budget.saturating_sub(1));
        if top_budget > 0 {
            top.push(line_with_style("…".to_string(), theme.dim));
        }
    }
    lines.extend(top);
    lines.push(line_with_style("answer:".to_string(), theme.dim));
    let composer_row_start = lines.len();
    for line in rendered.lines.iter().skip(offset).take(rows) {
        lines.push(line.clone());
    }
    if focused {
        let cursor_row = rendered.cursor_row as usize;
        if cursor_row >= offset && cursor_row < offset + rows {
            cursor = Some(CursorSpec {
                row: composer_row_start + (cursor_row - offset),
                col: rendered.cursor_col as usize,
            });
        }
    }
    cursor
}

pub(super) fn ask_user_view(
    args: AskUserViewArgs<'_>,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let AskUserViewArgs {
        interaction,
        composer,
        selected_option,
        multi_selected,
        wizard,
        queue_position,
    } = args;
    let (prompt, options, option_descriptions, multi_select, questions) = match &interaction.kind {
        InteractionKind::UserInput {
            prompt,
            options,
            option_descriptions,
            multi_select,
            questions,
        } => (
            prompt.as_str(),
            options.as_slice(),
            option_descriptions.as_slice(),
            *multi_select,
            questions.as_slice(),
        ),
        _ => ("", &[][..], &[][..], false, &[][..]),
    };

    if !questions.is_empty()
        && let Some(wiz) = wizard
    {
        return wizard_view(questions, wiz, queue_position, width, body_cap, theme);
    }

    let title = title_with_queue("Input requested", queue_position);
    let hints = if multi_select {
        HINTS_ASK_USER_MULTI
    } else {
        HINTS_ASK_USER
    };
    let mut lines = Vec::new();
    if body_cap == 0 {
        return ModalView {
            title,
            lines,
            hints,
            cursor: None,
        };
    }

    let mut top = Vec::new();
    if !prompt.is_empty() {
        top.extend(wrap_text_line(prompt, width, theme.base));
    }
    if !options.is_empty() {
        push_options(
            &mut top,
            OptionListArgs {
                options,
                option_descriptions,
                multi_select,
                selected_option,
                multi_selected,
            },
            width,
            theme,
        );
    }

    let cursor = push_composer_section(
        &mut lines,
        top,
        composer,
        selected_option.is_none(),
        width,
        body_cap,
        theme,
    );
    ModalView {
        title,
        lines,
        hints,
        cursor,
    }
}

fn wizard_view(
    questions: &[UserInputQuestion],
    wiz: &AskUserWizard,
    queue_position: Option<(usize, usize)>,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let total = questions.len();
    if wiz.is_review() {
        let title = title_with_queue("Review", queue_position);
        let mut lines = Vec::new();
        if body_cap > 0 {
            for (idx, (q, step)) in questions.iter().zip(wiz.steps.iter()).enumerate() {
                let heading = if q.header.trim().is_empty() {
                    format!("{}. {}", idx + 1, sanitize_inline(&q.prompt))
                } else {
                    format!("{}. {}", idx + 1, sanitize_inline(&q.header))
                };
                lines.extend(wrap_text_line(&heading, width, theme.accent));
                let formatted = match step.answer_value(&q.options, q.multi_select) {
                    Some(serde_json::Value::String(s)) => sanitize_inline(&s),
                    Some(serde_json::Value::Array(arr)) => arr
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(sanitize_inline)
                        .collect::<Vec<_>>()
                        .join(", "),
                    _ => "(unanswered)".to_string(),
                };
                lines.extend(wrap_text_line(
                    &format!("   {formatted}"),
                    width,
                    theme.base,
                ));
            }
            lines.truncate(body_cap);
        }
        return ModalView {
            title,
            lines,
            hints: HINTS_ASK_USER_REVIEW,
            cursor: None,
        };
    }

    let step_idx = wiz.step;
    let q = &questions[step_idx];
    let step = &wiz.steps[step_idx];
    let base_title = if q.header.trim().is_empty() {
        format!("Question {}/{total}", step_idx + 1)
    } else {
        format!(
            "Question {}/{total} · {}",
            step_idx + 1,
            sanitize_inline(&q.header)
        )
    };
    let title = title_with_queue(&base_title, queue_position);
    let hints = if q.multi_select {
        HINTS_ASK_USER_MULTI
    } else {
        HINTS_ASK_USER_WIZARD
    };
    let mut lines = Vec::new();
    if body_cap == 0 {
        return ModalView {
            title,
            lines,
            hints,
            cursor: None,
        };
    }
    let mut top = Vec::new();
    if !q.prompt.is_empty() {
        top.extend(wrap_text_line(&q.prompt, width, theme.base));
    }
    if !q.options.is_empty() {
        push_options(
            &mut top,
            OptionListArgs {
                options: &q.options,
                option_descriptions: &q.option_descriptions,
                multi_select: q.multi_select,
                selected_option: step.selected_option,
                multi_selected: &step.multi_selected,
            },
            width,
            theme,
        );
    }
    let cursor = push_composer_section(
        &mut lines,
        top,
        &step.composer,
        step.selected_option.is_none(),
        width,
        body_cap,
        theme,
    );
    ModalView {
        title,
        lines,
        hints,
        cursor,
    }
}
