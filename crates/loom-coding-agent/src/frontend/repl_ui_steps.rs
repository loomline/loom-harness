//! Declarative UI step flattening, answer parsing, and prompt formatting for
//! the line REPL extension UI pump.

use loom_protocol::ui::UiAction;
use loom_protocol::{MAX_UI_VALUE_BYTES, UiDocument, UiListItem, UiNode};
use serde_json::Value as JsonValue;

use super::{emit, sanitize_inline};

#[derive(Debug)]
pub(super) enum StaticStep {
    Text {
        text: String,
        link: Option<String>,
    },
    List {
        items: Vec<UiListItem>,
    },
    Progress {
        label: Option<String>,
        current: u64,
        total: Option<u64>,
    },
}

#[derive(Clone, Debug)]
pub(super) enum Field {
    Confirm {
        id: String,
        label: String,
        default: Option<bool>,
    },
    Select {
        id: String,
        label: String,
        options: Vec<String>,
        default: Option<String>,
    },
    MultiSelect {
        id: String,
        label: String,
        options: Vec<String>,
        default: Vec<String>,
    },
    Input {
        id: String,
        label: String,
        placeholder: Option<String>,
        default: Option<String>,
    },
    Action {
        actions: Vec<UiAction>,
    },
}

impl Field {
    pub(super) fn id(&self) -> &str {
        match self {
            Field::Confirm { id, .. }
            | Field::Select { id, .. }
            | Field::MultiSelect { id, .. }
            | Field::Input { id, .. } => id,
            Field::Action { .. } => "",
        }
    }
}

#[derive(Debug)]
pub(super) enum Step {
    Static(StaticStep),
    Field(Field),
}

fn flatten_node(node: &UiNode, steps: &mut Vec<Step>) {
    match node {
        UiNode::Text { text, link } => steps.push(Step::Static(StaticStep::Text {
            text: text.clone(),
            link: link.clone(),
        })),
        UiNode::Markdown { text } => steps.push(Step::Static(StaticStep::Text {
            text: text.clone(),
            link: None,
        })),
        UiNode::Code { language, code } => {
            let text = match language.as_deref().filter(|l| !l.trim().is_empty()) {
                Some(lang) => format!("```{lang}\n{code}\n```"),
                None => code.clone(),
            };
            steps.push(Step::Static(StaticStep::Text { text, link: None }));
        }
        UiNode::Diff { path, diff } => {
            let text = match path.as_deref().filter(|p| !p.trim().is_empty()) {
                Some(p) => format!("diff: {p}\n{diff}"),
                None => diff.clone(),
            };
            steps.push(Step::Static(StaticStep::Text { text, link: None }));
        }
        UiNode::MultiSelect {
            id,
            label,
            options,
            default,
        } => steps.push(Step::Field(Field::MultiSelect {
            id: id.clone(),
            label: label.clone(),
            options: options.clone(),
            default: default.clone(),
        })),
        UiNode::Row { children } => {
            for child in children {
                flatten_node(child, steps);
            }
        }
        UiNode::Form { fields, .. } => {
            for field in fields {
                flatten_node(field, steps);
            }
        }
        UiNode::Select {
            id,
            label,
            options,
            default,
        } => steps.push(Step::Field(Field::Select {
            id: id.clone(),
            label: label.clone(),
            options: options.clone(),
            default: default.clone(),
        })),
        UiNode::Confirm { id, label, default } => steps.push(Step::Field(Field::Confirm {
            id: id.clone(),
            label: label.clone(),
            default: *default,
        })),
        UiNode::Input {
            id,
            label,
            placeholder,
            default,
            ..
        } => steps.push(Step::Field(Field::Input {
            id: id.clone(),
            label: label.clone(),
            placeholder: placeholder.clone(),
            default: default.clone(),
        })),
        UiNode::List { items } => steps.push(Step::Static(StaticStep::List {
            items: items.clone(),
        })),
        UiNode::Progress {
            label,
            current,
            total,
        } => steps.push(Step::Static(StaticStep::Progress {
            label: label.clone(),
            current: *current,
            total: *total,
        })),
    }
}

pub(super) fn flatten_document(document: &UiDocument) -> Vec<Step> {
    let mut steps = Vec::new();
    for node in &document.body {
        flatten_node(node, &mut steps);
    }
    if !document.actions.is_empty() {
        steps.push(Step::Field(Field::Action {
            actions: document.actions.clone(),
        }));
    }
    steps
}

pub(super) fn parse_answer(field: &Field, line: &str) -> Result<JsonValue, String> {
    let trimmed = line.trim();
    match field {
        Field::Confirm { default, .. } => {
            if trimmed.is_empty() {
                return Ok(JsonValue::Bool(default.unwrap_or(false)));
            }
            match trimmed.to_ascii_lowercase().as_str() {
                "y" | "yes" => Ok(JsonValue::Bool(true)),
                "n" | "no" => Ok(JsonValue::Bool(false)),
                _ => Err("expected y or n".to_string()),
            }
        }
        Field::Select {
            options, default, ..
        } => {
            if trimmed.is_empty() {
                return match default {
                    Some(default) => Ok(JsonValue::String(default.clone())),
                    None => Err(format!("expected 1-{} or an option", options.len())),
                };
            }
            if let Ok(number) = trimmed.parse::<usize>() {
                if (1..=options.len()).contains(&number) {
                    return Ok(JsonValue::String(options[number - 1].clone()));
                }
                return Err(format!("expected 1-{} or an option", options.len()));
            }
            if let Some(option) = options.iter().find(|option| option.as_str() == trimmed) {
                return Ok(JsonValue::String(option.clone()));
            }
            Err(format!("expected 1-{} or an option", options.len()))
        }
        Field::MultiSelect {
            options, default, ..
        } => {
            if trimmed.is_empty() {
                return Ok(JsonValue::Array(
                    default.iter().cloned().map(JsonValue::String).collect(),
                ));
            }
            let mut picked = Vec::new();
            for token in trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let value = if let Ok(number) = token.parse::<usize>() {
                    if (1..=options.len()).contains(&number) {
                        options[number - 1].clone()
                    } else {
                        return Err(format!(
                            "expected comma-separated 1-{} or options",
                            options.len()
                        ));
                    }
                } else if let Some(opt) = options.iter().find(|o| o.as_str() == token) {
                    opt.clone()
                } else {
                    return Err(format!(
                        "expected comma-separated 1-{} or options",
                        options.len()
                    ));
                };
                if !picked.contains(&value) {
                    picked.push(value);
                }
            }
            Ok(JsonValue::Array(
                picked.into_iter().map(JsonValue::String).collect(),
            ))
        }
        Field::Input { default, .. } => {
            if trimmed.is_empty() {
                return Ok(JsonValue::String(default.clone().unwrap_or_default()));
            }
            if line.len() > MAX_UI_VALUE_BYTES {
                return Err(format!("input exceeds {MAX_UI_VALUE_BYTES} bytes"));
            }
            Ok(JsonValue::String(line.to_string()))
        }
        Field::Action { actions } => {
            if trimmed.is_empty() {
                return Err(format!("expected 1-{} or an action id", actions.len()));
            }
            if let Ok(number) = trimmed.parse::<usize>() {
                if (1..=actions.len()).contains(&number) {
                    return Ok(JsonValue::String(actions[number - 1].id.clone()));
                }
                return Err(format!("expected 1-{} or an action id", actions.len()));
            }
            if let Some(action) = actions
                .iter()
                .find(|a| a.id == trimmed || a.label == trimmed)
            {
                return Ok(JsonValue::String(action.id.clone()));
            }
            Err(format!("expected 1-{} or an action id", actions.len()))
        }
    }
}

pub(super) fn write_field_prompt(field: &Field, write: &dyn Fn(&str)) {
    match field {
        Field::Confirm { label, default, .. } => {
            let label = sanitize_inline(label);
            let label = if label.is_empty() {
                "confirm".to_string()
            } else {
                label
            };
            let hint = if *default == Some(true) { "Y/n" } else { "y/N" };
            emit(write, &format!("{label} [{hint}]"));
        }
        Field::Select {
            label,
            options,
            default,
            ..
        } => {
            for (index, option) in options.iter().enumerate() {
                let marker = if default.as_deref() == Some(option.as_str()) {
                    " (default)"
                } else {
                    ""
                };
                emit(
                    write,
                    &format!("  {}) {}{}", index + 1, sanitize_inline(option), marker),
                );
            }
            let label = sanitize_inline(label);
            let label = if label.is_empty() {
                "select".to_string()
            } else {
                label
            };
            let prompt = match default {
                Some(default) => format!(
                    "{label} [1-{}, default: {}]",
                    options.len(),
                    sanitize_inline(default)
                ),
                None => format!("{label} [1-{}]", options.len()),
            };
            emit(write, &prompt);
        }
        Field::MultiSelect {
            label,
            options,
            default,
            ..
        } => {
            for (index, option) in options.iter().enumerate() {
                let mark = if default.iter().any(|d| d == option) {
                    "x"
                } else {
                    " "
                };
                emit(
                    write,
                    &format!("  {}) [{mark}] {}", index + 1, sanitize_inline(option)),
                );
            }
            let label = sanitize_inline(label);
            let label = if label.is_empty() {
                "select".to_string()
            } else {
                label
            };
            emit(
                write,
                &format!("{label} [comma-separated 1-{}]", options.len()),
            );
        }
        Field::Input {
            label,
            placeholder,
            default,
            ..
        } => {
            if let Some(placeholder) = placeholder.as_deref() {
                let placeholder = sanitize_inline(placeholder);
                if !placeholder.is_empty() {
                    emit(write, &format!("hint: {placeholder}"));
                }
            }
            let label = sanitize_inline(label);
            let label = if label.is_empty() {
                "input".to_string()
            } else {
                label
            };
            let prompt = match default {
                Some(default) => format!("{label} [default: {}]", sanitize_inline(default)),
                None => label,
            };
            emit(write, &prompt);
        }
        Field::Action { actions } => {
            for (index, action) in actions.iter().enumerate() {
                let label = sanitize_inline(&action.label);
                let id = sanitize_inline(&action.id);
                if label == id {
                    emit(write, &format!("  {}) {label}", index + 1));
                } else {
                    emit(write, &format!("  {}) {label} ({id})", index + 1));
                }
            }
            emit(write, &format!("Action [1-{}]", actions.len()));
        }
    }
}
